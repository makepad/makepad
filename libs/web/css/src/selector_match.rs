#![forbid(unsafe_code)]
//! Element matching for CSS selectors and relative selectors.

use crate::nth_cache::{sibling_index, NthIndexCache, NthKind};
use crate::selector::{
    AttrCase, AttrOp, Combinator, ComplexSelector, NsPrefix, PseudoClass, SelectorElement, SelectorList, SimpleSelector,
};

/// What one match reads besides the element: the `:scope` root and the sibling-position cache.
/// The cache is borrowed mutably, so each nested match takes it through `re`.
#[derive(Default)]
pub(crate) struct Cx<'a> {
    pub(crate) scope: Option<&'a ElementPath>,
    pub(crate) nth: Option<&'a mut NthIndexCache>,
}

impl<'a> Cx<'a> {
    pub(crate) fn new(scope: Option<&'a ElementPath>, nth: Option<&'a mut NthIndexCache>) -> Self {
        Self { scope, nth }
    }

    /// The same context for one nested match.
    fn re(&mut self) -> Cx<'_> {
        Cx { scope: self.scope, nth: self.nth.as_deref_mut() }
    }

    /// The context without the cache, for matches inside a sibling count.
    fn uncached(&self) -> Cx<'a> {
        Cx { scope: self.scope, nth: None }
    }

    fn position<E: SelectorElement>(&mut self, el: E, kind: NthKind) -> i32 {
        NthIndexCache::position(self.nth.as_deref_mut(), el, kind)
    }
}

/// HTML attributes whose values select case-insensitively (HTML §4.16.2).
const HTML_CI_ATTRS: &[&str] = &[
    "accept", "accept-charset", "align", "alink", "axis", "bgcolor", "charset", "checked", "clear", "codetype",
    "color", "compact", "declare", "defer", "dir", "direction", "disabled", "enctype", "face", "frame", "hreflang",
    "http-equiv", "lang", "language", "link", "media", "method", "multiple", "nohref", "noresize", "noshade",
    "nowrap", "readonly", "rel", "rev", "rules", "scope", "scrolling", "selected", "shape", "target", "text",
    "type", "valign", "valuetype", "vlink",
];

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

fn host_simple(s: &SimpleSelector) -> bool {
    matches!(s, SimpleSelector::Pseudo(PseudoClass::Scope | PseudoClass::Host(_) | PseudoClass::Is(_) | PseudoClass::Where(_)))
}

impl ComplexSelector {
    pub(crate) fn may_match_shadow_host(&self, scoped: bool) -> bool {
        if self.compounds.len() != 1 { return false; }
        let simples = &self.compounds[0].simples;
        !simples.is_empty() && simples.iter().all(|s| match s {
            SimpleSelector::Pseudo(PseudoClass::Host(_)) => true,
            SimpleSelector::Pseudo(PseudoClass::Scope) => scoped,
            SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l)) =>
                l.selectors.iter().any(|arm| arm.may_match_shadow_host(scoped)),
            _ => false,
        })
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

    fn matches_cx<E: SelectorElement>(&self, el: E, cx: Cx<'_>) -> bool {
        self.part.is_none() && self.slotted.is_none() && self.match_from(0, el, cx)
    }

    /// Matches a `::part()` selector: `host` against the compounds, `part_el` against the
    /// part's state, with `scope` as `:scope` and sibling positions read through `nth`.
    pub(crate) fn matches_part_in_scope_cached<E: SelectorElement>(&self, host: E, names: &[String], part_el: E,
        scope: Option<&ElementPath>, mut nth: Option<&mut NthIndexCache>) -> bool {
        let Some(p) = self.part.as_ref() else { return false };
        p.names.iter().all(|n| names.contains(n))
            && p.state.iter().all(|s| matches_simple(s, part_el, Cx::new(None, nth.as_deref_mut())))
            && self.match_from(0, host, Cx::new(scope, nth))
    }

    /// Matches a `::slotted()` selector: `slotted_el` against its argument
    /// and the slot it is assigned to against the rest.
    pub fn matches_slotted<E: SelectorElement>(&self, slotted_el: E, slot_el: E) -> bool {
        self.matches_slotted_cached(slotted_el, slot_el, None)
    }

    /// `matches_slotted`, reading sibling positions through `nth`.
    pub(crate) fn matches_slotted_cached<E: SelectorElement>(&self, slotted_el: E, slot_el: E,
        nth: Option<&mut NthIndexCache>) -> bool {
        let mut cx = Cx::new(None, nth);
        self.slotted.as_ref().is_some_and(|c| c.simples.iter().all(|s| matches_simple(s, slotted_el, cx.re())))
            && self.match_from(0, slot_el, cx)
    }

    fn match_from<E: SelectorElement>(&self, i: usize, el: E, mut cx: Cx<'_>) -> bool {
        let compound = &self.compounds[i];
        if !compound.simples.iter().all(|s| matches_simple(s, el, cx.re())) {
            return false;
        }
        if i + 1 == self.compounds.len() {
            return true;
        }
        if el.shadow_host_argument().is_some() { return false; }
        let parent = |e: E| e.parent_element().or_else(|| {
            self.compounds[i + 1].simples.iter().all(host_simple).then(|| e.shadow_host_above()).flatten()
        });
        let scope = cx.scope;
        let virtual_parent = || scope.is_some_and(ElementPath::is_virtual) && i + 2 == self.compounds.len()
            && matches_virtual_root(&self.compounds[i + 1]);
        match compound.combinator {
            Combinator::Child => parent(el).map_or_else(virtual_parent, |p| self.match_from(i + 1, p, cx)),
            Combinator::Descendant => {
                let mut cur = parent(el);
                while let Some(p) = cur {
                    if self.match_from(i + 1, p, cx.re()) {
                        return true;
                    }
                    if p.shadow_host_argument().is_some() { break; }
                    cur = parent(p);
                }
                virtual_parent()
            }
            Combinator::NextSibling => {
                el.prev_element_sibling().is_some_and(|s| self.match_from(i + 1, s, cx))
            }
            Combinator::SubsequentSibling => {
                let mut cur = el.prev_element_sibling();
                while let Some(s) = cur {
                    if self.match_from(i + 1, s, cx.re()) {
                        return true;
                    }
                    cur = s.prev_element_sibling();
                }
                false
            }
        }
    }
}

fn nth_matches(a: i32, b: i32, index: i32) -> bool {
    if a == 0 {
        return index == b;
    }
    let d = index - b;
    d % a == 0 && d / a >= 0
}

fn has_focus_within<E: SelectorElement>(el: E) -> bool {
    if el.pseudo_state().focus {
        return true;
    }
    let mut child = el.first_element_child();
    while let Some(c) = child {
        if has_focus_within(c) {
            return true;
        }
        child = c.next_element_sibling();
    }
    false
}

fn attr_matches(actual: &str, op: AttrOp, wanted: &str, ignore_case: bool) -> bool {
    let eq = |a: &str, b: &str| if ignore_case { a.eq_ignore_ascii_case(b) } else { a == b };
    match op {
        AttrOp::Exists => true,
        AttrOp::Equals => eq(actual, wanted),
        AttrOp::Includes => !wanted.is_empty() && actual.split_ascii_whitespace().any(|p| eq(p, wanted)),
        AttrOp::DashMatch => eq(actual, wanted) || (actual.as_bytes().get(wanted.len()) == Some(&b'-')
            && actual.get(..wanted.len()).is_some_and(|prefix| eq(prefix, wanted))),
        AttrOp::Prefix => !wanted.is_empty() && actual.get(..wanted.len()).is_some_and(|prefix| eq(prefix, wanted)),
        AttrOp::Suffix => !wanted.is_empty() && actual.len().checked_sub(wanted.len())
            .and_then(|start| actual.get(start..)).is_some_and(|suffix| eq(suffix, wanted)),
        AttrOp::Substring if ignore_case => !wanted.is_empty() && actual.to_ascii_lowercase().contains(&wanted.to_ascii_lowercase()),
        AttrOp::Substring => !wanted.is_empty() && actual.contains(wanted),
    }
}

fn matches_ns<E: SelectorElement>(ns: NsPrefix, el: E) -> bool {
    match ns {
        NsPrefix::Any => true,
        NsPrefix::None => el.namespace_uri().is_none(),
    }
}

fn matches_simple<E: SelectorElement>(s: &SimpleSelector, el: E, cx: Cx<'_>) -> bool {
    if el.shadow_host_argument().is_some() && !host_simple(s) { return false; }
    match s {
        SimpleSelector::Universal(ns) => matches_ns(*ns, el),
        SimpleSelector::Type(ns, name) => matches_ns(*ns, el) && el.local_name().eq_ignore_ascii_case(name),
        SimpleSelector::Id(id) => el.id() == Some(id.as_str()),
        SimpleSelector::Class(class) => el.has_class(class),
        SimpleSelector::Attr { ns, name, op, value, case } => {
            let ci = match case {
                AttrCase::Default => HTML_CI_ATTRS.contains(&name.as_str()),
                c => *c == AttrCase::Insensitive,
            };
            let actual = match ns {
                NsPrefix::Any => el.attr_any_ns(name),
                NsPrefix::None => el.attr(name),
            };
            actual.is_some_and(|v| attr_matches(v, *op, value, ci))
        }
        SimpleSelector::Pseudo(p) => matches_pseudo(p, el, cx),
        // Tests the pseudo-element's state: `ComplexSelector::matches_post_pseudo_state`.
        SimpleSelector::PostPseudo(_) => true,
    }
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
                        && nth_matches(*a, *b, sibling_index(el, forward, &|s| list.matches_cx(s, cx.uncached())))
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
            ["input", "select", "textarea"].iter().any(|tag| el.local_name().eq_ignore_ascii_case(tag))
                && (el.attr("required").is_some() == matches!(p, P::Required))
        }
        P::Valid => constraint_validity(el) == Some(true),
        P::Invalid => constraint_validity(el) == Some(false),
        P::ReadOnly | P::ReadWrite => {
            let editable = el.attr("contenteditable").is_some()
                || ((el.local_name().eq_ignore_ascii_case("input") || el.local_name().eq_ignore_ascii_case("textarea"))
                    && el.attr("readonly").is_none() && el.attr("disabled").is_none());
            editable == matches!(p, P::ReadWrite)
        }
        P::Link => el.pseudo_state().link,
        P::Visited => el.pseudo_state().visited,
        P::AnyLink => el.pseudo_state().link || el.pseudo_state().visited,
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
        P::Has(rel) => rel.iter().any(|r| match_forward(&r.selector, r.leading, el, cx.re())),
        P::Lang(ranges) => matches_lang(el, ranges),
        P::Dir(d) => directionality(el) == *d,
        P::Fullscreen => el.is_fullscreen(),
        P::TargetCurrent => el.scroll_target_rel() == Some(TargetRel::Current),
        P::TargetBefore => el.scroll_target_rel() == Some(TargetRel::Before),
        P::TargetAfter => el.scroll_target_rel() == Some(TargetRel::After),
        P::Never => false,
    }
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
            return Some(!el.attr("value").unwrap_or("").is_empty());
        }
        return Some(true);
    }
    if tag.eq_ignore_ascii_case("textarea") {
        if el.attr("readonly").is_some() {
            return None;
        }
        return Some(el.attr("required").is_none() || !el.is_empty());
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
            _ => {}
        }
        cur = e.parent_element();
    }
    Direction::Ltr
}

fn matches_lang<E: SelectorElement>(el: E, ranges: &[String]) -> bool {
    let mut cur = Some(el);
    let mut doc_lower: Option<String> = None;
    while let Some(e) = cur {
        if let Some(v) = e.lang().or_else(|| e.attr("xml:lang")).or_else(|| e.attr("lang")) {
            doc_lower = Some(v.to_ascii_lowercase());
            break;
        }
        cur = e.parent_element();
    }
    if doc_lower.is_none() {
        doc_lower = el.document_language().map(str::to_ascii_lowercase);
    }
    let Some(doc_lower) = doc_lower.filter(|s| !s.is_empty()) else {
        return false;
    };
    let doc_tags: Vec<&str> = doc_lower.split('-').collect();
    ranges.iter().any(|range| {
        if range == "*" {
            return true;
        }
        if let Some(sub) = range.strip_prefix("*-") {
            return doc_tags.iter().any(|t| *t == sub);
        }
        doc_lower == *range
            || (doc_lower.starts_with(range.as_str())
                && doc_lower.as_bytes().get(range.len()) == Some(&b'-'))
    })
}

/// Walk the relative selector forwards. Each active index is a compound
/// reachable at this element from an already-matched prefix. Combining
/// those prefixes visits each candidate once even for overlapping descendants.
fn match_forward<E: SelectorElement>(sel: &ComplexSelector, leading: Combinator, base: E, mut cx: Cx<'_>) -> bool {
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
            if compound.simples.iter().all(|s| matches_simple(s, e, cx.re())) {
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
