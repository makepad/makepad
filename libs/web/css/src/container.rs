#![forbid(unsafe_code)]
//! Container queries (CSS Containment 3 §3-§5): the `container-type` and
//! `container-name` properties, the `container` shorthand, `@container`
//! rules and their evaluation against the query containers above an element.

use crate::effects::custom_ident;
use crate::scroll_state::ScrollState;
use crate::container_query::{parse_container_list, ContainerCondition, ContainerLeaf};
use crate::media::{compare, Condition, MediaCmp, MediaFeature, MediaValue};
use crate::parser::{trim_ws, ContainerRule, CssRule};
use crate::shorthand::{ident_in, ident_tok, kw, Builder, Longhand};
use crate::style::PropId;
use crate::selector::SelectorElement;
use crate::style::ComputedStyle;
use crate::tokenizer::Token;
use crate::writing_mode::WritingSpace;
use crate::values::{comp_ident, components, RelativeUnit};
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
    let names = components(v)
        .map(|c| custom_ident(c, &["none", "and", "or", "not"]).map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    (!names.is_empty()).then_some(names)
}

impl Builder<'_> {
    pub(crate) fn apply_container(&mut self, id: PropId, v: &[Token]) -> bool {
        match id {
            PropId::ContainerType => {
                let Some((size, scroll_state, anchored)) = parse_container_type(v) else { return false };
                let fx = self.bx.fx_mut();
                fx.container_type = size;
                fx.scroll_state_container = scroll_state;
                fx.anchored_container = anchored;
            }
            PropId::ContainerName => {
                let Some(n) = parse_names(v) else { return false };
                self.bx.fx_mut().container_names = n;
            }
            _ => return false,
        }
        true
    }
}

/// Size containment, scroll-state and anchored queries are independent.
pub(crate) fn parse_container_type(v: &[Token]) -> Option<(ContainerType, bool, bool)> {
    if let Some(kind) = kw(v, &TYPES) {
        return Some((kind, false, false));
    }
    let (mut size, mut scroll, mut anchored) = (None, false, false);
    for part in components(v) {
        if ident_in(part, &["scroll-state"]) && !scroll {
            scroll = true;
        } else if ident_in(part, &["anchored"]) && !anchored {
            anchored = true;
        } else {
            size = Some(kw(part, &TYPES).filter(|k| *k != ContainerType::Normal && size.is_none())?);
        }
    }
    (scroll || anchored).then_some((size.unwrap_or_default(), scroll, anchored))
}

pub(crate) fn serialize_container_type(size: ContainerType, scroll: bool, anchored: bool) -> String {
    let mut out = String::new();
    if size != ContainerType::Normal || !(scroll || anchored) {
        out.push_str(TYPES.iter().find(|(_, t)| *t == size).map_or("normal", |(w, _)| w));
    }
    for (enabled, word) in [(scroll, "scroll-state"), (anchored, "anchored")] {
        if enabled {
            if !out.is_empty() { out.push(' '); }
            out.push_str(word);
        }
    }
    out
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
    /// The container's computed font size and the root's, which font-relative
    /// lengths in a query resolve against (§5.4).
    pub font_size: f32,
    pub root_font_size: f32,
    pub line_height: f32,
    pub root_line_height: Option<f32>,
    pub root_font_ahem: bool,
    pub font_metrics: crate::font_units::ContainerFontMetrics,
    /// The container's writing mode is vertical: its inline axis is its height.
    pub vertical: bool,
    /// A named or typed container can supply style features and variables to any descendant.
    pub style: Option<std::sync::Arc<ComputedStyle>>,
    /// A scroll-state container's state, with the writing space its logical values resolve in.
    pub scroll: Option<(ScrollState, WritingSpace)>,
    pub anchored: bool,
    /// The selected position-try option from layout, absent for base placement.
    pub fallback: Option<std::sync::Arc<str>>,
}

impl Default for ContainerEntry {
    /// An unnamed, unsized box of the initial font, to build an entry by hand from.
    fn default() -> Self {
        Self { names: Vec::new(), kind: ContainerType::Normal, size: None, tree: None,
            font_size: 16.0, root_font_size: 16.0, line_height: 19.2, root_line_height: None,
            root_font_ahem: false, font_metrics: Default::default(), vertical: false, style: None,
            scroll: None, anchored: false, fallback: None }
    }
}

impl ContainerEntry {
    fn eligible(style: &ComputedStyle) -> bool {
        style.box_style.takes_size_containment()
            && !matches!(style.box_style.display, crate::Display::None | crate::Display::Contents | crate::Display::Inline)
    }

    /// The entry of a query container whose computed style is `style`.
    pub fn new(style: &ComputedStyle, size: Option<Size>, tree: Option<crate::TreeCountCtx>) -> Self {
        Self::build(style, size, tree, || std::sync::Arc::new(style.clone()))
    }

    /// [`Self::new`] for a style already shared: the entry keeps `style`, not a copy.
    pub fn from_shared(style: &std::sync::Arc<ComputedStyle>, size: Option<Size>, tree: Option<crate::TreeCountCtx>) -> Self {
        Self::build(style, size, tree, || std::sync::Arc::clone(style))
    }

    fn build(style: &ComputedStyle, size: Option<Size>, tree: Option<crate::TreeCountCtx>,
        keep: impl FnOnce() -> std::sync::Arc<ComputedStyle>) -> Self {
        let font_size = style.inherited.font_size;
        // Size features and container units use the container's CSS pixels.
        let z = (style.inherited.effective_zoom() as f32).max(f32::MIN_POSITIVE);
        // An ineligible box still selects as a query container, but its
        // size is unknown. A split inline's fragments provide CSSOM
        // rectangles without giving its descendants a containment box.
        let size = size.filter(|_| Self::eligible(style))
            .map(|s| Size::new(s.width / z, s.height / z));
        Self {
            names: style.box_style.fx.container_names.clone(),
            kind: style.box_style.fx.container_type,
            size,
            tree,
            font_size,
            root_font_size: style.inherited.root_font_size,
            line_height: style.inherited.line_height_px(font_size * 1.2),
            root_line_height: Some(style.inherited.root_line_height),
            root_font_ahem: style.inherited.root_font_ahem,
            font_metrics: style.box_style.fx.container_font,
            vertical: style.inherited.writing_mode().is_vertical(),
            style: (style.box_style.is_query_container() || !style.box_style.fx.container_names.is_empty())
                .then(keep),
            anchored: style.box_style.fx.anchored_container,
            fallback: style.box_style.ext.as_ref().and_then(|e| e.anchor.as_ref()?.fallback.clone()),
            scroll: style.box_style.fx.scroll_state_container.then(|| (style.box_style.fx.scroll_state,
                WritingSpace::new(style.inherited.writing_mode(), style.inherited.direction))),
        }
    }

    /// Whether size containment gives the container its physical width.
    pub(crate) fn contains_width(&self) -> bool {
        self.kind == ContainerType::Size || self.kind == ContainerType::InlineSize && !self.vertical
    }

    /// Whether size containment gives the container its physical height.
    pub(crate) fn contains_height(&self) -> bool {
        self.kind == ContainerType::Size || self.kind == ContainerType::InlineSize && self.vertical
    }

    /// Keyframes can be computed before the first layout. A definite
    /// content-box length provides an initial unit basis on that axis.
    /// Queries still require a measured box, and its used size wins once known.
    fn unit_basis(&self, width: bool) -> Option<f32> {
        if let Some(size) = self.size { return Some(if width { size.width } else { size.height }); }
        let style = self.style.as_ref()?;
        let b = &style.box_style;
        if !Self::eligible(style) || b.limits.box_sizing != crate::BoxSizing::ContentBox { return None; }
        let (size, min, max) = if width { (&b.width, &b.limits.min_width, &b.limits.max_width) }
            else { (&b.height, &b.limits.min_height, &b.limits.max_height) };
        if !matches!((min, max), (crate::LengthOrAuto::Auto, crate::LengthOrAuto::Auto)) { return None; }
        Some(size.resolve_opt(None)?.max(0.))
    }
}

impl crate::InheritedStyle {
    pub(crate) fn container_sizes(&self) -> (Option<f32>, Option<f32>) {
        self.ext.as_ref().map(|e| e.container_sizes).unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ContainerScope<'a> {
    /// Ancestor containers in tree order, nearest last, excluding the subject.
    pub ancestors: &'a [ContainerEntry],
}

impl<'a> ContainerScope<'a> {
    pub const EMPTY: ContainerScope<'static> = ContainerScope { ancestors: &[] };

    pub(crate) fn queries<E: SelectorElement>(self, viewport: crate::ViewportCtx, style: Option<&'a ComputedStyle>,
        element: Option<E>) -> QueryContext<'a, E> {
        QueryContext { scope: self, viewport, parent: element.zip(style) }
    }

    /// Physical axes can come from different query containers.
    pub(crate) fn sizes(self) -> (Option<f32>, Option<f32>) {
        let width = self.ancestors.iter().rev().filter(|e| e.contains_width()).find_map(|e| e.unit_basis(true));
        let height = self.ancestors.iter().rev().filter(|e| e.contains_height()).find_map(|e| e.unit_basis(false));
        (width, height)
    }
}

pub(crate) fn leaves_any<L>(c: &Condition<L>, wanted: &dyn Fn(&L) -> bool) -> bool {
    match c {
        Condition::Leaf(leaf) => wanted(leaf),
        Condition::Not(inner) => leaves_any(inner, wanted),
        Condition::And(list) | Condition::Or(list) => list.iter().any(|c| leaves_any(c, wanted)),
        Condition::Invalid | Condition::Unknown => false,
    }
}

fn any_leaf(conditions: &[ContainerCondition], wanted: &dyn Fn(&ContainerLeaf) -> bool) -> bool {
    conditions.iter().filter_map(|c| c.condition.as_ref()).any(|c| leaves_any(c, wanted))
}

impl ContainerRule {
    pub(crate) fn parse(tokens: &[Token], source: Option<crate::parser::Source<'_>>) -> Option<Self> {
        let conditions = parse_container_list(trim_ws(tokens), source)?;
        Some(Self { conditions, rules: Vec::new(), starting: false })
    }

    pub(crate) fn starting_style(rules: Vec<CssRule>) -> Self {
        Self { conditions: Vec::new(), rules, starting: true }
    }

    /// The first condition's container name.
    pub fn name(&self) -> Option<&str> {
        self.conditions.first().and_then(|c| c.name.as_deref())
    }

    pub fn is_starting_style(&self) -> bool {
        self.starting
    }

    /// A feature needing an ancestor's identity or position in the tree.
    pub(crate) fn has_dynamic_condition(&self) -> bool {
        self.conditions.iter().any(|c| {
            let Some(condition) = &c.condition else { return false };
            let distant = c.name.is_some() || leaves_any(condition, &|leaf| !matches!(leaf, ContainerLeaf::Style(_)));
            leaves_any(condition, &|leaf| match leaf {
                ContainerLeaf::Size(f) => matches!(&f.value, MediaValue::Dynamic(tokens) if crate::tree_count::needs_element(tokens)),
                ContainerLeaf::Style(query) if distant => leaves_any(query, &|f|
                    crate::share_meta::has_attr_fn(&f.tokens) || crate::tree_count::needs_element(&f.tokens)),
                _ => false,
            })
        })
    }

    /// A condition answered by name, which needs no `container-type`: the name alone, or
    /// `style()` queries of a named container.
    pub(crate) fn has_name_only_condition(&self) -> bool {
        self.conditions.iter().any(|c| c.name.is_some()
            && c.condition.as_ref().is_none_or(|c| !leaves_any(c, &|leaf| !matches!(leaf, ContainerLeaf::Style(_)))))
    }

    /// True when answering the rule reads the parent element's style.
    pub fn reads_parent_style(&self) -> bool {
        any_leaf(&self.conditions, &|leaf| matches!(leaf, ContainerLeaf::Style(_)))
            || self.conditions.iter().any(|c| c.condition.is_none())
    }

    pub(crate) fn compares_parent_values(&self) -> bool {
        let parent_value = |token: &Token| match token {
            Token::Ident(word) => word.eq_ignore_ascii_case("inherit") || word.eq_ignore_ascii_case("unset"),
            Token::Function(name) => name.eq_ignore_ascii_case("inherit"),
            _ => false,
        };
        any_leaf(&self.conditions, &|leaf| match leaf {
            ContainerLeaf::Style(query) => leaves_any(query, &|f| f.tokens.iter().any(parent_value)),
            _ => false,
        })
    }
}

fn has_random(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("random") || f.eq_ignore_ascii_case("random-item")))
}

/// Answers one `style()` feature. Every element is a style container, so the query container
/// of an unnamed query is the parent: its computed custom properties and, for `attr()`, its
/// attributes. `random()` and `random-item()` are not allowed in the query, `random()` also not
/// through a custom property, `var()`, `attr()` or `ident()` (CSS Values 5 §10.6, csswg-drafts#10982),
/// so they make the query false.
pub(crate) fn eval_style_query(
    query: &[Token],
    get_attr: impl Fn(&str) -> Option<String>,
    tree: Option<crate::TreeCountCtx>,
    style: &ComputedStyle,
    registry: &crate::Registry,
    vp: crate::ViewportCtx,
) -> bool {
    let custom = &style.custom_properties;
    let bare_random = |t: &Token| matches!(t, Token::Ident(n) if n.starts_with("--") && custom.get(n).is_some_and(|v| has_random(v)));
    if has_random(query) || query.iter().any(bare_random) {
        return false;
    }
    let (cq_width, cq_height) = style.inherited.container_sizes();
    let _units = crate::values::UnitExtrasGuard::push(crate::values::UnitExtras {
        cq_width, cq_height,
        ahem: style.box_style.fx.container_font.ahem,
        font_ratios: style.box_style.fx.container_font.ratios,
        root_ahem: style.inherited.root_font_ahem,
        root_line_height: Some(style.inherited.root_line_height),
        vertical: style.inherited.writing_mode().is_vertical(),
        sibling_index: tree.map(|t| t.sibling_index),
        sibling_count: tree.map(|t| t.sibling_count),
        ..Default::default()
    });
    let env = crate::if_fn::IfEnv {
        viewport: vp, container: None, function_scope: None,
        color: crate::ColorCtx { current: style.inherited.color, dark_mode: style.inherited.color_scheme.is_dark(vp.dark_mode) },
        registry,
        parent_custom: style.box_style.ext.as_ref().and_then(|e| e.query_parent_custom.as_deref()).unwrap_or(custom),
        parent_taint: &[],
        length_ctx: crate::values::LengthCtx {
            viewport_width: vp.width,
            viewport_height: vp.height,
            font_size: style.inherited.font_size,
            root_font_size: style.inherited.root_font_size,
            line_height: Some(style.inherited.line_height_px(style.inherited.font_size * 1.2)),
        },
    };
    let taint = crate::attr::TaintMap::new();
    let Some(query) = crate::attr::substitute_tokens(query, custom, &taint, env, &get_attr) else {
        // An invalid substitution can still match a guaranteed-invalid custom property.
        return matches!(query, [Token::Function(_), Token::Ident(name), Token::Colon, ..]
            if !custom.contains_key(name) && registry.get(name).is_none());
    };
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

/// All rule engines matching this subject use its flat-tree ancestors, even
/// when their style query lists differ across a shadow boundary.
#[derive(Clone, Copy)]
pub(crate) struct QueryContext<'a, E> {
    scope: ContainerScope<'a>,
    pub(crate) viewport: crate::ViewportCtx,
    parent: Option<(E, &'a ComputedStyle)>,
}

pub(crate) fn has_container_unit(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| RelativeUnit::of_token(t) == Some(RelativeUnit::Container))
}

thread_local! {
    static STARTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While held, `@starting-style` rules apply on this thread: the cascade that gives an
/// element with no previous style the values its transitions start from.
pub struct StartingStyleGuard(bool);

impl StartingStyleGuard {
    pub fn enter() -> Self {
        Self(STARTING.replace(true))
    }
}

impl Drop for StartingStyleGuard {
    fn drop(&mut self) {
        STARTING.set(self.0);
    }
}

/// One enclosing query. Nested rules share their parent chain by index.
pub(crate) struct ContainerQuery {
    pub(crate) parent: u32,
    conditions: Vec<ContainerCondition>,
    /// `@starting-style`, which queries no container.
    starting: bool,
}

impl ContainerQuery {
    pub(crate) fn new(parent: u32, conditions: Vec<ContainerCondition>) -> Self {
        Self { parent, conditions, starting: false }
    }

    pub(crate) fn starting_style(parent: u32) -> Self {
        Self { parent, conditions: Vec::new(), starting: true }
    }

    pub(crate) fn matches<E: SelectorElement>(&self, queries: QueryContext<'_, E>, registry: &crate::Registry) -> bool {
        if self.starting {
            return STARTING.get();
        }
        self.conditions.iter().any(|c| queries.matches(c, registry))
    }
}

impl ContainerRule {
    pub(crate) fn matches_call<E: SelectorElement>(&self, scope: ContainerScope<'_>, parent: Option<E>,
        style: &ComputedStyle, registry: &crate::Registry, vp: crate::ViewportCtx) -> bool {
        let queries = scope.queries(vp, Some(style), parent);
        self.conditions.iter().any(|c| queries.matches(c, registry))
    }
}

impl<E: SelectorElement> QueryContext<'_, E> {
    fn matches(self, c: &ContainerCondition, registry: &crate::Registry) -> bool {
        let named = |names: &[String]| c.name.as_ref().is_none_or(|name| names.contains(name));
        let ancestors = self.scope.ancestors;
        let parent_named = self.parent.is_some_and(|(_, p)| named(&p.box_style.fx.container_names));
        let Some(condition) = &c.condition else {
            return parent_named || ancestors.iter().any(|e| named(&e.names));
        };
        // Select a single container capable of answering every feature, even
        // across the branches of an OR. Unknown syntax invalidates the query,
        // whereas a known feature can have an unknown *value* (no box).
        if crate::container_query::has_unknown(condition) { return false }
        let sized = leaves_any(condition, &|leaf| matches!(leaf, ContainerLeaf::Size(_)));
        let styled = leaves_any(condition, &|leaf| matches!(leaf, ContainerLeaf::Style(_)));
        let scrolled = leaves_any(condition, &|leaf| matches!(leaf, ContainerLeaf::Scroll(_)));
        let anchored = leaves_any(condition, &|leaf| matches!(leaf, ContainerLeaf::Anchored(_)));
        let eligible = |e: &ContainerEntry| {
            let inline = if e.vertical { "height" } else { "width" };
            let needs_block = || leaves_any(condition, &|leaf| matches!(leaf,
                ContainerLeaf::Size(f) if f.name != inline && f.name != "inline-size"));
            named(&e.names) && (!scrolled || e.scroll.is_some()) && (!anchored || e.anchored)
                && (!sized || e.kind == ContainerType::Size || e.kind == ContainerType::InlineSize && !needs_block())
        };
        let typed = sized || scrolled || anchored;
        let entry = if typed || !parent_named {
            let Some(i) = ancestors.iter().rposition(eligible) else { return false };
            Some(i)
        } else {
            None
        };
        let style_parent = self.parent.filter(|(_, p)| parent_named && (!typed || p.box_style.is_query_container()
            && entry == ancestors.len().checked_sub(1)));
        if styled && style_parent.is_none() && entry.is_none() { return false }
        condition.eval(&|leaf| match leaf {
            ContainerLeaf::Size(f) => matches_size(f, self.scope, entry?, self.viewport),
            ContainerLeaf::Anchored(c) => {
                let selected = ancestors[entry?].fallback.as_deref();
                c.eval_strict(&|f| Some(f.matches(selected)))
            }
            ContainerLeaf::Scroll(c) => {
                let (state, space) = ancestors[entry?].scroll?;
                c.eval_strict(&|f| Some(f.matches(state, space)))
            }
            ContainerLeaf::Style(c) => c.eval_strict(&|f| {
                let needs_tree = crate::tree_count::needs_element(&f.tokens);
                let (el, style, tree) = if let Some((el, style)) = style_parent {
                    (Some(el), style, needs_tree.then(|| crate::TreeCountCtx::for_element(el)))
                } else {
                    let entry = &ancestors[entry?];
                    let element = entry.tree.and_then(|tree| tree.element_key)
                        .filter(|_| crate::share_meta::has_attr_fn(&f.tokens))
                        .and_then(|key| std::iter::successors(self.parent.map(|p| p.0),
                            |e| e.parent_element().or_else(|| e.shadow_host_above()))
                            .find(|e| e.nth_cache_keys().is_some_and(|k| k.0 == key)));
                    (element, entry.style.as_deref()?, entry.tree)
                };
                let mut query = vec![Token::Function("style".into())];
                query.extend_from_slice(&f.tokens);
                query.push(Token::RightParen);
                Some(eval_style_query(&query, |name| el?.attr(name).map(str::to_string),
                    tree, style, registry, self.viewport))
            }),
        }) == Some(true)
    }
}

fn matches_size(f: &MediaFeature, scope: ContainerScope<'_>, index: usize, vp: crate::ViewportCtx) -> Option<bool> {
    let entry = &scope.ancestors[index];
    let size = entry.size?;
    let evaluated;
    let value = if let MediaValue::Dynamic(tokens) = &f.value {
        let substituted;
        let tokens = if crate::values::contains_var(tokens) {
            substituted = crate::values::substitute_vars(tokens, &mut |name| {
                entry.style.as_ref()?.custom_properties.get(name).cloned()
            }, 0)?;
            if has_random(&substituted) { return None }
            &substituted
        } else { tokens };
        // The prelude resolves units on the query container, against
        // its own ancestors, with independent fallbacks for each axis.
        let (cq_width, cq_height) = if has_container_unit(tokens) {
            ContainerScope { ancestors: &scope.ancestors[..index] }.sizes()
        } else { (None, None) };
        let _units = crate::values::UnitExtrasGuard::push(crate::values::UnitExtras {
            cq_width, cq_height, vertical: entry.vertical,
            ahem: entry.font_metrics.ahem, root_ahem: entry.root_font_ahem,
            font_ratios: entry.font_metrics.ratios, root_line_height: entry.root_line_height,
            sibling_index: entry.tree.map(|t| t.sibling_index),
            sibling_count: entry.tree.map(|t| t.sibling_count),
            ..Default::default()
        });
        let ctx = crate::values::LengthCtx {
            viewport_width: vp.width, viewport_height: vp.height,
            font_size: entry.font_size, root_font_size: entry.root_font_size,
            line_height: Some(entry.line_height), ..Default::default()
        };
        evaluated = crate::media::eval_value(tokens, &ctx)?;
        &evaluated
    } else { &f.value };
    let (actual, wanted) = match f.name.as_str() {
        "width" | "inline-size" | "height" | "block-size" => {
            let horizontal = match f.name.as_str() {
                "width" => true,
                "height" => false,
                name => (name == "inline-size") != entry.vertical,
            };
            let actual = if horizontal { size.width } else { size.height };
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
    fn anchored_queries_select_the_nearest_eligible_box() {
        use super::{ContainerEntry, ContainerScope};
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@container anchored(fallback: none) { span { order: 1 } }
             @container anchored((fallback) and (fallback: --Plan flip-inline)) { span { order: 2 } }
             @container anchored(fallback: any top) { span { order: 3 } }"));
        let container = engine.compute_style(El("div"), None,
            &crate::parse_inline_style("container-type:anchored inline-size"), Default::default());
        assert_eq!(read(&container, "container-type"), "inline-size anchored");
        let mut entries = [ContainerEntry::new(&container, None, None), ContainerEntry::default()];
        for (option, order) in [(None, "1"), (Some("--Plan flip-inline"), "2"), (Some("--plan flip-inline"), "0"),
            (Some("left top"), "3"), (Some("bottom"), "0")] {
            entries[0].fallback = option.map(Into::into);
            let style = engine.compute_style_scoped_cq(El("span"), None, &[], Default::default(),
                None, Default::default(), ContainerScope { ancestors: &entries });
            assert_eq!(read(&style, "order"), order);
        }
    }

    #[test]
    fn function_descriptors_use_call_site_containers() {
        use super::{ContainerEntry, ContainerScope, ContainerType};
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@function --n() { --value: 1; @media all { @container card (width >= 50px) {
                --value: 2; @container (height > 90px) { result: 3; }
            } } result: var(--value); @container (height > 100px) { result: 4; } }
            div { order: --n() }"));
        for (w, h, expected) in [(25., 70., "1"), (55., 95., "2"), (75., 105., "4")] {
            let entries = [ContainerEntry { names: vec!["card".into()], kind: ContainerType::Size,
                size: Some(makepad_web_types::Size::new(w, h)), ..Default::default() }];
            let style = engine.compute_style_scoped_cq(El("div"), None, &[], Default::default(),
                None, Default::default(), ContainerScope { ancestors: &entries });
            assert_eq!(read(&style, "order"), expected);
        }
    }

    #[test]
    fn named_style_query_reads_attributes_on_the_selected_ancestor() {
        use super::{ContainerEntry, ContainerScope, SelectorElement};
        #[derive(Clone, Copy)]
        struct Node(u64);
        impl SelectorElement for Node {
            fn local_name(&self) -> &str { ["html", "div", "span"][self.0 as usize] }
            fn id(&self) -> Option<&str> { None }
            fn has_class(self, _: &str) -> bool { false }
            fn attr(&self, name: &str) -> Option<&str> {
                (name == "data-value").then_some(if self.0 == 0 { "outer" } else { "inner" })
            }
            fn parent_element(self) -> Option<Self> { self.0.checked_sub(1).map(Node) }
            fn prev_element_sibling(self) -> Option<Self> { None }
            fn next_element_sibling(self) -> Option<Self> { None }
            fn first_element_child(self) -> Option<Self> { None }
            fn is_empty(self) -> bool { self.0 == 2 }
            fn is_root(self) -> bool { self.0 == 0 }
            fn pseudo_state(self) -> crate::PseudoState { Default::default() }
            fn nth_cache_keys(self) -> Option<(u64, u64, u64)> { Some((self.0, self.0 + 3, 0)) }
        }
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "html { container-name: top; --value: 'outer'; --word: outer }
             @container top style(--value: attr(data-value)) { span { order: 2 } }
             @container top style(--value: attr({data-value})) and style(--word: attr({data-value type(<custom-ident>)})) {
                 span { width: 7px }
             }"));
        assert!(engine.has_dynamic_container_queries());
        let root = engine.compute_style(Node(0), None, &[], Default::default());
        let parent = engine.compute_style(Node(1), Some(&root), &[], Default::default());
        let ancestors = [ContainerEntry::new(&root, None, Some(crate::TreeCountCtx::for_element(Node(0))))];
        let child = engine.compute_style_scoped_cq(Node(2), Some(&parent), &[], Default::default(),
            None, Default::default(), ContainerScope { ancestors: &ancestors });
        assert_eq!(read(&child, "order"), "2");
        assert_eq!(read(&child, "width"), "7px");
    }

    #[test]
    fn style_queries_compare_parent_defaults_and_preserve_spaces() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "html { --a: old; --b: yes }
             div { --a: new; --s: x   y }
             @container style(--b: inherit) and style(--b: unset) { span { order: 1 } }
             @container style(--a: inherit) or style(--a: unset) { span { order: 2 } }
             @container style(--s: x   y) { span { width: 9px } }
             @container style(--s: x y) { span { width: 5px } }"));
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        let parent = engine.compute_style(El("div"), Some(&root), &[], Default::default());
        let child = engine.compute_style(El("span"), Some(&parent), &[], Default::default());
        assert_eq!(read(&child, "order"), "1");
        assert_eq!(read(&child, "width"), "9px");
    }

    #[test]
    fn mixed_features_and_variables_use_the_same_container() {
        use super::{ContainerEntry, ContainerScope, Size};
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "html { display: block; container-type: size; --limit: 60px; --label: outer }
             div { --limit: 120px; --label: inner }
             @container (width > var(--limit)) and style(--label: outer) { span { order: 2 } }
             @container (width: var(--missing, 100px)) { span { width: 3px } }
             @container (width: 1px) or style(--label: outer) { span { height: 5px } }
             @container (width) or (unknown) { span { order: 4 } }
             @container style(--label: outer) or (unknown: yes) { span { height: 8px } }"));
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        let div = engine.compute_style(El("div"), Some(&root), &[], Default::default());
        let style = |size| engine.compute_style_scoped_cq(El("span"), Some(&div), &[], Default::default(),
            None, Default::default(), ContainerScope { ancestors: &[ContainerEntry::new(&root, size, None)] });
        let child = style(Some(Size::new(100., 40.)));
        assert_eq!(read(&child, "order"), "2");
        assert_eq!(read(&child, "width"), "3px");
        assert_eq!(read(&child, "height"), "5px");
        assert_eq!(read(&style(None), "height"), "5px");
    }

    #[test]
    fn registered_style_queries_ignore_powerless_hues() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@property --c { syntax: '<color>'; inherits: false; initial-value: transparent }
             html { --c: oklch(50% 0.000003 45) }
             @container style(--c: oklch(50% 0.000003 200)) { div { order: 1 } }
             @container style(--c: oklch(50% 0.01 200)) { div { order: 2 } }"));
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        let div = engine.compute_style(El("div"), Some(&root), &[], Default::default());
        assert_eq!(read(&div, "order"), "1");
    }

    #[test]
    fn prelude_uses_the_container_face_and_root_line_height() {
        use super::{ContainerEntry, ContainerScope};
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@container (width: 10ex) and (width: 20rcap) and (width: 5rlh) { span { order: 2 } }"));
        let root = engine.compute_style(El("html"), None, &crate::parse_inline_style("font:10px/32px Ahem"), Default::default());
        let container = engine.compute_style(El("div"), Some(&root),
            &crate::parse_inline_style("display:block; container-type:inline-size; font:20px/24px Ahem"), Default::default());
        let entries = [ContainerEntry::new(&container, Some(makepad_web_types::Size::new(160., 50.)), None)];
        let child = engine.compute_style_scoped_cq(El("span"), Some(&container),
            &crate::parse_inline_style("font:12px serif"), Default::default(), None, Default::default(),
            ContainerScope { ancestors: &entries });
        assert_eq!(read(&child, "order"), "2");
    }

    #[test]
    fn prelude_and_keyframes_use_their_own_container_axes() {
        use super::{ContainerEntry, ContainerScope, ContainerType};
        use makepad_web_types::Size;
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@container (width = 50cqb) and (height = 25cqi) { div { order: 2 } }
             @container (width = 100cqw) { div { z-index: 3 } }"));
        let entry = |kind, w, h, vertical| ContainerEntry {
            kind, size: Some(Size::new(w, h)), vertical, ..Default::default()
        };
        let mut ancestors = [
            entry(ContainerType::Size, 80., 160., false),
            entry(ContainerType::InlineSize, 32., 90., false),
            entry(ContainerType::Size, 16., 40., true),
        ];
        let compute = |ancestors: &[ContainerEntry]| engine.compute_style_scoped_cq(
            El("div"), None, &crate::parse_inline_style("animation-name: move"), Default::default(),
            None, Default::default(), ContainerScope { ancestors });
        let style = compute(&ancestors);
        assert_eq!(read(&style, "order"), "2");
        assert_eq!(read(&style, "z-index"), "auto", "the queried box cannot be its own unit basis");
        let (key, _) = engine.compute_keyframe_style(&style, None,
            &crate::parse_inline_style("top:25cqh;left:50cqw"), Default::default());
        assert_eq!(read(&key, "top"), "10px");
        assert_eq!(read(&key, "left"), "8px");
        let base = engine.compute_style_scoped_cq(El("div"), None, &[], Default::default(), None,
            Default::default(), ContainerScope { ancestors: &ancestors });
        let (script_key, _) = engine.compute_keyframe_style(&base, None,
            &crate::parse_inline_style("left:50cqw"), Default::default());
        assert_eq!(read(&script_key, "left"), "8px");
        ancestors[1].size = Some(Size::new(40., 90.));
        assert_eq!(read(&compute(&ancestors), "order"), "0");
    }

    #[test]
    fn container_units_have_a_definite_basis_before_first_layout() {
        use super::{ContainerEntry, ContainerScope};
        let engine = StyleEngine::new();
        let parent = engine.compute_style(El("div"), None, &crate::parse_inline_style(
            "container-type:size; width:240px; height:120px"), Default::default());
        let sample = |size| {
            let ancestors = [ContainerEntry::new(&parent, size, None)];
            let style = engine.compute_style_scoped_cq(El("div"), Some(&parent), &[], Default::default(),
                None, Default::default(), ContainerScope { ancestors: &ancestors });
            let (key, _) = engine.compute_keyframe_style(&style, Some(&parent),
                &crate::parse_inline_style("left:25cqw; top:50cqh"), Default::default());
            (read(&key, "left"), read(&key, "top"))
        };
        assert_eq!(sample(None), ("60px".into(), "60px".into()));
        assert_eq!(sample(Some(makepad_web_types::Size::new(160., 100.))), ("40px".into(), "50px".into()));
    }

    #[test]
    fn ineligible_size_queries_are_unknown_even_when_layout_has_a_size() {
        let engine = StyleEngine::new();
        for tag in ["table", "td", "tr", "span"] {
            let style = engine.compute_style(El(tag), Some(&Default::default()),
                &crate::parse_inline_style("container-type:size"), Default::default());
            let entry = super::ContainerEntry::new(&style, Some(makepad_web_types::Size::new(90., 20.)), None);
            assert_eq!(entry.kind, super::ContainerType::Size);
            assert_eq!(entry.size, None, "{tag}");
            let outer = super::ContainerEntry { kind: super::ContainerType::Size,
                size: Some(makepad_web_types::Size::new(300., 200.)), ..Default::default() };
            assert_eq!(super::ContainerScope { ancestors: &[outer, entry] }.sizes(), (Some(300.), Some(200.)));
        }
        let atomic = engine.compute_style(El("span"), Some(&Default::default()),
            &crate::parse_inline_style("display:inline-block; container-type:size"), Default::default());
        let size = Some(makepad_web_types::Size::new(90., 20.));
        assert_eq!(super::ContainerEntry::new(&atomic, size, None).size, size);
    }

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

    #[test]
    fn container_conditions_serialize_canonically_and_group_their_rules() {
        let prelude = |q: &str| {
            let rules = crate::parser::cssom_rules(&format!("@container {q} {{ a {{ }} }}"), crate::parser::RuleContext::Sheet, false);
            rules.first().map(|r| {
                assert_eq!((r.kind.interface(), r.children.len()), ("CSSContainerRule", 1), "{q}");
                r.prelude.trim_start_matches("@container ").to_owned()
            })
        };
        for (written, canonical) in [
            ("(  wiDTh  )", "(width)"),
            ("(   MAX-WIDTH:100px  )", "(max-width: 100px)"),
            ("(100px>WIDTH>10px)", "(100px > width > 10px)"),
            ("(calc(1em + 1px) >= width >= max(10em, 10px))", "(calc(1em + 1px) >= width >= max(10em, 10px))"),
            ("(width),(height) ,--foo", "(width), (height), --foo"),
            ("NAMe   (inline-sizE  < 1300px )", "NAMe (inline-size < 1300px)"),
            ("STyle(--foo:    )", "style(--foo: )"),
            ("style(--foo:bar   baz)", "style(--foo: bar   baz)"),
            ("style(  ( --FOO: BAR) OR ( prop: val  ) )", "style((--FOO: BAR) or ( prop: val  ))"),
            ("style (--foo: bar)", "style (--foo: bar)"),
            ("style(100px  > --a >10px)", "style(100px > --a > 10px)"),
        ] {
            assert_eq!(prelude(written).as_deref(), Some(canonical), "{written}");
        }
        for invalid in ["name screen", "not", "none (width)", "(width),", "and (width)"] {
            assert_eq!(prelude(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn container_style_and_name_queries_ask_the_parent() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "html { --a: 10px; container-name: top; }
             @container top style(--a: 10px) { div { order: 1 } }
             @container other style(--a: 10px) { div { order: 2 } }
             @container top { div { z-index: 3 } }
             @container style(5px < --a <= 10px) { div { width: 5px } }
             @container style(--a: 10px !important) and style(--a) { div { height: 7px } }
             @container style(--a: 10px) or foo(x) { div { min-width: 1px } }
             @container not style(10px < --a > 1px) { div { min-height: 1px } }
             @container missing, style(--a) { div { max-width: 2px } }",
        ));
        let html = engine.compute_style(El("html"), None, &[], Default::default());
        let div = engine.compute_style(El("div"), Some(&html), &[], Default::default());
        for (property, value) in [("order", "1"), ("z-index", "3"), ("width", "5px"), ("height", "7px"),
            ("max-width", "2px")] {
            assert_eq!(read(&div, property), value, "{property}");
        }
        assert_eq!(read(&div, "min-height"), "auto", "an invalid feature stays unknown under `not`");
        assert_eq!(read(&div, "min-width"), "auto", "an unknown term makes the query unknown");
    }

    #[test]
    fn supports_selector_is_strict_and_at_rule_text_is_canonical() {
        let supports = crate::eval_supports_str;
        for yes in ["selector(div + .c)", "selector(::details-content::before)", "selector(::details-content:lang(en))",
            "selector(select::picker(select))", "selector(::picker-icon)", "selector(input::-webkit-slider-thumb)",
            "font-format(woff)", "at-rule(@swash)", "named-feature(anchor-position-follows-transforms)"] {
            assert!(supports(yes), "{yes}");
        }
        for no in ["selector(div, div)", "selector(:is(:foo, div))", "selector(:where())", "selector(:has(:has(a)))",
            "selector(:is(::after))", "selector(::-webkit-asdf)", "selector(::details-content::part(a))",
            "selector(::details-content:has(a))", "selector(select::picker())", "font-format(\"woff\")",
            "at-rule(@charset)", "named-feature(color)"] {
            assert!(!supports(no), "{no}");
        }
        let rules = crate::parser::cssom_rules("@supports at-rule( @a\\ b ) and (top: 0) { }",
            crate::parser::RuleContext::Sheet, false);
        assert_eq!(rules[0].prelude, "@supports at-rule(@a\\ b) and (top: 0)");
    }

    #[test]
    fn container_shorthand_and_units_serialize_and_validate() {
        for (value, canonical) in [("none / normal", "none"), ("FOO/size", "FOO / size"), ("foo bar / normal", "foo bar"),
            ("none / inline-size", "none / inline-size"), ("normal / SIZE", "normal / size")] {
            let declared = crate::get_inline_property(&format!("container: {value}"), "container");
            assert_eq!(declared, canonical, "{value}");
        }
        let initial = crate::tokenizer::tokenize("10cqw");
        assert!(crate::registered::PropertyRule::new("--a", "<length>", false, Some(&initial)).is_none());
    }

    #[test]
    fn a_rule_that_looks_like_a_custom_property_is_ignored() {
        let css = ".a { color: red } --x:hover { } .b { color: red }";
        assert_eq!(crate::parser::cssom_rules(css, crate::parser::RuleContext::Sheet, false).len(), 2);
        assert_eq!(parse_stylesheet(css).rules.len(), 2);
    }
}
