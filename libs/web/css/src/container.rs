#![forbid(unsafe_code)]
//! Container queries (CSS Containment 3 §3-§5): the `container-type` and
//! `container-name` properties, the `container` shorthand, `@container`
//! rules and their evaluation against the query containers above an element.

use crate::effects::custom_ident;
use crate::media::{compare, parse_container_condition, Condition, MediaCmp, MediaFeature, MediaValue};
use crate::parser::{trim_ws, ContainerRule};
use crate::shorthand::{ident_in, ident_tok, kw, Builder, Longhand};
use crate::style::PropId;
use crate::selector::SelectorElement;
use crate::style::ComputedStyle;
use crate::tokenizer::Token;
use crate::values::{comp_ident, split_components};
use makepad_web_types::Size;
use std::cell::RefCell;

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
    pub tree: Option<crate::TreeCountCtx>,
}

#[derive(Clone, Copy, Debug)]
pub struct ContainerScope<'a> {
    /// Ancestor containers in tree order, nearest last, excluding the subject.
    pub ancestors: &'a [ContainerEntry],
}

impl ContainerScope<'_> {
    pub const EMPTY: ContainerScope<'static> = ContainerScope { ancestors: &[] };
}

pub(crate) fn has_dynamic_condition(c: &Condition<MediaFeature>) -> bool {
    match c {
        Condition::Leaf(f) => matches!(f.value, MediaValue::Dynamic(_)),
        Condition::Not(inner) => has_dynamic_condition(inner),
        Condition::And(list) | Condition::Or(list) => list.iter().any(has_dynamic_condition),
        Condition::Invalid => false,
    }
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
        if name.is_none() && is_style_query(query) {
            return Some(Self { name, condition: Condition::And(Vec::new()), rules: Vec::new(), style: Some(query.to_vec()) });
        }
        let condition = parse_container_condition(query);
        if matches!(condition, Condition::Invalid) { return None }
        Some(Self { name, condition, rules: Vec::new(), style: None })
    }
}

/// A query made of `style()` features joined by `not`, `and` and `or` only.
fn is_style_query(query: &[Token]) -> bool {
    let comps = split_components(query);
    let is_style = |c: &[Token]| matches!(c, [Token::Function(f), ..] if f.eq_ignore_ascii_case("style"));
    comps.iter().any(|c| is_style(c))
        && comps.iter().all(|c| is_style(c) || comp_ident(c).is_some_and(|w| ["not", "and", "or"].iter().any(|k| w.eq_ignore_ascii_case(k))))
}

fn has_random(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("random") || f.eq_ignore_ascii_case("random-item")))
}

/// Answers an unnamed `@container style()` query. Every element is a style container, so the
/// query container is the parent: its computed custom properties and, for `attr()`, its
/// attributes. `random()` and `random-item()` are not allowed in the query, `random()` also not
/// through a custom property, `var()`, `attr()` or `ident()` (CSS Values 5 §10.6, csswg-drafts#10982),
/// so they make the query false.
pub(crate) fn eval_style_query<E: SelectorElement>(
    query: &[Token],
    container: E,
    style: &ComputedStyle,
    registry: &crate::Registry,
    vp: crate::ViewportCtx,
) -> bool {
    let custom = &style.custom_properties;
    let bare_random = |t: &Token| matches!(t, Token::Ident(n) if n.starts_with("--") && custom.get(n).is_some_and(|v| has_random(v)));
    if has_random(query) || query.iter().any(bare_random) {
        return false;
    }
    let _tree = query.iter().any(|t| matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("sibling-index") || n.eq_ignore_ascii_case("sibling-count")))
        .then(|| tree_guard(Some(crate::TreeCountCtx::for_element(container))));
    let get_attr = |name: &str| container.attr(name).map(str::to_string);
    let env = crate::if_fn::IfEnv {
        viewport: vp,
        color_dark_mode: style.inherited.color_scheme.is_dark(vp.dark_mode),
        registry,
        parent_custom: custom,
        parent_taint: &[],
        length_ctx: crate::values::LengthCtx {
            font_size: style.inherited.font_size,
            root_font_size: style.inherited.root_font_size,
            ..Default::default()
        },
    };
    let taint = crate::attr::TaintMap::new();
    let Some(query) = crate::attr::substitute_property_tokens(query, custom, &taint, env, &get_attr) else { return false };
    if has_random(&query) || query.iter().any(bare_random) {
        return false;
    }
    let mut test = vec![Token::Function("if".into())];
    test.extend(query);
    for t in [":", "true", ";", "else", ":", "false", ")"] {
        test.push(match t {
            ":" => Token::Colon,
            ";" => Token::Semicolon,
            ")" => Token::RightParen,
            word => Token::Ident(word.into()),
        });
    }
    crate::attr::substitute_property_tokens(&test, custom, &taint, env, &get_attr)
        .is_some_and(|out| comp_ident(crate::shorthand::trim(&out)).is_some_and(|w| w == "true"))
}

thread_local! {
    /// The current element's answer to each `style()` container query, by query index.
    static STYLE_RESULTS: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
}

/// Holds the current element's `style()` query answers while its rules match.
pub(crate) struct StyleQueryGuard(Vec<bool>);

impl StyleQueryGuard {
    pub(crate) fn push(results: Vec<bool>) -> Self {
        Self(STYLE_RESULTS.with(|r| r.replace(results)))
    }
}

impl Drop for StyleQueryGuard {
    fn drop(&mut self) {
        STYLE_RESULTS.with(|r| *r.borrow_mut() = std::mem::take(&mut self.0));
    }
}

/// The current element's answer to the `style()` query at `index` (1-based); false outside a match.
pub(crate) fn style_result(index: u32) -> bool {
    STYLE_RESULTS.with(|r| r.borrow().get(index as usize - 1).copied().unwrap_or(false))
}

/// One enclosing query. Nested rules share their parent chain by index.
pub(crate) struct ContainerQuery {
    pub(crate) parent: u32,
    name: Option<String>,
    condition: Condition<MediaFeature>,
    needs_block: bool,
    pub(crate) style: Option<Vec<Token>>,
}

impl ContainerQuery {
    pub(crate) fn new(parent: u32, name: Option<String>, condition: Condition<MediaFeature>, style: Option<Vec<Token>>) -> Self {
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
        Self { parent, name, needs_block: needs_block(&condition), condition, style }
    }

    pub(crate) fn matches(&self, scope: ContainerScope<'_>) -> bool {
        let nearest = scope.ancestors.iter().rev().find(|entry| {
            (entry.kind == ContainerType::Size || (entry.kind == ContainerType::InlineSize && !self.needs_block))
                && self.name.as_ref().is_none_or(|name| entry.names.contains(name))
        });
        let Some(entry) = nearest else { return false };
        self.condition.eval(&|f| matches_size(f, entry)) == Some(true)
    }
}

fn tree_guard(tree: Option<crate::TreeCountCtx>) -> crate::values::UnitExtrasGuard {
    crate::values::UnitExtrasGuard::push(crate::values::UnitExtras {
        sibling_index: tree.map(|t| t.sibling_index), sibling_count: tree.map(|t| t.sibling_count),
        ..Default::default()
    })
}

fn matches_size(f: &MediaFeature, entry: &ContainerEntry) -> Option<bool> {
    let size = entry.size?;
    let evaluated;
    let value = if let MediaValue::Dynamic(tokens) = &f.value {
        if crate::media::has_viewport_unit(tokens) { return None; }
        let _counts = tree_guard(entry.tree);
        evaluated = crate::media::eval_value(tokens, &Default::default())?;
        &evaluated
    } else { &f.value };
    let (actual, wanted) = match f.name.as_str() {
        "width" | "inline-size" | "height" | "block-size" => {
            let actual = if matches!(f.name.as_str(), "width" | "inline-size") { size.width } else { size.height };
            match *value {
                MediaValue::None | MediaValue::Number(0.0) => (actual, 0.0),
                MediaValue::Length(v) => (actual, v),
                _ => return None,
            }
        }
        "aspect-ratio" => {
            let ratio = size.width / size.height;
            match *value {
                MediaValue::None => (ratio, 0.0),
                MediaValue::Ratio(v) | MediaValue::Number(v) if v >= 0.0 => (ratio, v),
                _ => return None,
            }
        }
        "orientation" => {
            let orientation = if size.height >= size.width { "portrait" } else { "landscape" };
            return match (&f.cmp, value) {
                (MediaCmp::Bool, _) => Some(true),
                (MediaCmp::Eq, MediaValue::Ident(v)) if matches!(v.as_str(), "portrait" | "landscape") => Some(v == orientation),
                _ => None,
            };
        }
        _ => return None,
    };
    Some(if f.cmp == MediaCmp::Eq { actual == wanted } else { compare(actual, f.cmp, wanted) })
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};
    use crate::{parse_stylesheet, StyleEngine};

    #[test]
    fn container_style_query_reads_the_parent_and_refuses_random() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "html { --foo: bar; --r: random(--k, 1px, 2px); }
             @container style(--foo: bar) { div { color: green } }
             @container style(--foo: baz) { div { height: 7px } }
             @container not style(--foo: baz) { div { order: 3 } }
             @container style(--r) { div { width: 5px } }
             @container style(random(--k, 1px, 2px) = random(--k, 1px, 2px)) { div { min-width: 9px } }
             @container style(--foo: random-item(--k, bar, bar)) { div { max-width: 9px } }",
        ));
        let html = engine.compute_style(El("html"), None, &[], Default::default());
        let div = engine.compute_style(El("div"), Some(&html), &[], Default::default());
        assert_eq!(read(&div, "color"), "rgb(0, 128, 0)", "a matching query applies");
        assert_eq!(read(&div, "height"), "auto", "a query that fails does not");
        assert_eq!(read(&div, "order"), "3", "`not` negates the query");
        assert_eq!(read(&div, "width"), "auto", "random() through a custom property is refused");
        assert_eq!(read(&div, "min-width"), "auto", "random() in the query is refused");
        assert_eq!(read(&div, "max-width"), "none", "random-item() in the query is refused");
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        assert_eq!(read(&root, "order"), "0", "the root has no style container");
    }
}
