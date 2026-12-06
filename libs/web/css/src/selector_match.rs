//! Element matching for CSS selectors and relative selectors.

use crate::selector::{
    AttrCase, AttrOp, Combinator, ComplexSelector, PseudoClass, SelectorElement, SelectorList, SimpleSelector,
};

/// HTML attributes whose values select case-insensitively (HTML §4.16.2).
const HTML_CI_ATTRS: &[&str] = &[
    "type", "dir", "rel", "method", "target", "align", "shape", "scope", "valign", "clear", "charset",
    "hreflang", "http-equiv", "media", "defer", "disabled", "multiple", "readonly", "selected", "checked",
];

impl SelectorList {
    /// True when any selector of the list (without a pseudo-element) matches.
    pub fn matches<E: SelectorElement>(&self, el: E) -> bool {
        self.selectors.iter().any(|s| s.pseudo_element.is_none() && s.matches(el))
    }
}

impl ComplexSelector {
    /// Matches the element against this selector, ignoring its pseudo-element.
    /// A `::slotted()` selector matches no element by itself.
    pub fn matches<E: SelectorElement>(&self, el: E) -> bool {
        self.slotted.is_none() && self.match_from(0, el)
    }

    /// Matches a `::slotted()` selector: `slotted_el` against its argument
    /// and the slot it is assigned to against the rest.
    pub fn matches_slotted<E: SelectorElement>(&self, slotted_el: E, slot_el: E) -> bool {
        self.slotted.as_ref().is_some_and(|c| c.simples.iter().all(|s| matches_simple(s, slotted_el)))
            && self.match_from(0, slot_el)
    }

    fn match_from<E: SelectorElement>(&self, i: usize, el: E) -> bool {
        let compound = &self.compounds[i];
        if !compound.simples.iter().all(|s| matches_simple(s, el)) {
            return false;
        }
        if i + 1 == self.compounds.len() {
            return true;
        }
        match compound.combinator {
            Combinator::Child => el.parent_element().is_some_and(|p| self.match_from(i + 1, p)),
            Combinator::Descendant => {
                let mut cur = el.parent_element();
                while let Some(p) = cur {
                    if self.match_from(i + 1, p) {
                        return true;
                    }
                    cur = p.parent_element();
                }
                false
            }
            Combinator::NextSibling => {
                el.prev_element_sibling().is_some_and(|s| self.match_from(i + 1, s))
            }
            Combinator::SubsequentSibling => {
                let mut cur = el.prev_element_sibling();
                while let Some(s) = cur {
                    if self.match_from(i + 1, s) {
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

fn same_type<E: SelectorElement>(x: E, y: E) -> bool {
    x.local_name().eq_ignore_ascii_case(y.local_name())
}

/// 1-based position among the siblings `keep` accepts, counted from the
/// start (`forward`) or the end.
fn sibling_index<E: SelectorElement>(el: E, forward: bool, keep: &dyn Fn(E) -> bool) -> i32 {
    let step = |e: E| if forward { e.prev_element_sibling() } else { e.next_element_sibling() };
    let mut index = 1;
    let mut cur = step(el);
    while let Some(s) = cur {
        if keep(s) {
            index += 1;
        }
        cur = step(s);
    }
    index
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
    let (lower_actual, lower_wanted);
    let (a, w) = if ignore_case {
        lower_actual = actual.to_ascii_lowercase();
        lower_wanted = wanted.to_ascii_lowercase();
        (lower_actual.as_str(), lower_wanted.as_str())
    } else {
        (actual, wanted)
    };
    match op {
        AttrOp::Exists => true,
        AttrOp::Equals => eq(actual, wanted),
        AttrOp::Includes => !wanted.is_empty() && actual.split_ascii_whitespace().any(|p| eq(p, wanted)),
        AttrOp::DashMatch => a == w || (a.starts_with(w) && a[w.len()..].starts_with('-')),
        AttrOp::Prefix => !w.is_empty() && a.starts_with(w),
        AttrOp::Suffix => !w.is_empty() && a.ends_with(w),
        AttrOp::Substring => !w.is_empty() && a.contains(w),
    }
}

fn matches_simple<E: SelectorElement>(s: &SimpleSelector, el: E) -> bool {
    match s {
        SimpleSelector::Universal => true,
        SimpleSelector::Type(name) => el.local_name().eq_ignore_ascii_case(name),
        SimpleSelector::Id(id) => el.id() == Some(id.as_str()),
        SimpleSelector::Class(class) => el.has_class(class),
        SimpleSelector::Attr { name, op, value, case } => {
            let ci = match case {
                AttrCase::Default => HTML_CI_ATTRS.contains(&name.as_str()),
                c => *c == AttrCase::Insensitive,
            };
            el.attr(name).is_some_and(|actual| attr_matches(actual, *op, value, ci))
        }
        SimpleSelector::Pseudo(p) => matches_pseudo(p, el),
    }
}

fn matches_pseudo<E: SelectorElement>(p: &PseudoClass, el: E) -> bool {
    use PseudoClass as P;
    match p {
        P::FirstChild => el.prev_element_sibling().is_none(),
        P::LastChild => el.next_element_sibling().is_none(),
        P::OnlyChild => el.prev_element_sibling().is_none() && el.next_element_sibling().is_none(),
        P::FirstOfType => sibling_index(el, true, &|s| same_type(s, el)) == 1,
        P::LastOfType => sibling_index(el, false, &|s| same_type(s, el)) == 1,
        P::OnlyOfType => {
            sibling_index(el, true, &|s| same_type(s, el)) == 1
                && sibling_index(el, false, &|s| same_type(s, el)) == 1
        }
        P::NthChild { a, b, of } | P::NthLastChild { a, b, of } => {
            let forward = matches!(p, P::NthChild { .. });
            match of {
                None => nth_matches(*a, *b, sibling_index(el, forward, &|_| true)),
                Some(list) => {
                    list.matches(el)
                        && nth_matches(*a, *b, sibling_index(el, forward, &|s| list.matches(s)))
                }
            }
        }
        P::NthOfType { a, b } => nth_matches(*a, *b, sibling_index(el, true, &|s| same_type(s, el))),
        P::NthLastOfType { a, b } => {
            nth_matches(*a, *b, sibling_index(el, false, &|s| same_type(s, el)))
        }
        P::Not(list) => !list.matches(el),
        P::Is(list) | P::Where(list) => list.matches(el),
        P::Hover => el.pseudo_state().hover,
        P::Active => el.pseudo_state().active,
        P::Focus => el.pseudo_state().focus,
        P::FocusWithin => has_focus_within(el),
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
        P::Empty => el.is_empty(),
        P::Host(c) => {
            el.matches_shadow_host() && c.as_ref().is_none_or(|c| c.simples.iter().all(|s| matches_simple(s, el)))
        }
        P::Defined => !el.pseudo_state().undefined,
        P::Has(rel) => rel.iter().any(|r| match_forward(&r.selector, r.leading, el)),
        P::Never => false,
    }
}

/// Walk the relative selector forwards. Each active index is a compound
/// reachable at this element from an already-matched prefix. Combining
/// those prefixes visits each candidate once even for overlapping descendants.
fn match_forward<E: SelectorElement>(sel: &ComplexSelector, leading: Combinator, base: E) -> bool {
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
            if compound.simples.iter().all(|s| matches_simple(s, e)) {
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
