//! Container queries (CSS Containment 3 §3-§5): the `container-type` and
//! `container-name` properties, the `container` shorthand, `@container`
//! rules and their evaluation against the query containers above an element.

use crate::effects::custom_ident;
use crate::media::{compare, parse_feature_condition, Condition, MediaCmp, MediaFeature, MediaValue};
use crate::parser::{trim_ws, ContainerRule};
use crate::shorthand::{ident_in, ident_tok, kw, Builder, Longhand};
use crate::style::PropId;
use crate::tokenizer::Token;
use crate::values::split_components;
use makepad_web_types::Size;

/// `container-type`. A size container answers both axes, an inline-size
/// container only its inline axis (the width).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContainerType {
    #[default]
    Normal,
    InlineSize,
    Size,
}

const TYPES: [(&str, ContainerType); 3] =
    [("normal", ContainerType::Normal), ("inline-size", ContainerType::InlineSize), ("size", ContainerType::Size)];

/// `none | <custom-ident>+`; `none` is the empty list.
fn parse_names(v: &[Token]) -> Option<Vec<String>> {
    if ident_in(v, &["none"]) {
        return Some(Vec::new());
    }
    let names = split_components(v)
        .into_iter()
        .map(|c| custom_ident(c, &["none", "and", "or", "not"]).map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    (!names.is_empty()).then_some(names)
}

impl Builder<'_> {
    pub(crate) fn apply_container(&mut self, id: PropId, v: &[Token]) -> bool {
        match id {
            PropId::ContainerType => {
                let Some(t) = kw(v, &TYPES) else { return false };
                self.bx.container_type = t;
            }
            PropId::ContainerName => {
                let Some(n) = parse_names(v) else { return false };
                self.bx.container_names = n;
            }
            _ => return false,
        }
        true
    }
}

/// `container: <'container-name'> [ / <'container-type'> ]?`.
pub(crate) fn expand_container(value: &[Token], out: &mut Vec<Longhand>) -> bool {
    let mut parts = value.split(|t| *t == Token::Delim('/'));
    let (Some(names), kind, None) = (parts.next(), parts.next(), parts.next()) else { return false };
    let (names, kind) = (crate::shorthand::trim(names), kind.map(crate::shorthand::trim));
    if names.is_empty() || kind.is_some_and(<[Token]>::is_empty) {
        return false;
    }
    out.push((PropId::ContainerName, names.to_vec()));
    out.push((PropId::ContainerType, kind.map_or_else(|| ident_tok("normal"), <[Token]>::to_vec)));
    true
}

/// A query container among the ancestors of the element being styled.
#[derive(Clone, Debug, PartialEq)]
pub struct ContainerEntry {
    pub names: Vec<String>,
    pub kind: ContainerType,
    /// Content-box size from the previous layout pass. None if not laid out yet.
    pub size: Option<Size>,
}

#[derive(Clone, Copy, Debug)]
pub struct ContainerScope<'a> {
    /// Ancestor containers in tree order, nearest last, excluding the subject.
    pub ancestors: &'a [ContainerEntry],
}

impl ContainerScope<'_> {
    pub const EMPTY: ContainerScope<'static> = ContainerScope { ancestors: &[] };
}

impl ContainerRule {
    pub(crate) fn parse(tokens: &[Token]) -> Option<Self> {
        let tokens = trim_ws(tokens);
        let (name, query) = match tokens {
            [Token::Ident(word), rest @ ..] if !word.eq_ignore_ascii_case("not") => {
                (Some(custom_ident(&tokens[..1], &["none", "and", "or", "not"])?.to_owned()), rest)
            }
            _ => (None, tokens),
        };
        let condition = parse_feature_condition(query);
        if matches!(condition, Condition::Invalid) { return None }
        Some(Self { name, condition, rules: Vec::new() })
    }
}

/// One enclosing query. Nested rules share their parent chain by index.
pub(crate) struct ContainerQuery {
    pub(crate) parent: u32,
    name: Option<String>,
    condition: Condition<MediaFeature>,
    needs_block: bool,
}

impl ContainerQuery {
    pub(crate) fn new(parent: u32, name: Option<String>, condition: Condition<MediaFeature>) -> Self {
        // Select one container capable of answering *all* features in this
        // condition, including both branches of an OR and negated features.
        fn needs_block(c: &Condition<MediaFeature>) -> bool {
            match c {
                Condition::Leaf(f) => !matches!(f.name.as_str(), "width" | "inline-size"),
                Condition::Not(term) => needs_block(term),
                Condition::And(terms) | Condition::Or(terms) => terms.iter().any(needs_block),
                Condition::Invalid => true,
            }
        }
        Self { parent, name, needs_block: needs_block(&condition), condition }
    }

    pub(crate) fn matches(&self, scope: ContainerScope<'_>) -> bool {
        let nearest = scope.ancestors.iter().rev().find(|entry| {
            (entry.kind == ContainerType::Size || (entry.kind == ContainerType::InlineSize && !self.needs_block))
                && self.name.as_ref().is_none_or(|name| entry.names.contains(name))
        });
        let Some(size) = nearest.and_then(|entry| entry.size) else { return false };
        self.condition.eval(&|f| matches_size(f, size)) == Some(true)
    }
}

fn matches_size(f: &MediaFeature, size: Size) -> Option<bool> {
    let (actual, wanted) = match f.name.as_str() {
        "width" | "inline-size" | "height" | "block-size" => {
            let actual = if matches!(f.name.as_str(), "width" | "inline-size") { size.width } else { size.height };
            match f.value {
                MediaValue::None | MediaValue::Number(0.0) => (actual, 0.0),
                MediaValue::Length(v) => (actual, v),
                _ => return None,
            }
        }
        "aspect-ratio" => {
            let ratio = size.width / size.height;
            match f.value {
                MediaValue::None => (ratio, 0.0),
                MediaValue::Ratio(v) | MediaValue::Number(v) if v >= 0.0 => (ratio, v),
                _ => return None,
            }
        }
        "orientation" => {
            let orientation = if size.height >= size.width { "portrait" } else { "landscape" };
            return match (&f.cmp, &f.value) {
                (MediaCmp::Bool, _) => Some(true),
                (MediaCmp::Eq, MediaValue::Ident(v)) if matches!(v.as_str(), "portrait" | "landscape") => Some(v == orientation),
                _ => None,
            };
        }
        _ => return None,
    };
    Some(if f.cmp == MediaCmp::Eq { actual == wanted } else { compare(actual, f.cmp, wanted) })
}
