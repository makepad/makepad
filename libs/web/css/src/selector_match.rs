#![forbid(unsafe_code)]
//! Element matching for CSS selectors and relative selectors.

use makepad_compact_str::CompactStr;
use crate::nth_cache::{sibling_index, NthIndexCache, NthKind};
use crate::selector::{
    heading_level, lang_range_matches, AttrCase, AttrOp, Combinator, ComplexSelector, Compound, NsPrefix, PseudoClass, RelativeSelector,
    SelectorElement, SelectorList, SimpleSelector, HTML_CI_ATTRS,
};

/// What one match reads besides the element: the `:scope` root, sibling-position cache and document locations.
/// The cache is borrowed mutably, so each nested match takes it through `re`.
#[derive(Default)]
pub(crate) struct Cx<'a> {
    pub(crate) scope: Option<&'a ElementPath>,
    pub(crate) nth: Option<&'a mut NthIndexCache>,
    pub(crate) locations: Option<&'a crate::navigation::Locations>,
}

impl<'a> Cx<'a> {
    pub(crate) fn new(scope: Option<&'a ElementPath>, nth: Option<&'a mut NthIndexCache>) -> Self {
        Self { scope, nth, locations: None }
    }

    /// The same context for one nested match.
    fn re(&mut self) -> Cx<'_> {
        Cx { scope: self.scope, nth: self.nth.as_deref_mut(), locations: self.locations }
    }

    /// The context without the cache, for matches inside a sibling count.
    fn uncached(&self) -> Cx<'a> {
        Cx { scope: self.scope, nth: None, locations: self.locations }
    }

    fn position<E: SelectorElement>(&mut self, el: E, kind: NthKind) -> i32 {
        NthIndexCache::position(self.nth.as_deref_mut(), el, kind)
    }
}

/// Unique path from document root to an element (0-based child indices from root down),
/// used to identify an active `@scope` root without requiring `PartialEq` on `SelectorElement`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ElementPath { Virtual, ShadowHost, Element(Vec<u32>) }

impl ElementPath {
    pub(crate) const VIRTUAL: Self = Self::Virtual;
    pub(crate) fn is_virtual(&self) -> bool { matches!(self, Self::Virtual) }

    pub(crate) fn of<E: SelectorElement>(mut el: E) -> Self {
        if el.shadow_host_argument().is_some() { return Self::ShadowHost; }
        let mut path = Vec::new();
        loop {
            let mut idx = 0u32;
            let mut prev = el.prev_element_sibling();
            while let Some(s) = prev {
                idx += 1;
                prev = s.prev_element_sibling();
            }
            path.push(idx);
            match el.parent_element() {
                Some(p) => el = p,
                None => break,
            }
        }
        path.reverse();
        Self::Element(path)
    }

    pub(crate) fn matches<E: SelectorElement>(&self, mut el: E) -> bool {
        let Self::Element(path) = self else {
            return matches!(self, Self::ShadowHost) && el.shadow_host_argument().is_some();
        };
        if el.shadow_host_argument().is_some() { return false; }
        let mut depth = path.len();
        loop {
            if depth == 0 {
                return false;
            }
            depth -= 1;
            let mut idx = 0u32;
            let mut prev = el.prev_element_sibling();
            while let Some(s) = prev {
                idx += 1;
                if idx > path[depth] {
                    return false;
                }
                prev = s.prev_element_sibling();
            }
            if idx != path[depth] {
                return false;
            }
            match el.parent_element() {
                Some(p) => el = p,
                None => return depth == 0,
            }
        }
    }
}

impl SelectorList {
    /// True when any selector of the list (without a pseudo-element) matches.
    pub fn matches<E: SelectorElement>(&self, el: E) -> bool {
        self.matches_in_scope(el, None)
    }

    /// True when any selector of the list matches `el` with `scope_el` as `:scope`.
    pub fn matches_with_scope<E: SelectorElement>(&self, el: E, scope_el: Option<E>) -> bool {
        let path = scope_el.map(ElementPath::of);
        self.matches_in_scope(el, path.as_ref())
    }

    pub(crate) fn matches_in_scope<E: SelectorElement>(&self, el: E, scope_root: Option<&ElementPath>) -> bool {
        self.matches_cx(el, Cx::new(scope_root, None))
    }

    fn matches_cx<E: SelectorElement>(&self, el: E, mut cx: Cx<'_>) -> bool {
        self.selectors.iter().any(|s| s.pseudo_element.is_none() && s.matches_cx(el, cx.re()))
    }
}

// A featureless document or shadow root can anchor :scope, including the zero-specificity
// :where(:scope) that nesting uses for a leading combinator.
fn matches_virtual_root(c: &crate::selector::Compound) -> bool {
    !c.simples.is_empty() && c.simples.iter().all(|s| match s {
        SimpleSelector::Pseudo(PseudoClass::Scope) => true,
        SimpleSelector::Pseudo(PseudoClass::Where(list) | PseudoClass::Is(list)) => list.selectors.iter()
            .any(|s| s.pseudo_element.is_none() && s.slotted.is_none() && s.compounds.len() == 1 && matches_virtual_root(&s.compounds[0])),
        _ => false,
    })
}

/// What a featureless shadow host answers to a simple selector (Selectors 4
/// §3.2.3): `None` when it may not be asked, which `:not()` keeps unanswered.
fn host_answer<E: SelectorElement>(s: &SimpleSelector, el: E, mut cx: Cx<'_>) -> Option<bool> {
    let SimpleSelector::Pseudo(p) = s else { return None };
    match p {
        // `:has()` reaches into the host's shadow tree (`may_match_shadow_host` asks for a `:host` beside it).
        PseudoClass::Host(_) | PseudoClass::HostContext(_) | PseudoClass::Has(_) => Some(matches_pseudo(p, el, cx)),
        PseudoClass::Scope => matches_pseudo(p, el, cx).then_some(true),
        PseudoClass::Is(list) | PseudoClass::Where(list) => host_list_answer(list, el, cx.re()),
        // An arm that asks about the host lets the whole negation be asked: the arms it
        // cannot be asked about do not match it.
        PseudoClass::Not(list) => match host_list_answer(list, el, cx.re()) {
            Some(b) => Some(!b),
            None => list.selectors.iter().any(|s| host_compound_answer(&s.compounds[0], el, cx.re()) == Some(false))
                .then_some(true),
        },
        _ => None,
    }
}

fn host_list_answer<E: SelectorElement>(list: &SelectorList, el: E, mut cx: Cx<'_>) -> Option<bool> {
    let mut answer = Some(false);
    for s in &list.selectors {
        let mut one = host_compound_answer(&s.compounds[0], el, cx.re());
        // The host has no ancestor or sibling in its own shadow tree.
        if s.compounds.len() > 1 && one == Some(true) {
            one = Some(false);
        }
        match one {
            Some(true) => return Some(true),
            None => answer = None,
            Some(false) => {}
        }
    }
    answer
}

fn host_compound_answer<E: SelectorElement>(c: &Compound, el: E, mut cx: Cx<'_>) -> Option<bool> {
    let mut answer = Some(true);
    for s in &c.simples {
        match host_answer(s, el, cx.re()) {
            Some(false) => return Some(false),
            None => answer = None,
            Some(true) => {}
        }
    }
    answer
}

/// The host of the shadow tree `el` is in.
pub(crate) fn containing_host<E: SelectorElement>(mut el: E) -> Option<E> {
    while let Some(parent) = el.parent_element() {
        el = parent;
    }
    el.shadow_host_above()
}

fn in_shadow_tree<E: SelectorElement>(el: E) -> bool {
    containing_host(el).is_some()
}

impl Compound {
    fn may_match_shadow_host(&self, scoped: bool) -> bool {
        let simples = &self.simples;
        let host = simples.iter().any(|s| matches!(s, SimpleSelector::Pseudo(PseudoClass::Host(_) | PseudoClass::HostContext(_))));
        !simples.is_empty() && simples.iter().all(|s| match s {
            SimpleSelector::Pseudo(PseudoClass::Host(_) | PseudoClass::HostContext(_)) => true,
            SimpleSelector::Pseudo(PseudoClass::Has(_)) => host,
            SimpleSelector::Pseudo(PseudoClass::Scope) => scoped,
            SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l)) =>
                l.selectors.iter().any(|arm| arm.may_match_shadow_host(scoped)),
            // `:not(:not(:host))`: the negated list must itself ask about the host.
            SimpleSelector::Pseudo(PseudoClass::Not(l)) =>
                l.selectors.iter().any(|arm| arm.may_match_shadow_host(scoped)),
            _ => false,
        })
    }
}

impl ComplexSelector {
    pub(crate) fn may_match_shadow_host(&self, scoped: bool) -> bool {
        self.compounds.len() == 1 && self.compounds[0].may_match_shadow_host(scoped)
    }

    /// Matches the element against this selector, ignoring its pseudo-element.
    /// A `::slotted()` selector matches no element by itself.
    pub fn matches<E: SelectorElement>(&self, el: E) -> bool {
        self.matches_in_scope(el, None)
    }

    /// Matches `el` against this selector with `scope_el` as `:scope`.
    pub fn matches_with_scope<E: SelectorElement>(&self, el: E, scope_el: Option<E>) -> bool {
        let path = scope_el.map(ElementPath::of);
        self.matches_in_scope(el, path.as_ref())
    }

    pub(crate) fn matches_in_scope<E: SelectorElement>(&self, el: E, scope_root: Option<&ElementPath>) -> bool {
        self.matches_cx(el, Cx::new(scope_root, None))
    }

    /// `matches_in_scope`, reading sibling positions through `nth`.
    pub(crate) fn matches_in_scope_cached<E: SelectorElement>(&self, el: E, scope_root: Option<&ElementPath>,
        nth: Option<&mut NthIndexCache>) -> bool {
        self.matches_cx(el, Cx::new(scope_root, nth))
    }

    pub(crate) fn matches_cx<E: SelectorElement>(&self, el: E, cx: Cx<'_>) -> bool {
        self.part.is_none() && self.slotted.is_none() && self.match_from(el, cx)
    }

    /// Matches a `::part()` selector: `host` against the compounds, `part_el` against the
    /// part's state, with `scope` as `:scope` and sibling positions read through `nth`.
    pub(crate) fn matches_part_in_scope_cached<E: SelectorElement>(&self, host: E, names: &[String], part_el: E,
        scope: Option<&ElementPath>, mut nth: Option<&mut NthIndexCache>) -> bool {
        let Some(p) = self.part.as_ref() else { return false };
        p.names.iter().all(|n| names.iter().any(|name| n == name))
            && p.state.iter().all(|s| matches_simple(s, part_el, Cx::new(None, nth.as_deref_mut())))
            && self.match_from(host, Cx::new(scope, nth))
    }

    /// Matches a `::slotted()` selector: `slotted_el` against its argument
    /// and the slot it is assigned to against the rest.
    pub fn matches_slotted<E: SelectorElement>(&self, slotted_el: E, slot_el: E) -> bool {
        self.matches_slotted_cached(slotted_el, slot_el, None)
    }

    /// `matches_slotted`, reading sibling positions through `nth`.
    pub(crate) fn matches_slotted_cached<E: SelectorElement>(&self, slotted_el: E, slot_el: E,
        nth: Option<&mut NthIndexCache>) -> bool {
        if slotted_el.local_name() == "slot" && in_shadow_tree(slotted_el) {
            return false;
        }
        let mut cx = Cx::new(None, nth);
        self.slotted.as_ref().is_some_and(|c| c.simples.iter().all(|s| matches_simple(s, slotted_el, cx.re())))
            && self.match_from(slot_el, cx)
    }

    fn match_from<E: SelectorElement>(&self, el: E, mut cx: Cx<'_>) -> bool {
        let scope = cx.scope;
        self.walk(el, scope, |left| left.may_match_shadow_host(scope.is_some()),
            |c, e| c.simples.iter().all(|s| matches_simple(s, e, cx.re())))
    }

    /// Traverse the combinators right to left, letting the document test each
    /// compound including its own rules for a shadow host.
    pub fn matches_with<E: SelectorElement>(&self, el: E, test: impl FnMut(&Compound, E) -> bool) -> bool {
        self.walk(el, None, |_| true, test)
    }

    fn walk<E: SelectorElement>(
        &self, mut el: E, scope: Option<&ElementPath>, may_visit_host: impl Fn(&Compound) -> bool,
        mut test: impl FnMut(&Compound, E) -> bool,
    ) -> bool {
        use Combinator::*;
        let mut i = 0;
        // Only a descendant or general sibling can have a second candidate.
        // A chain of child and adjacent sibling combinators needs no stack.
        let mut retry = None;
        let mut alternatives = Vec::new();
        loop {
            let compound = &self.compounds[i];
            let mut candidate = if test(compound, el) {
                if i + 1 == self.compounds.len() { return true; }
                el.shadow_host_argument().is_none().then_some((i, el))
            } else { None };
            loop {
                let Some((from, node)) = candidate.take().or_else(|| retry.take()).or_else(|| alternatives.pop()) else { return false };
                let relation = self.compounds[from].combinator;
                let next = match relation {
                    Child | Descendant => {
                        let left = &self.compounds[from + 1];
                        let parent = node.parent_element().or_else(|| {
                            node.shadow_host_above().filter(|_| may_visit_host(left))
                        });
                        if (relation == Descendant || parent.is_none()) && from + 2 == self.compounds.len()
                            && scope.is_some_and(ElementPath::is_virtual) && matches_virtual_root(left)
                        {
                            return true;
                        }
                        parent
                    }
                    NextSibling | SubsequentSibling => node.prev_element_sibling(),
                };
                if let Some(next) = next {
                    if relation == SubsequentSibling || relation == Descendant && next.shadow_host_argument().is_none() {
                        if let Some(outer) = retry.replace((from, next)) { alternatives.push(outer); }
                    }
                    i = from + 1;
                    el = next;
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn deep_combinators_and_focus_walk_use_explicit_stacks() {
    #[derive(Clone, Copy)]
    struct Link(usize);
    impl SelectorElement for Link {
        fn local_name(&self) -> &str { "div" }
        fn id(&self) -> Option<&str> { None }
        fn has_class(self, _: &str) -> bool { false }
        fn attr(&self, _: &str) -> Option<&str> { None }
        fn parent_element(self) -> Option<Self> { self.0.checked_sub(1).map(Self) }
        fn prev_element_sibling(self) -> Option<Self> { None }
        fn next_element_sibling(self) -> Option<Self> { None }
        fn first_element_child(self) -> Option<Self> { (self.0 < 5000).then_some(Self(self.0 + 1)) }
        fn is_empty(self) -> bool { self.0 == 5000 }
        fn is_root(self) -> bool { self.0 == 0 }
        fn pseudo_state(self) -> crate::PseudoState { crate::PseudoState { focus: self.is_empty(), ..Default::default() } }
    }
    let chain = format!(":root{}:focus", " > div".repeat(5000));
    assert!(crate::parse_selector_str(&chain).unwrap().matches(Link(5000)));
    assert!(crate::parse_selector_str(":root > div div :focus").unwrap().matches(Link(5_000)));
    assert!(crate::parse_selector_str(":focus-within").unwrap().matches(Link(0)));
}

/// Whether the positive index is a term of the An+B series.
pub fn nth_matches(a: i32, b: i32, index: i32) -> bool {
    if a == 0 {
        return index == b;
    }
    // `a` and `b` reach the ends of the int range.
    let (a, d) = (i64::from(a), i64::from(index) - i64::from(b));
    d % a == 0 && d / a >= 0
}

fn has_focus_within<E: SelectorElement>(el: E) -> bool {
    if el.pseudo_state().focus { return true; }
    let mut pending = Vec::new();
    let mut child = el.first_element_child();
    while let Some(c) = child {
        if c.pseudo_state().focus { return true; }
        if let Some(next) = c.next_element_sibling() { pending.push(next); }
        child = c.first_element_child().or_else(|| pending.pop());
    }
    false
}

/// Match an attribute value after the caller has resolved its name, namespace and case rules.
pub fn attr_matches(actual: &str, op: AttrOp, wanted: &str, ignore_case: bool) -> bool {
    let eq = |a: &str, b: &str| if ignore_case { a.eq_ignore_ascii_case(b) } else { a == b };
    match op {
        AttrOp::Exists => true,
        AttrOp::Equals => eq(actual, wanted),
        AttrOp::Includes => !wanted.is_empty() && actual.split_ascii_whitespace().any(|p| eq(p, wanted)),
        AttrOp::ClassPrefix => actual.split_ascii_whitespace().any(|class| {
            class.strip_prefix(wanted).is_some_and(|suffix| !suffix.is_empty() && !suffix.starts_with('-'))
        }),
        AttrOp::DashMatch => eq(actual, wanted) || (actual.as_bytes().get(wanted.len()) == Some(&b'-')
            && actual.get(..wanted.len()).is_some_and(|prefix| eq(prefix, wanted))),
        AttrOp::Prefix => !wanted.is_empty() && actual.get(..wanted.len()).is_some_and(|prefix| eq(prefix, wanted)),
        AttrOp::Suffix => !wanted.is_empty() && actual.len().checked_sub(wanted.len())
            .and_then(|start| actual.get(start..)).is_some_and(|suffix| eq(suffix, wanted)),
        AttrOp::Substring if wanted.is_empty() || wanted.len() > actual.len() => false,
        // Keep short needles allocation-free. Use the standard substring search
        // for longer ones to avoid quadratic work on repeated prefixes.
        AttrOp::Substring if ignore_case && wanted.len() <= 16 => actual.as_bytes().windows(wanted.len())
            .any(|part| part.eq_ignore_ascii_case(wanted.as_bytes())),
        AttrOp::Substring if ignore_case => actual.to_ascii_lowercase().contains(&wanted.to_ascii_lowercase()),
        AttrOp::Substring => actual.contains(wanted),
    }
}

fn matches_ns<E: SelectorElement>(ns: &NsPrefix, el: E) -> bool {
    let wanted = match ns {
        NsPrefix::Any => return true,
        NsPrefix::None => None,
        NsPrefix::Named(uri) => Some(uri.as_ref()),
    };
    const SVG: &str = "http://www.w3.org/2000/svg";
    let actual = el.namespace_uri();
    if actual != Some(SVG) { return actual == wanted; }

    // The XML tree adapter uses the SVG element kind for other foreign
    // elements too. Resolve an unprefixed XML name at the nearest default
    // declaration, stopping at an SVG subtree or a change of element kind.
    let mut node = el;
    loop {
        if node.local_name() == "svg" { break; }
        if let Some(uri) = node.attr("xmlns") {
            return wanted == (!uri.is_empty()).then_some(uri);
        }
        let Some(parent) = node.parent_element() else {
            if node.is_root() { return wanted.is_none(); }
            break;
        };
        if parent.namespace_uri() != actual { break; }
        node = parent;
    }
    actual == wanted
}

fn matches_simple<E: SelectorElement>(s: &SimpleSelector, el: E, cx: Cx<'_>) -> bool {
    if el.shadow_host_argument().is_some() { return host_answer(s, el, cx) == Some(true); }
    match s {
        SimpleSelector::Universal(ns) => matches_ns(ns, el),
        SimpleSelector::Type(ns, name) => (*name == el.local_name()
            || (el.namespace_uri() == Some("http://www.w3.org/1999/xhtml") && el.local_name().eq_ignore_ascii_case(name)))
            && matches_ns(ns, el),
        SimpleSelector::Id(id) => el.id() == Some(id.as_str()),
        SimpleSelector::Class(class) => el.has_class(class),
        SimpleSelector::Attr { ns, name, authored, op, value, case } => {
            let test = |actual: &str| {
                if *op == AttrOp::Exists { return true; }
                // HTML §4.16.2: only consult the legacy list for an actual value.
                let ci = match case {
                    AttrCase::Default => !matches!(ns, NsPrefix::Named(_)) && HTML_CI_ATTRS.contains(&name.as_str())
                        && el.namespace_uri() == Some("http://www.w3.org/1999/xhtml"),
                    c => *c == AttrCase::Insensitive,
                };
                attr_matches(actual, *op, value, ci)
            };
            let check = |name: &str| match ns {
                NsPrefix::Any => el.matches_attr_ns(None, name, test),
                NsPrefix::Named(uri) => el.matches_attr_ns(Some(uri), name, test),
                NsPrefix::None => el.attr(name).is_some_and(test),
            };
            // The name as written matches any element; an HTML element also matches its
            // lowercase form, which the HTML parser gave its attributes (HTML §4.16.2).
            match authored {
                None => check(name),
                Some(written) => check(written) || (el.namespace_uri() == Some("http://www.w3.org/1999/xhtml") && check(name)),
            }
        }
        SimpleSelector::Pseudo(p) => matches_pseudo(p, el, cx),
        // Tests the pseudo-element's state: `ComplexSelector::matches_post_pseudo_state`.
        SimpleSelector::PostPseudo(_) => true,
    }
}

/// A pseudo-class that reads only the element and its tree, for matchers that share this answer.
pub fn matches_element_state<E: SelectorElement>(p: &PseudoClass, el: E) -> bool {
    matches_pseudo(p, el, Cx::new(None, None))
}

fn matches_pseudo<E: SelectorElement>(p: &PseudoClass, el: E, mut cx: Cx<'_>) -> bool {
    use PseudoClass as P;
    use crate::TargetRel;
    match p {
        P::FirstChild => el.prev_element_sibling().is_none(),
        P::LastChild => el.next_element_sibling().is_none(),
        P::OnlyChild => el.prev_element_sibling().is_none() && el.next_element_sibling().is_none(),
        P::FirstOfType => cx.position(el, NthKind::OfType) == 1,
        P::LastOfType => cx.position(el, NthKind::LastOfType) == 1,
        P::OnlyOfType => cx.position(el, NthKind::OfType) == 1 && cx.position(el, NthKind::LastOfType) == 1,
        P::NthChild { a, b, of } | P::NthLastChild { a, b, of } => {
            let forward = matches!(p, P::NthChild { .. });
            match of {
                None => nth_matches(*a, *b, cx.position(el, if forward { NthKind::Child } else { NthKind::LastChild })),
                // `of S` counts the siblings S matches: walked, so the count stays exact. The
                // siblings match S without the cache, which the count's caller holds.
                Some(list) => {
                    list.matches_cx(el, cx.re())
                        && nth_matches(*a, *b, sibling_index(el, forward, |s| list.matches_cx(s, cx.uncached())))
                }
            }
        }
        P::NthOfType { a, b } => nth_matches(*a, *b, cx.position(el, NthKind::OfType)),
        P::NthLastOfType { a, b } => nth_matches(*a, *b, cx.position(el, NthKind::LastOfType)),
        P::Not(list) => !list.matches_cx(el, cx),
        P::Is(list) | P::Where(list) => list.matches_cx(el, cx),
        P::Hover => el.pseudo_state().hover,
        P::Active => el.pseudo_state().active,
        P::Focus => el.pseudo_state().focus,
        P::FocusVisible => el.pseudo_state().focus_visible,
        P::FocusWithin => el.focus_within_hint().unwrap_or_else(|| has_focus_within(el)),
        P::Checked => el.pseudo_state().checked,
        P::Disabled => el.pseudo_state().disabled,
        P::Enabled => {
            !el.pseudo_state().disabled
                && ["button", "input", "select", "textarea", "option", "optgroup", "fieldset"]
                    .iter()
                    .any(|t| el.local_name().eq_ignore_ascii_case(t))
        }
        P::Required | P::Optional => {
            let applies = ["select", "textarea"].iter().any(|tag| el.local_name().eq_ignore_ascii_case(tag))
                || input_type_of(el).is_some_and(|t| !matches!(t.as_str(),
                    "hidden" | "range" | "color" | "submit" | "image" | "reset" | "button"));
            applies && (el.attr("required").is_some() == matches!(p, P::Required))
        }
        P::Valid => constraint_validity(el) == Some(true),
        P::Invalid => constraint_validity(el) == Some(false),
        P::ReadOnly | P::ReadWrite => is_read_write(el) == matches!(p, P::ReadWrite),
        P::PlaceholderShown => placeholder_shown(el),
        P::Indeterminate => is_indeterminate(el),
        P::Default => is_default(el),
        P::InRange => range_state(el) == Some(true),
        P::OutOfRange => range_state(el) == Some(false),
        P::HostContext(c) => {
            let Some(mut cur) = el.shadow_host_argument().filter(|_| el.matches_shadow_host()) else { return false };
            loop {
                if c.simples.iter().all(|s| matches_simple(s, cur, cx.re())) { return true; }
                let above = cur.parent_element().or_else(|| cur.shadow_host_above().and_then(|h| h.shadow_host_argument()));
                let Some(above) = above else { return false };
                cur = above;
            }
        }
        P::HasSlotted(None) => el.any_slotted(&mut |_| true),
        P::HasSlotted(Some(list)) => el.any_slotted(&mut |node| node.is_some_and(|n| list.matches_cx(n, cx.uncached()))),
        P::Link => el.pseudo_state().link,
        P::Visited => el.pseudo_state().visited,
        P::LinkTo(location) => cx.locations.is_some_and(|locations| locations.matches(el, location)),
        P::RelativeVisited => false,
        P::RelativeLink | P::AnyLink => {
            let state = el.pseudo_state();
            state.link || state.visited
        }
        P::Root => el.is_root(),
        P::Scope => cx.scope.map_or_else(|| el.is_root(), |root| root.matches(el)),
        P::Target => el.is_target(),
        P::Modal => el.is_modal(),
        P::PopoverOpen => el.is_popover_open(),
        P::Empty => el.is_empty(),
        P::Host(c) => {
            el.matches_shadow_host() && c.as_ref().is_none_or(|c| c.simples.iter().all(|s|
                matches_simple(s, el.shadow_host_argument().unwrap_or(el), cx.re())))
        }
        P::Defined => !el.pseudo_state().undefined,
        P::AnimatedImage => el.is_animated_image(),
        P::Meter(region) => el.local_name() == "meter" && crate::ua::meter(el).1 == *region,
        P::CustomState(name) => el.has_custom_state(name),
        P::Has(rel) => rel.iter().any(|r| r.matches_with(el, |c, e| {
            c.simples.iter().all(|s| matches_simple(s, e, cx.re()))
        })),
        P::Lang(ranges) => matches_lang(el, ranges),
        P::Dir(d) => directionality(el) == *d,
        P::Fullscreen => el.is_fullscreen(),
        P::TargetCurrent => el.scroll_target_rel() == Some(TargetRel::Current),
        P::TargetBefore => el.scroll_target_rel() == Some(TargetRel::Before),
        P::TargetAfter => el.scroll_target_rel() == Some(TargetRel::After),
        P::Heading(levels) => heading_level(el.local_name(), el, |e, name| e.attr(name).map(str::to_string),
                |e| e.parent_element().or_else(|| e.shadow_host_above()))
            .is_some_and(|level| levels.is_empty() || levels.contains(&level)),
        P::Open => matches!(el.local_name(), "details" | "dialog") && el.attr("open").is_some(),
        P::HighlightName(_) | P::SearchCurrent(_) | P::Never => false,
    }
}

/// The lowercased type of an `<input>`.
fn input_type_of<E: SelectorElement>(el: E) -> Option<String> {
    el.local_name().eq_ignore_ascii_case("input")
        .then(|| el.attr("type").unwrap_or("text").trim().to_ascii_lowercase())
}

fn value_of<E: SelectorElement>(el: E) -> String {
    el.control_value().unwrap_or_else(|| el.attr("value").unwrap_or("").to_owned())
}

/// HTML `:read-write`: a mutable text field, or an element that is being edited.
/// A text control the user can change. `disabled` may also come from an ancestor, which only the state knows.
fn can_edit<E: SelectorElement>(el: E) -> bool {
    el.attr("readonly").is_none() && el.attr("disabled").is_none() && !el.pseudo_state().disabled
}

fn is_read_write<E: SelectorElement>(el: E) -> bool {
    if let Some(ty) = input_type_of(el) {
        return !matches!(ty.as_str(), "hidden" | "checkbox" | "radio" | "file" | "submit" | "image" | "reset"
            | "button" | "range" | "color")
            && can_edit(el);
    }
    if el.local_name().eq_ignore_ascii_case("textarea") {
        return can_edit(el);
    }
    let mut cur = Some(el);
    while let Some(e) = cur {
        match e.attr("contenteditable") {
            Some(v) if v.eq_ignore_ascii_case("false") => return false,
            Some(v) if v.is_empty() || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("plaintext-only") => return true,
            _ => cur = e.parent_element(),
        }
    }
    false
}

fn placeholder_shown<E: SelectorElement>(el: E) -> bool {
    let takes_one = el.local_name().eq_ignore_ascii_case("textarea") || input_type_of(el).is_some_and(|t| !matches!(t.as_str(),
        "hidden" | "checkbox" | "radio" | "file" | "submit" | "image" | "reset" | "button" | "range" | "color"
        | "date" | "month" | "week" | "time" | "datetime-local"));
    if !takes_one || el.attr("placeholder").is_none() { return false; }
    match el.control_value() {
        Some(value) => value.is_empty(),
        None if el.local_name().eq_ignore_ascii_case("textarea") => el.is_empty(),
        None => el.attr("value").is_none_or(str::is_empty),
    }
}

fn is_indeterminate<E: SelectorElement>(el: E) -> bool {
    if el.local_name().eq_ignore_ascii_case("progress") {
        return el.attr("value").is_none();
    }
    match input_type_of(el).as_deref() {
        Some("checkbox") => el.is_indeterminate_checkbox(),
        // A radio button is indeterminate while none of its group is checked.
        Some("radio") => !radio_group_checked(el),
        _ => false,
    }
}

fn radio_group_checked<E: SelectorElement>(el: E) -> bool {
    if el.pseudo_state().checked { return true; }
    let Some(name) = el.attr("name").filter(|n| !n.is_empty()) else { return false };
    let is_form = |e: E| e.local_name().eq_ignore_ascii_case("form");
    let mut root = el;
    while !is_form(root) {
        let Some(parent) = root.parent_element() else { break };
        root = parent;
    }
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if input_type_of(node).as_deref() == Some("radio") && node.attr("name") == Some(name) && node.pseudo_state().checked {
            return true;
        }
        let mut child = node.first_element_child();
        while let Some(c) = child {
            // Outside a form, the radios inside one belong to that form's groups.
            if is_form(root) || !is_form(c) { stack.push(c); }
            child = c.next_element_sibling();
        }
    }
    false
}

/// Two handles on one element: the same place in the same tree.
fn same_element<E: SelectorElement>(mut a: E, mut b: E) -> bool {
    loop {
        let (mut p, mut q) = (a.prev_element_sibling(), b.prev_element_sibling());
        while let (Some(x), Some(y)) = (p, q) {
            (p, q) = (x.prev_element_sibling(), y.prev_element_sibling());
        }
        if p.is_some() || q.is_some() || a.local_name() != b.local_name() { return false; }
        match (a.parent_element(), b.parent_element()) {
            (Some(x), Some(y)) => (a, b) = (x, y),
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// HTML `:default`: a form's first submit button, or a control checked or selected by its markup.
fn is_default<E: SelectorElement>(el: E) -> bool {
    if el.local_name().eq_ignore_ascii_case("option") {
        return el.attr("selected").is_some();
    }
    let ty = input_type_of(el);
    if matches!(ty.as_deref(), Some("checkbox" | "radio")) {
        return el.attr("checked").is_some();
    }
    let submits = |e: E| match input_type_of(e) {
        Some(t) => t == "submit" || t == "image",
        None => e.local_name().eq_ignore_ascii_case("button")
            && e.attr("type").is_none_or(|t| !t.eq_ignore_ascii_case("button") && !t.eq_ignore_ascii_case("reset")),
    };
    if !submits(el) { return false; }
    let mut form = el;
    while !form.local_name().eq_ignore_ascii_case("form") {
        let Some(parent) = form.parent_element() else { return false };
        form = parent;
    }
    // The first submit button of the form in tree order.
    let mut stack = vec![form];
    while let Some(node) = stack.pop() {
        if submits(node) {
            return same_element(node, el);
        }
        let from = stack.len();
        let mut child = node.first_element_child();
        while let Some(c) = child {
            stack.push(c);
            child = c.next_element_sibling();
        }
        stack[from..].reverse();
    }
    false
}

/// Whether a ranged `<input>`'s value lies within its `min` and `max`; `None` without limits.
fn range_state<E: SelectorElement>(el: E) -> Option<bool> {
    let ty = input_type_of(el)?;
    let numeric = ty == "number" || ty == "range";
    if !numeric && !matches!(ty.as_str(), "date" | "month" | "week" | "time" | "datetime-local") { return None; }
    if el.pseudo_state().disabled || (ty != "range" && el.attr("readonly").is_some()) || has_datalist_ancestor(el) {
        return None;
    }
    // A slider's value is held within its limits.
    if ty == "range" { return Some(true); }
    let number = |s: &str| s.trim().parse::<f64>().ok().filter(|v| v.is_finite());
    let limit = |name: &str| el.attr(name).filter(|v| if numeric { number(v).is_some() } else { v.starts_with(|c: char| c.is_ascii_digit()) });
    let (min, max) = (limit("min"), limit("max"));
    if min.is_none() && max.is_none() { return None; }
    let value = value_of(el);
    if value.is_empty() { return Some(true); }
    if numeric {
        let Some(v) = number(&value) else { return Some(true) };
        return Some(min.and_then(number).is_none_or(|m| v >= m) && max.and_then(number).is_none_or(|m| v <= m));
    }
    // Date and time strings of one format order as text; a time range may wrap past midnight.
    let below = min.is_some_and(|m| value.as_str() < m);
    let above = max.is_some_and(|m| value.as_str() > m);
    let wraps = ty == "time" && min.zip(max).is_some_and(|(lo, hi)| lo > hi);
    Some(if wraps { !(below && above) } else { !below && !above })
}

fn has_datalist_ancestor<E: SelectorElement>(mut el: E) -> bool {
    while let Some(p) = el.parent_element() {
        if p.local_name().eq_ignore_ascii_case("datalist") {
            return true;
        }
        el = p;
    }
    false
}

/// HTML §4.16.3 constraint validity for `:valid` / `:invalid`.
/// Returns `Some(true)` for valid, `Some(false)` for invalid, `None` when not subject to validation.
fn constraint_validity<E: SelectorElement>(el: E) -> Option<bool> {
    let tag = el.local_name();
    if tag.eq_ignore_ascii_case("form") || tag.eq_ignore_ascii_case("fieldset") {
        return Some(!has_invalid_descendant(el));
    }
    if el.pseudo_state().disabled || has_datalist_ancestor(el) {
        return None;
    }
    if tag.eq_ignore_ascii_case("input") {
        if el.attr("readonly").is_some() {
            return None;
        }
        let ty = el.attr("type").unwrap_or("text");
        if ["hidden", "reset", "button"].iter().any(|t| ty.eq_ignore_ascii_case(t)) {
            return None;
        }
        if el.attr("required").is_some() {
            if ty.eq_ignore_ascii_case("checkbox") || ty.eq_ignore_ascii_case("radio") {
                return Some(el.pseudo_state().checked);
            }
            if value_of(el).is_empty() { return Some(false); }
        }
        return Some(range_state(el) != Some(false));
    }
    if tag.eq_ignore_ascii_case("textarea") {
        if el.attr("readonly").is_some() {
            return None;
        }
        let empty = el.control_value().map_or_else(|| el.is_empty(), |v| v.is_empty());
        return Some(el.attr("required").is_none() || !empty);
    }
    if tag.eq_ignore_ascii_case("select") {
        if el.attr("required").is_none() {
            return Some(true);
        }
        // Selected option (or first non-disabled option if single-select) must have non-empty value.
        let mut selected: Option<E> = None;
        let mut first_opt: Option<E> = None;
        let mut stack = Vec::new();
        if let Some(c) = el.first_element_child() {
            stack.push(c);
        }
        while let Some(node) = stack.pop() {
            if let Some(next) = node.next_element_sibling() {
                stack.push(next);
            }
            if node.local_name().eq_ignore_ascii_case("option") {
                if !node.pseudo_state().disabled && first_opt.is_none() {
                    first_opt = Some(node);
                }
                if node.attr("selected").is_some() {
                    selected = Some(node);
                }
            } else if node.local_name().eq_ignore_ascii_case("optgroup") {
                if let Some(c) = node.first_element_child() {
                    stack.push(c);
                }
            }
        }
        let chosen = selected.or_else(|| el.attr("multiple").is_none().then_some(first_opt).flatten());
        let ok = chosen.is_some_and(|opt| match opt.attr("value") {
            Some(v) => !v.is_empty(),
            None => !opt.is_empty(),
        });
        return Some(ok);
    }
    if tag.eq_ignore_ascii_case("button") {
        let ty = el.attr("type").unwrap_or("submit");
        if ty.eq_ignore_ascii_case("button") || ty.eq_ignore_ascii_case("reset") {
            return None;
        }
        return Some(true);
    }
    None
}

fn has_invalid_descendant<E: SelectorElement>(root: E) -> bool {
    let mut stack = Vec::new();
    if let Some(c) = root.first_element_child() {
        stack.push(c);
    }
    while let Some(node) = stack.pop() {
        if let Some(next) = node.next_element_sibling() {
            stack.push(next);
        }
        let tag = node.local_name();
        if !tag.eq_ignore_ascii_case("form") && !tag.eq_ignore_ascii_case("fieldset")
            && constraint_validity(node) == Some(false)
        {
            return true;
        }
        if let Some(c) = node.first_element_child() {
            stack.push(c);
        }
    }
    false
}

/// The directionality `:dir()` tests: the document's answer, else the
/// nearest `dir=ltr|rtl` on the element or an ancestor (`auto` and absent
/// resolve left to right).
fn directionality<E: SelectorElement>(el: E) -> crate::style::Direction {
    use crate::style::Direction;
    if let Some(d) = el.directionality() {
        return d;
    }
    let mut cur = Some(el);
    while let Some(e) = cur {
        match e.attr("dir") {
            Some(v) if v.eq_ignore_ascii_case("rtl") => return Direction::Rtl,
            Some(v) if v.eq_ignore_ascii_case("ltr") || v.eq_ignore_ascii_case("auto") => return Direction::Ltr,
            // A telephone field without `dir` is left to right (HTML §3.2.6.4).
            _ if e.local_name().eq_ignore_ascii_case("input")
                && e.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("tel")) => return Direction::Ltr,
            _ => {}
        }
        cur = e.parent_element();
    }
    Direction::Ltr
}

fn matches_lang<E: SelectorElement>(el: E, ranges: &[CompactStr]) -> bool {
    let mut cur = Some(el);
    let mut doc_lower: Option<String> = None;
    while let Some(e) = cur {
        if let Some(v) = e.lang() {
            doc_lower = Some(v.to_ascii_lowercase());
            break;
        }
        cur = e.parent_element().or_else(|| e.shadow_host_above());
    }
    if doc_lower.is_none() {
        doc_lower = el.document_language().map(str::to_ascii_lowercase);
    }
    let Some(doc_lower) = doc_lower.filter(|s| !s.is_empty()) else {
        return false;
    };
    ranges.iter().any(|range| lang_range_matches(range, &doc_lower))
}

impl RelativeSelector {
    /// Walk the relative selector forwards. Each active index is a compound
    /// reachable at this element from an already-matched prefix. Combining
    /// those prefixes visits each candidate once even for overlapping descendants.
    pub fn matches_with<E: SelectorElement>(&self, base: E, mut test: impl FnMut(&Compound, E) -> bool) -> bool {
        let (sel, leading) = (&self.selector, self.leading);
        use Combinator::*;
        let first = match leading {
            Child | Descendant => base.first_element_child(),
            NextSibling | SubsequentSibling => base.next_element_sibling(),
        };
        let Some(first) = first else { return false };
        let len = sel.compounds.len();
        let mut initial = vec![false; len];
        initial[len - 1] = true;
        let mut stack = vec![(first, initial)];
        let mut children = vec![false; len];
        while let Some((e, mut siblings)) = stack.pop() {
            let mut visit_children = false;
            // Indices decrease as a prefix advances. An index set on the next
            // sibling during this loop has already had its turn at this element.
            for idx in 0..len {
                if !siblings[idx] {
                    continue;
                }
                let compound = &sel.compounds[idx];
                let comb = if idx + 1 == len { leading } else { compound.combinator };
                siblings[idx] = comb != NextSibling;
                if comb == Descendant {
                    children[idx] = true;
                    visit_children = true;
                }
                if test(compound, e) {
                    if idx == 0 {
                        return true;
                    }
                    match sel.compounds[idx - 1].combinator {
                        NextSibling | SubsequentSibling => siblings[idx - 1] = true,
                        Child | Descendant => {
                            children[idx - 1] = true;
                            visit_children = true;
                        }
                    }
                }
            }
            if siblings.iter().any(|active| *active) {
                if let Some(next) = e.next_element_sibling() {
                    stack.push((next, siblings));
                }
            }
            if visit_children {
                if let Some(child) = e.first_element_child() {
                    stack.push((child, children.clone()));
                }
                children.fill(false);
            }
        }
        false
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct Host(bool);

#[cfg(test)]
impl SelectorElement for Host {
    fn local_name(&self) -> &str { "div" }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, class: &str) -> bool { class == "host" }
    fn attr(&self, name: &str) -> Option<&str> { (name == "class").then_some("host") }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { self.0.then_some(Host(false)) }
    fn shadow_host_above(self) -> Option<Self> { (!self.0).then_some(Host(true)) }
    fn is_empty(self) -> bool { !self.0 }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> crate::PseudoState { crate::PseudoState { visited: !self.0, ..Default::default() } }
    fn matches_shadow_host(&self) -> bool { self.0 }
    fn shadow_host_argument(self) -> Option<Self> { self.0.then_some(Host(false)) }
}

#[cfg(test)]
#[test]
fn featureless_shadow_host_logical_combinations() {
    for (selector, expected) in [(":host", true), (":not(:host)", false), (":not(:not(:host))", true), (":not(:not(:not(:host)))", false),
        (":is(:not(:not(:host)))", true), (":not(:is(:host, div))", false), (":not(div)", false), (":not(.other)", false),
        (":not(:host(.nope))", true), (":not(:host(.host))", false), (":not(:host.host)", false), (":not(:host > .a)", false),
        ("div", false), (".host", false)] {
        let list = crate::parse_selector_str(selector).unwrap();
        assert_eq!(list.matches(Host(true)), expected, "{selector}");
        assert_eq!(list.selectors[0].may_match_shadow_host(false) && list.matches(Host(true)), expected, "rules for {selector}");
    }
}

#[cfg(test)]
#[test]
fn host_arguments_use_the_default_namespace_on_the_ordinary_element() {
    let _scope = crate::selector::NamespaceScope::enter();
    assert!(crate::selector::declare_namespace(&crate::tokenize("'urn:foreign'")));
    for (selector, expected) in [(":host", true), (":host(.host)", false), (":host(*|*.host)", true)] {
        assert_eq!(crate::parse_selector_str(selector).unwrap().matches(Host(true)), expected, "{selector}");
    }
}

#[cfg(test)]
#[test]
fn relative_selectors_require_a_host_anchor_and_hide_link_history() {
    let matches = |s| crate::parse_selector_str(s).unwrap().matches(Host(false));
    assert!(matches(":visited"));
    assert!(!matches(":link"));
    assert!(matches(":host:has(:is(:link)) > div"));
    assert!(matches(":host:has(:nth-child(1 of :where(:link):not(:visited))) > div"));
    assert!(matches(":host:has(:any-link) div"));
    assert!(!matches(":host:has(:visited) div"));
    assert!(!matches(":host:has(:is(:visited)) div"));
    assert!(!matches(":has(div) > div"));
}

#[cfg(test)]
#[test]
fn target_pseudo_classes_follow_scroll_target_rel() {
    use crate::selector::tests::TestElement;
    use crate::TargetRel::{After, Before, Current};
    for rel in [None, Some(Before), Some(Current), Some(After)] {
        for (selector, expected) in [(":target-current", rel == Some(Current)), (":target-before", rel == Some(Before)),
            (":target-after", rel == Some(After)), (":not(:target-current)", rel != Some(Current))] {
            assert_eq!(crate::parse_selector_str(selector).unwrap().matches(TestElement(rel)), expected, "{selector} on {rel:?}");
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct Attributed(&'static str, &'static str);

#[cfg(test)]
impl SelectorElement for Attributed {
    fn local_name(&self) -> &str { "div" }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, name: &str) -> Option<&str> { (name == self.0).then_some("1") }
    fn each_attr_name(&self, mut f: impl FnMut(&str)) -> bool { f(self.0); true }
    fn matches_attr_ns(&self, uri: Option<&str>, name: &str, test: impl Fn(&str) -> bool) -> bool {
        uri.is_none_or(|ns| ns == self.1) && self.0.split_once(':').is_some_and(|(_, local)| local == name) && test("1")
    }
    fn namespace_uri(&self) -> Option<&str> { Some(self.1) }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { true }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> crate::PseudoState { Default::default() }
}

#[cfg(test)]
#[test]
fn legacy_case_insensitive_attribute_values_are_for_html_elements() {
    #[derive(Clone, Copy)]
    struct Typed(&'static str);
    impl SelectorElement for Typed {
        fn local_name(&self) -> &str { "a" }
        fn id(&self) -> Option<&str> { None }
        fn has_class(self, _: &str) -> bool { false }
        fn attr(&self, name: &str) -> Option<&str> { (name == "type").then_some("FOO") }
        fn namespace_uri(&self) -> Option<&str> { Some(self.0) }
        fn parent_element(self) -> Option<Self> { None }
        fn prev_element_sibling(self) -> Option<Self> { None }
        fn next_element_sibling(self) -> Option<Self> { None }
        fn first_element_child(self) -> Option<Self> { None }
        fn is_empty(self) -> bool { true }
        fn is_root(self) -> bool { false }
        fn pseudo_state(self) -> crate::PseudoState { Default::default() }
    }
    let list = crate::parse_selector_str("[type=foo]").unwrap();
    assert!(list.matches(Typed("http://www.w3.org/1999/xhtml")));
    assert!(!list.matches(Typed("http://www.w3.org/2000/svg")));
}

#[cfg(test)]
#[test]
fn substring_folds_ascii_only() {
    assert!(attr_matches("àBCdé", AttrOp::Substring, "bcDé", true));
    assert!(!attr_matches("àBCdé", AttrOp::Substring, "Àb", true));
    assert!(!attr_matches("abc", AttrOp::Substring, "", true));
    assert!(attr_matches("test-ABCDEFGHIJKLMNOPQRST", AttrOp::Substring, "abcdefghijklmnopqrst", true));
}

#[cfg(test)]
#[test]
fn attribute_names_keep_their_case_and_html_elements_also_match_lowercase() {
    let (html, svg) = ("http://www.w3.org/1999/xhtml", "http://www.w3.org/2000/svg");
    for (selector, element, expected) in [
        // As the HTML parser leaves it, and as an XML document keeps it.
        ("[fooBar]", Attributed("foobar", html), true), ("[fooBar]", Attributed("fooBar", html), true),
        ("[foobar]", Attributed("fooBar", html), false), ("[FOOBAR]", Attributed("fooBar", html), false),
        ("[viewBox]", Attributed("viewBox", svg), true), ("[viewBox]", Attributed("viewbox", svg), false),
    ] {
        let list = crate::parse_selector_str(selector).unwrap();
        assert_eq!(list.matches(element), expected, "{selector} on {}", element.0);
    }
}

#[cfg(test)]
#[test]
fn attribute_namespaces_match_uris_independently_of_prefix_spelling() {
    let mut engine = crate::StyleEngine::new();
    engine.add_author_stylesheet(crate::parse_stylesheet("@namespace a 'urn:a'; @namespace b 'urn:b';
        [a|data] { display: block } div[a|data] { position: relative }
        [b|data] { display: none } [data] { position: absolute }"));
    let style = engine.compute_style(Attributed("doc:data", "urn:a"), None, &[], Default::default());
    assert_eq!(crate::ua::tests::read(&style, "display"), "block");
    assert_eq!(crate::ua::tests::read(&style, "position"), "relative");
}

#[cfg(test)]
#[test]
fn qualified_xml_attributes_resolve_the_nearest_namespace_binding() {
    #[derive(Clone, Copy)]
    struct Xml(usize);
    impl Xml {
        fn attrs(self) -> &'static [(&'static str, &'static str)] {
            match self.0 {
                0 => &[("xmlns:x", "urn:outer"), ("xmlns:y", "urn:outer")],
                1 => &[("xmlns:x", "urn:inner"), ("xmlns", "urn:inner")],
                _ => &[("data", "plain"), ("x:data", "ab-c"), ("y:data", "other")],
            }
        }
    }
    impl SelectorElement for Xml {
        fn namespace_uri(&self) -> Option<&str> { Some("http://www.w3.org/2000/svg") }
        fn local_name(&self) -> &str { "item" }
        fn id(&self) -> Option<&str> { None }
        fn has_class(self, _: &str) -> bool { false }
        fn attr(&self, name: &str) -> Option<&str> { self.attrs().iter().find(|p| p.0 == name).map(|p| p.1) }
        fn each_attr_name(&self, mut f: impl FnMut(&str)) -> bool {
            for &(name, _) in self.attrs() { f(name); }
            true
        }
        fn parent_element(self) -> Option<Self> { self.0.checked_sub(1).map(Self) }
        fn prev_element_sibling(self) -> Option<Self> { None }
        fn next_element_sibling(self) -> Option<Self> { None }
        fn first_element_child(self) -> Option<Self> { None }
        fn is_empty(self) -> bool { true }
        fn is_root(self) -> bool { self.0 == 0 }
        fn pseudo_state(self) -> crate::PseudoState { Default::default() }
    }
    let _scope = crate::selector::NamespaceScope::enter();
    for declaration in ["a 'urn:inner'", "b 'urn:outer'"] {
        assert!(crate::selector::declare_namespace(&crate::tokenizer::tokenize(declaration)));
    }
    for (selector, expected) in [
        ("a|item", true), ("a|Item", false), ("b|*", false), ("*|item", true), ("|item", false),
        (":not([a|data])", false), (":not([a|data=ab-c])", false), (":not([a|data|=ab])", false),
        ("[b|data=ab-c]", false), ("[b|data=other]", true), ("[*|data=other]", true),
        ("[a|data=plain]", false), ("[data=plain]", true),
    ] {
        assert_eq!(crate::parse_selector_str(selector).unwrap().matches(Xml(2)), expected, "{selector}");
    }
    assert!(crate::parse_selector_str("|item").unwrap().matches(Xml(0)));
    assert!(crate::selector::declare_namespace(&crate::tokenize("'urn:inner'")));
    assert!(crate::parse_selector_str("[data]").unwrap().matches(Xml(2)));
    assert!(!crate::parse_selector_str("*").unwrap().matches(Xml(0)));
    assert!(crate::parse_selector_str("*|*").unwrap().matches(Xml(0)));
}

#[cfg(test)]
#[test]
fn folded_type_buckets_preserve_foreign_case_and_namespace() {
    let mut engine = crate::StyleEngine::new();
    engine.add_author_stylesheet(crate::parse_stylesheet("@namespace s 'http://www.w3.org/2000/svg';
        div { display: inline } DIV { display: block } s|div { position: relative }"));
    for (uri, display, position) in [
        ("http://www.w3.org/1999/xhtml", "block", "static"),
        ("http://www.w3.org/2000/svg", "inline", "relative"),
        ("http://www.w3.org/1998/Math/MathML", "inline", "static"),
    ] {
        let style = engine.compute_style(Attributed("x", uri), None, &[], Default::default());
        assert_eq!(crate::ua::tests::read(&style, "display"), display, "{uri}");
        assert_eq!(crate::ua::tests::read(&style, "position"), position, "{uri}");
    }
}
