//! Which elements a change can restyle, read off the document's selectors.
//!
//! [`HoverFilter`] keys the compounds that carry `:hover` (also inside `:is()`,
//! `:where()` and `:not()`), split by how far a sibling combinator to their right
//! carries the effect. [`AttrInvalidator`] keys the right-hand compound of every
//! sibling combinator, so an attribute or class change (an addition or a removal)
//! restyles the changed element's subtree plus only the siblings that can match.
//! Both are strictly over-approximate: a selector they cannot classify widens the
//! set (`match_all`) or turns the fast path off (`has_nonlocal_*`), never narrows it.
//!
//! Cost: building scans every selector once per style engine; a query is O(keys
//! of one element) per element, O(siblings) for a `~` target.
#![forbid(unsafe_code)]

use crate::shadow_js::DocumentShadow;
use crate::style_patch::MAX_PATCH_SUBTREE_NODES;
use crate::tree_build::Sheets;
use makepad_web_css::selector::{AttrCase, AttrOp, Combinator, Compound, PseudoClass, SimpleSelector};
use makepad_web_css::{ComplexSelector, CssRule, SelectorList, Stylesheet};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeData, NodeId};
use std::collections::HashSet;

/// An attribute a selector tests: its lowercased name and, for `[name=value]`,
/// the value and whether it compares case-sensitively.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AttrKey {
    pub name: String,
    pub eq: Option<(String, bool)>,
}

/// The static keys of a set of compounds; an element matching none of them
/// cannot match any of the compounds.
#[derive(Default, Debug)]
pub(crate) struct KeySet {
    pub match_all: bool,
    pub tags: HashSet<String>,
    pub classes: HashSet<String>,
    pub ids: HashSet<String>,
    pub attrs: Vec<AttrKey>,
    attr_dedup: HashSet<AttrKey>,
}

/// The most specific key of one compound.
enum Key {
    Id(String),
    Class(String),
    Attr(AttrKey),
    Tag(String),
}

fn plain_key(simples: &[SimpleSelector]) -> Option<Key> {
    let find = |f: fn(&SimpleSelector) -> Option<Key>| simples.iter().find_map(f);
    find(|s| if let SimpleSelector::Id(id) = s { Some(Key::Id(id.clone())) } else { None })
        .or_else(|| find(|s| if let SimpleSelector::Class(c) = s { Some(Key::Class(c.clone())) } else { None }))
        .or_else(|| find(|s| match s {
            SimpleSelector::Attr { name, op, value, case, .. } => {
                let sensitive = matches!(case, AttrCase::Sensitive);
                let value = if sensitive { value.clone() } else { value.to_ascii_lowercase() };
                let eq = matches!(op, AttrOp::Equals).then_some((value, sensitive));
                Some(Key::Attr(AttrKey { name: name.to_ascii_lowercase(), eq }))
            }
            _ => None,
        }))
        .or_else(|| find(|s| if let SimpleSelector::Type(_, t) = s { Some(Key::Tag(t.to_ascii_lowercase())) } else { None }))
}

/// The keys of a compound: its own most specific one, else the union over the
/// subjects of a non-negated `:is()`/`:where()` whose every branch has a key.
fn compound_keys(simples: &[SimpleSelector], out: &mut Vec<Key>) -> bool {
    if let Some(k) = plain_key(simples) {
        out.push(k);
        return true;
    }
    for s in simples {
        let SimpleSelector::Pseudo(PseudoClass::Is(list) | PseudoClass::Where(list)) = s else { continue };
        let mut keys = Vec::new();
        if list.selectors.iter().all(|b| b.compounds.first().is_some_and(|c| compound_keys(&c.simples, &mut keys))) {
            out.extend(keys);
            return true;
        }
    }
    false
}

impl KeySet {
    pub(crate) fn is_empty(&self) -> bool {
        !self.match_all && self.tags.is_empty() && self.classes.is_empty() && self.ids.is_empty() && self.attrs.is_empty()
    }

    /// Adds the key of `comp`: Id > Class > Attr > Type > `:is`/`:where` branch union > all.
    pub(crate) fn insert_compound(&mut self, comp: &Compound) {
        self.insert_simples(&comp.simples);
    }

    fn insert_simples(&mut self, simples: &[SimpleSelector]) {
        let mut keys = Vec::new();
        if !compound_keys(simples, &mut keys) {
            self.match_all = true;
            return;
        }
        for key in keys {
            match key {
                Key::Id(id) => { self.ids.insert(id); }
                Key::Class(c) => { self.classes.insert(c); }
                Key::Tag(t) => { self.tags.insert(t); }
                Key::Attr(a) => {
                    if self.attr_dedup.insert(a.clone()) { self.attrs.push(a); }
                }
            }
        }
    }

    /// Whether `e` can match one of the compounds: O(1) per key kind.
    pub(crate) fn matches(&self, e: &ElementData) -> bool {
        if self.match_all {
            return true;
        }
        let html = e.ns == Namespace::Html;
        let tag_hit = if html { self.tags.contains(e.tag.as_str()) } else { self.tags.contains(&e.tag.to_ascii_lowercase()) };
        if !self.tags.is_empty() && tag_hit {
            return true;
        }
        if !self.ids.is_empty() && e.id().is_some_and(|id| self.ids.contains(id)) {
            return true;
        }
        if !self.classes.is_empty() && e.classes.iter().any(|c| self.classes.contains(c)) {
            return true;
        }
        self.attrs.iter().any(|k| {
            let value = e.attrs.iter().find(|a| if html { a.name == k.name } else { a.name.eq_ignore_ascii_case(&k.name) });
            match (value, &k.eq) {
                (None, _) => false,
                (Some(_), None) => true,
                (Some(a), Some((v, true))) => a.value == *v,
                (Some(a), Some((v, false))) => a.value.eq_ignore_ascii_case(v),
            }
        })
    }
}

fn pseudo_has_hover(p: &PseudoClass) -> bool {
    match p {
        PseudoClass::Hover => true,
        PseudoClass::Not(list) | PseudoClass::Is(list) | PseudoClass::Where(list) => list_has_hover(list),
        PseudoClass::NthChild { of: Some(list), .. } | PseudoClass::NthLastChild { of: Some(list), .. } => list_has_hover(list),
        PseudoClass::Has(rels) => rels.iter().any(|r| complex_has_hover(&r.selector)),
        PseudoClass::Host(Some(comp)) => compound_has_hover(comp),
        _ => false,
    }
}

fn compound_has_hover(comp: &Compound) -> bool {
    comp.simples.iter().any(|s| matches!(s, SimpleSelector::Pseudo(p) if pseudo_has_hover(p)))
}

fn complex_has_hover(sel: &ComplexSelector) -> bool {
    sel.compounds.iter().any(compound_has_hover) || sel.slotted.as_ref().is_some_and(compound_has_hover)
}

fn list_has_hover(list: &SelectorList) -> bool {
    list.selectors.iter().any(complex_has_hover)
}

/// How far a change of one element's `:hover` reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoverImpact {
    None,
    Subtree,
    NextSibling,
    SubsequentSiblings,
    FullDocument,
}

/// Calls `f` on every selector of the document's sheets and adopted sheets,
/// and `scope` on every `@scope` prelude. Shadow-tree sheets are not scanned:
/// the patch paths reject elements inside shadow trees.
fn each_selector(sheets: &Sheets, shadow: &DocumentShadow, f: &mut dyn FnMut(&ComplexSelector), scope: &mut dyn FnMut(&CssRule)) {
    fn rules(list: &[CssRule], f: &mut dyn FnMut(&ComplexSelector), scope: &mut dyn FnMut(&CssRule)) {
        for rule in list {
            match rule {
                CssRule::Style(r) => r.selectors.selectors.iter().for_each(&mut *f),
                CssRule::Media(m) => rules(&m.rules, f, scope),
                CssRule::Supports(s) => rules(&s.rules, f, scope),
                CssRule::Container(c) => rules(&c.rules, f, scope),
                CssRule::LayerBlock(l) => rules(&l.rules, f, scope),
                CssRule::Scope(sc) => {
                    scope(rule);
                    rules(&sc.rules, f, scope);
                }
                _ => {}
            }
        }
    }
    fn slot(sheets: &Sheets, idx: usize, f: &mut dyn FnMut(&ComplexSelector), scope: &mut dyn FnMut(&CssRule)) {
        let s = &sheets.slots[idx];
        for &imp in &s.imports {
            slot(sheets, imp, f, scope);
        }
        if let Some(sheet) = &s.sheet {
            rules(&sheet.rules, f, scope);
        }
    }
    for &root in &sheets.roots {
        slot(sheets, root, f, scope);
    }
    for &(_, id) in &shadow.document_adopted {
        if let Some(sheet) = shadow.sheets.get(&id) {
            let sheet: &Stylesheet = &sheet.parsed;
            rules(&sheet.rules, f, scope);
        }
    }
}

/// The elements whose `:hover` can matter, by how far their change reaches.
#[derive(Default)]
pub(crate) struct HoverFilter {
    pub(crate) self_keys: KeySet,
    pub(crate) next_sibling_keys: KeySet,
    pub(crate) subseq_sibling_keys: KeySet,
    pub(crate) has_nonlocal_hover: bool,
}

impl HoverFilter {
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let mut filter = Self::default();
        let mut nonlocal = false;
        let mut scope = |rule: &CssRule| {
            if let CssRule::Scope(sc) = rule {
                nonlocal |= sc.start.as_ref().is_some_and(list_has_hover) || sc.end.as_ref().is_some_and(list_has_hover);
            }
        };
        each_selector(sheets, shadow, &mut |sel| {
            if complex_has_hover(sel) { filter.scan_complex(sel, &[], None); }
        }, &mut scope);
        filter.has_nonlocal_hover |= nonlocal;
        filter
    }

    /// Scans `sel` whose subject is the element `outer` (the compound holding
    /// the `:is()`/`:where()`/`:not()` it sits in) describes, with `outer_right`
    /// the combinators from that element toward the outer subject.
    fn scan_complex(&mut self, sel: &ComplexSelector, outer_right: &[Combinator], outer: Option<(&[SimpleSelector], bool)>) {
        if self.has_nonlocal_hover {
            return;
        }
        if sel.slotted.as_ref().is_some_and(compound_has_hover) {
            self.has_nonlocal_hover = true;
            return;
        }
        for (idx, comp) in sel.compounds.iter().enumerate() {
            if !compound_has_hover(comp) {
                continue;
            }
            // Combinators from `comp` toward the subject, then the outer ones.
            let mut right: Vec<Combinator> = (0..idx).rev().map(|j| sel.compounds[j].combinator).collect();
            right.extend_from_slice(outer_right);
            // The simples whose keys `comp`'s element must carry.
            let mut keyed: Vec<SimpleSelector> = Vec::new();
            match outer.filter(|_| idx == 0) {
                Some((outer_simples, true)) => keyed.extend(outer_simples.iter().cloned()),
                Some((outer_simples, false)) => {
                    keyed.extend(outer_simples.iter().cloned());
                    keyed.extend(comp.simples.iter().cloned());
                }
                None => keyed.extend(comp.simples.iter().cloned()),
            }
            let mut direct = false;
            for s in &comp.simples {
                let SimpleSelector::Pseudo(p) = s else { continue };
                match p {
                    PseudoClass::Hover => direct = true,
                    PseudoClass::Is(list) | PseudoClass::Where(list) | PseudoClass::Not(list) => {
                        let negated = matches!(p, PseudoClass::Not(_));
                        let own: Vec<SimpleSelector> = keyed.iter()
                            .filter(|k| !matches!(k, SimpleSelector::Pseudo(PseudoClass::Not(_))))
                            .cloned().collect();
                        for inner in list.selectors.iter().filter(|i| complex_has_hover(i)) {
                            self.scan_complex(inner, &right, Some((&own, negated)));
                        }
                    }
                    p if pseudo_has_hover(p) => {
                        self.has_nonlocal_hover = true;
                        return;
                    }
                    _ => {}
                }
            }
            if direct {
                self.self_keys.insert_simples(&keyed);
                let siblings: Vec<Combinator> = right.iter().copied()
                    .take_while(|c| matches!(c, Combinator::NextSibling | Combinator::SubsequentSibling)).collect();
                if siblings.len() >= 2 || siblings.contains(&Combinator::SubsequentSibling) {
                    self.subseq_sibling_keys.insert_simples(&keyed);
                } else if !siblings.is_empty() {
                    self.next_sibling_keys.insert_simples(&keyed);
                }
            }
        }
    }

    /// How far a change of `node`'s `:hover` reaches.
    pub(crate) fn impact_of(&self, dom: &Dom, node: NodeId) -> HoverImpact {
        if self.has_nonlocal_hover {
            return HoverImpact::FullDocument;
        }
        let Some(e) = dom.element_data(node) else { return HoverImpact::None };
        if self.subseq_sibling_keys.matches(e) {
            HoverImpact::SubsequentSiblings
        } else if self.next_sibling_keys.matches(e) {
            HoverImpact::NextSibling
        } else if self.self_keys.matches(e) {
            HoverImpact::Subtree
        } else {
            HoverImpact::None
        }
    }

    pub(crate) fn may_affect_any(&self, dom: &Dom, changed: &[NodeId]) -> bool {
        if self.has_nonlocal_hover {
            return !changed.is_empty();
        }
        changed.iter().any(|&n| self.impact_of(dom, n) != HoverImpact::None)
    }
}

pub(crate) fn next_element_sibling(dom: &Dom, node: NodeId) -> Option<NodeId> {
    std::iter::successors(dom.next_sibling(node), |&n| dom.next_sibling(n)).find(|&n| dom.element_data(n).is_some())
}

/// Which elements an attribute or class change restyles: the changed element's
/// subtree and the siblings the right-hand compound of a sibling combinator keys.
#[derive(Default)]
pub(crate) struct AttrInvalidator {
    /// True if any rule uses `:has(...)`, `@scope`, or `:nth-child(... of ...)`.
    pub(crate) has_nonlocal_selectors: bool,
    /// RHS (affected sibling) keys of `Combinator::NextSibling` (`+`).
    pub(crate) next_sibling_target_keys: KeySet,
    /// RHS (affected sibling) keys of `Combinator::SubsequentSibling` (`~`), and of
    /// `+` chains that reach two or more siblings on.
    pub(crate) subseq_sibling_target_keys: KeySet,
}

fn is_nonlocal(p: &PseudoClass) -> bool {
    matches!(p, PseudoClass::Has(_) | PseudoClass::NthChild { of: Some(_), .. } | PseudoClass::NthLastChild { of: Some(_), .. })
}

impl AttrInvalidator {
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let mut inv = Self::default();
        let mut has_scope = false;
        each_selector(sheets, shadow, &mut |sel| inv.scan_complex(sel), &mut |_| has_scope = true);
        inv.has_nonlocal_selectors |= has_scope;
        inv
    }

    fn scan_complex(&mut self, sel: &ComplexSelector) {
        let n = sel.compounds.len();
        for (j, comp) in sel.compounds.iter().enumerate() {
            for s in &comp.simples {
                let SimpleSelector::Pseudo(p) = s else { continue };
                if is_nonlocal(p) {
                    self.has_nonlocal_selectors = true;
                }
                if let PseudoClass::Is(list) | PseudoClass::Where(list) | PseudoClass::Not(list) = p {
                    // A sibling combinator inside reaches from a sibling of the outer element too.
                    for inner in &list.selectors {
                        self.scan_complex(inner);
                    }
                }
            }
            // `compounds[j].combinator` joins it to its left neighbour; the last one's is unused.
            if j + 1 >= n || !matches!(comp.combinator, Combinator::NextSibling | Combinator::SubsequentSibling) {
                continue;
            }
            let chain: Vec<Combinator> = sel.compounds[j..n - 1].iter().map(|c| c.combinator)
                .take_while(|c| matches!(c, Combinator::NextSibling | Combinator::SubsequentSibling)).collect();
            if chain.len() >= 2 || chain.contains(&Combinator::SubsequentSibling) {
                self.subseq_sibling_target_keys.insert_compound(comp);
            } else {
                self.next_sibling_target_keys.insert_compound(comp);
            }
        }
        if let Some(slotted) = &sel.slotted {
            if slotted.simples.iter().any(|s| matches!(s, SimpleSelector::Pseudo(p) if is_nonlocal(p))) {
                self.has_nonlocal_selectors = true;
            }
        }
    }

    /// The restyle roots for the elements in `mutated`: each one, plus the
    /// siblings a sibling rule can reach, deduplicated and without roots inside
    /// another root. Detached elements are dropped. `None` when only a full
    /// restyle is sound: a nonlocal selector, an element of another document
    /// (a frame's) or of a shadow tree, or more roots than a patch takes.
    pub(crate) fn expand_roots(&self, dom: &Dom, doc: NodeId, mutated: &[NodeId]) -> Option<Vec<NodeId>> {
        if self.has_nonlocal_selectors {
            return None;
        }
        let mut roots: Vec<NodeId> = Vec::new();
        let mut scanned_subseq: HashSet<NodeId> = HashSet::new();
        for &n in mutated {
            if dom.element_data(n).is_none() {
                continue;
            }
            let root = dom.subtree_root(n);
            if root != doc {
                let other_document = matches!(dom.node(root).map(|r| &r.data), Some(NodeData::Document { .. }));
                if dom.shadow_host(root).is_some() || other_document {
                    return None;
                }
                continue;
            }
            if !roots.contains(&n) {
                roots.push(n);
            }
            if !self.next_sibling_target_keys.is_empty() {
                if let Some(sib) = next_element_sibling(dom, n) {
                    if dom.element_data(sib).is_some_and(|e| self.next_sibling_target_keys.matches(e)) && !roots.contains(&sib) {
                        roots.push(sib);
                    }
                }
            }
            if !self.subseq_sibling_target_keys.is_empty() {
                let mut at = next_element_sibling(dom, n);
                while let Some(sib) = at {
                    if !scanned_subseq.insert(sib) {
                        break;
                    }
                    if dom.element_data(sib).is_some_and(|e| self.subseq_sibling_target_keys.matches(e)) && !roots.contains(&sib) {
                        roots.push(sib);
                    }
                    if roots.len() > MAX_PATCH_SUBTREE_NODES {
                        return None;
                    }
                    at = next_element_sibling(dom, sib);
                }
            }
            if roots.len() > MAX_PATCH_SUBTREE_NODES {
                return None;
            }
        }
        let set: HashSet<NodeId> = roots.iter().copied().collect();
        roots.retain(|&r| !dom.ancestors(r).any(|a| set.contains(&a)));
        Some(roots)
    }
}

#[cfg(test)]
#[path = "style_inval_tests.rs"]
mod tests;
