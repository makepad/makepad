//! Which elements a change can restyle, read off the document's selectors.
//!
//! [`HoverFilter`] keys the compounds that carry `:hover` (also inside `:is()`,
//! `:where()` and `:not()`), split by how far a sibling combinator to their right
//! carries the effect. [`AttrInvalidator`] keys the right-hand compound of every
//! sibling combinator, so an attribute or class change (an addition or a removal)
//! restyles the changed element's subtree plus only the siblings that can match.
//! Both are strictly over-approximate: a selector they cannot classify widens the
//! set (`match_all`) or turns the fast path off (`has_nonlocal_*`), never narrows it.
//! [`snapshot_diff`] diffs element snapshots against the elements, so only the
//! changes a selector reads restyle, each only as far as it reaches.
//!
//! Cost: building scans every selector once per style engine; a query is O(keys
//! of one element) per element, O(siblings) for a `~` target.
#![forbid(unsafe_code)]

mod snapshot_diff;

use crate::shadow_js::DocumentShadow;
use crate::tree_build::Sheets;
use makepad_web_css::selector::{AttrCase, AttrOp, Combinator, Compound, PseudoClass, RelativeSelector, SimpleSelector};
use makepad_web_css::{ComplexSelector, CssRule, SelectorList, Stylesheet};
use makepad_web_dom::{Dom, ElementData, NodeId};
use std::collections::HashSet;

pub(crate) use snapshot_diff::{push_unique, snapshot_changes, snapshots_worth_diffing, SelectorDeps, SnapshotChanges};
#[cfg(test)]
use snapshot_diff::{is_style_inert_attr, past_full_restyle_ratio, DepKeys, Reach, SNAPSHOT_FULL_RESTYLE_RATIO_DEN, SNAPSHOT_FULL_RESTYLE_RATIO_NUM};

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
        if !self.tags.is_empty()
            && (self.tags.contains(e.tag.as_str())
                || (e.tag.bytes().any(|b| b.is_ascii_uppercase())
                    && self.tags.contains(&e.tag.to_ascii_lowercase())))
        {
            return true;
        }
        if !self.ids.is_empty() && e.id().is_some_and(|id| self.ids.contains(id)) {
            return true;
        }
        if !self.classes.is_empty() && e.classes.iter().any(|c| self.classes.contains(c)) {
            return true;
        }
        self.attrs.iter().any(|k| {
            e.attrs.iter().any(|a| {
                a.name.eq_ignore_ascii_case(&k.name)
                    && match &k.eq {
                        None => true,
                        Some((v, true)) => a.value == *v,
                        Some((v, false)) => a.value.eq_ignore_ascii_case(v),
                    }
            })
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrackedPseudo {
    Hover,
    Active,
    Focus,
    FocusWithin,
}

fn pseudo_matches_kind(p: &PseudoClass, kind: TrackedPseudo) -> bool {
    matches!(
        (p, kind),
        (PseudoClass::Hover, TrackedPseudo::Hover)
            | (PseudoClass::Active, TrackedPseudo::Active)
            | (PseudoClass::Focus, TrackedPseudo::Focus)
            | (PseudoClass::FocusWithin, TrackedPseudo::FocusWithin)
    )
}

fn pseudo_has_kind(p: &PseudoClass, kind: TrackedPseudo) -> bool {
    if pseudo_matches_kind(p, kind) {
        return true;
    }
    match p {
        PseudoClass::Not(list) | PseudoClass::Is(list) | PseudoClass::Where(list) => list_has_kind(list, kind),
        PseudoClass::NthChild { of: Some(list), .. } | PseudoClass::NthLastChild { of: Some(list), .. } => list_has_kind(list, kind),
        PseudoClass::Has(rels) => rels.iter().any(|r| complex_has_kind(&r.selector, kind)),
        PseudoClass::Host(Some(comp)) => compound_has_kind(comp, kind),
        _ => false,
    }
}

fn compound_has_kind(comp: &Compound, kind: TrackedPseudo) -> bool {
    comp.simples.iter().any(|s| matches!(s, SimpleSelector::Pseudo(p) if pseudo_has_kind(p, kind)))
}

fn complex_has_kind(sel: &ComplexSelector, kind: TrackedPseudo) -> bool {
    sel.compounds.iter().any(|c| compound_has_kind(c, kind))
        || sel.slotted.as_ref().is_some_and(|c| compound_has_kind(c, kind))
        || sel.part.as_ref().is_some_and(|part| part.state.iter().any(
            |s| matches!(s, SimpleSelector::Pseudo(p) if pseudo_has_kind(p, kind))
        ))
}

const TRACKED: [TrackedPseudo; 4] = [TrackedPseudo::Hover, TrackedPseudo::Active, TrackedPseudo::Focus, TrackedPseudo::FocusWithin];

fn list_has_kind(list: &SelectorList, kind: TrackedPseudo) -> bool {
    list.selectors.iter().any(|s| complex_has_kind(s, kind))
}

/// How far a change of one element's interactive pseudo-state reaches.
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

/// Calls `f` on every author-origin selector (including `@scope` start/end preludes) inside any
/// connected shadow tree's style or adopted sheets.
fn any_shadow_selector(shadow: &DocumentShadow, pred: &mut dyn FnMut(&ComplexSelector) -> bool) -> bool {
    fn rules(list: &[CssRule], pred: &mut dyn FnMut(&ComplexSelector) -> bool) -> bool {
        for rule in list {
            match rule {
                CssRule::Style(r) => {
                    if r.selectors.selectors.iter().any(&mut *pred) {
                        return true;
                    }
                }
                CssRule::Media(m) if rules(&m.rules, pred) => return true,
                CssRule::Supports(s) if rules(&s.rules, pred) => return true,
                CssRule::Container(c) if rules(&c.rules, pred) => return true,
                CssRule::LayerBlock(l) if rules(&l.rules, pred) => return true,
                CssRule::Scope(sc) => {
                    if sc.start.as_ref().is_some_and(|l| l.selectors.iter().any(&mut *pred))
                        || sc.end.as_ref().is_some_and(|l| l.selectors.iter().any(&mut *pred))
                        || rules(&sc.rules, pred)
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
    for engine in shadow.shadow_engines.values() {
        if engine.any_author_selector(&mut *pred) {
            return true;
        }
    }
    for adopted in shadow.shadow_adopted.values() {
        for &(_, id) in adopted {
            if let Some(sheet) = shadow.sheets.get(&id) {
                if rules(&sheet.parsed.rules, pred) {
                    return true;
                }
            }
        }
    }
    false
}

/// True when a compound matched against an outer light-DOM element (`:host(...)` or `::slotted(...)`)
/// can depend on siblings, descendants, or ancestors in the outer light DOM (combinators inside
/// `:is`/`:where`/`:not`, `:has(...)`, or structural/tree pseudos).
fn outer_compound_reads_nonlocal(comp: &Compound) -> bool {
    fn complex_nonlocal(sel: &ComplexSelector) -> bool {
        sel.compounds.len() > 1
            || sel.compounds.iter().any(outer_compound_reads_nonlocal)
            || sel.slotted.as_ref().is_some_and(outer_compound_reads_nonlocal)
    }
    comp.simples.iter().any(|s| match s {
        SimpleSelector::Pseudo(p) => match p {
            PseudoClass::Has(_)
            | PseudoClass::FirstChild | PseudoClass::LastChild | PseudoClass::OnlyChild
            | PseudoClass::FirstOfType | PseudoClass::LastOfType | PseudoClass::OnlyOfType
            | PseudoClass::NthChild { .. } | PseudoClass::NthLastChild { .. }
            | PseudoClass::NthOfType { .. } | PseudoClass::NthLastOfType { .. }
            | PseudoClass::Empty | PseudoClass::Valid | PseudoClass::Invalid
            | PseudoClass::Lang(_) | PseudoClass::Dir(_) | PseudoClass::Root => true,
            PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l) => {
                l.selectors.iter().any(complex_nonlocal)
            }
            PseudoClass::Host(Some(c)) => outer_compound_reads_nonlocal(c),
            _ => false,
        },
        _ => false,
    })
}

/// True when a shadow-tree author selector can depend on mutations to outer light-DOM elements
/// outside the shadow host itself (any `:has(...)`, or `:host(...)`/`::slotted(...)` referencing
/// outer siblings/ancestors/descendants).
fn shadow_selector_reads_outer_dom(sel: &ComplexSelector) -> bool {
    fn simple_reads(s: &SimpleSelector) -> bool {
        match s {
            SimpleSelector::Pseudo(PseudoClass::Has(_)) => true,
            SimpleSelector::Pseudo(PseudoClass::Host(Some(c))) => outer_compound_reads_nonlocal(c),
            SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l)) => {
                l.selectors.iter().any(shadow_selector_reads_outer_dom)
            }
            SimpleSelector::Pseudo(PseudoClass::NthChild { of: Some(l), .. } | PseudoClass::NthLastChild { of: Some(l), .. }) => {
                l.selectors.iter().any(shadow_selector_reads_outer_dom)
            }
            _ => false,
        }
    }
    sel.compounds.iter().any(|c| c.simples.iter().any(simple_reads))
        || sel.slotted.as_ref().is_some_and(outer_compound_reads_nonlocal)
}

fn has_host_or_slotted(sel: &ComplexSelector) -> bool {
    sel.slotted.is_some() || sel.compounds.iter().any(|c| c.simples.iter().any(|s| match s {
        SimpleSelector::Pseudo(PseudoClass::Host(_)) => true,
        SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l)
            | PseudoClass::NthChild { of: Some(l), .. } | PseudoClass::NthLastChild { of: Some(l), .. }) => {
            l.selectors.iter().any(has_host_or_slotted)
        }
        SimpleSelector::Pseudo(PseudoClass::Has(rels)) => rels.iter().any(|r| has_host_or_slotted(&r.selector)),
        _ => false,
    }))
}

/// The elements whose interactive pseudo-state (`:hover`, `:active`, `:focus`, `:focus-within`)
/// can matter, keyed by how far their change reaches.
#[derive(Default)]
pub(crate) struct HoverFilter {
    pub(crate) self_keys: KeySet,
    pub(crate) next_sibling_keys: KeySet,
    pub(crate) subseq_sibling_keys: KeySet,
    /// Anchors of a descendant- or child-leading `:has()` with the tracked pseudo.
    pub(crate) has_ancestor_keys: KeySet,
    /// Anchors whose tracked pseudo can only change on a direct child.
    pub(crate) has_parent_keys: KeySet,
    /// Anchors of a sibling-leading `:has()`, before the changed node or one of its ancestors.
    pub(crate) has_prev_sibling_keys: KeySet,
    /// Matched anchors whose next sibling's subtree also needs restyling.
    pub(crate) has_anchor_next_sibling_keys: KeySet,
    /// Matched anchors whose following sibling subtrees also need restyling.
    pub(crate) has_anchor_subseq_sibling_keys: KeySet,
    pub(crate) has_nonlocal_hover: bool,
}

/// All interactive pseudo-state invalidation filters built in one pass over the document's sheets.
#[derive(Default)]
pub(crate) struct PseudoFilters {
    pub(crate) hover: HoverFilter,
    pub(crate) active: HoverFilter,
    pub(crate) focus: HoverFilter,
    pub(crate) focus_within: HoverFilter,
    /// Single-compound `::part()` hosts whose own pseudo-state matters.
    pub(crate) part_host_keys: [KeySet; 4],
    /// Part-state, complex or unkeyable `::part()` rules, per tracked pseudo.
    pub(crate) part_nonlocal: [bool; 4],
    /// A shadow selector with a tracked pseudo reads nonlocal state.
    pub(crate) has_shadow_nonlocal_pseudo: bool,
    /// A shadow selector with a tracked pseudo refers to a host or slotted element.
    pub(crate) has_shadow_host_or_slotted_pseudo: bool,
}

impl PseudoFilters {
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let mut filters = Self::default();
        // Built-in UA stylesheet (`css/src/ua.rs:90`): `input, select, textarea, button:focus-visible`
        // (parsed as `PseudoClass::Focus`). Always include those tags so UA focus rings are never skipped.
        for tag in ["input", "select", "textarea", "button"] {
            filters.focus.self_keys.tags.insert(tag.to_string());
        }
        let mut scope_nonlocal = [false; 4];
        let mut scope = |rule: &CssRule| {
            if let CssRule::Scope(sc) = rule {
                for (slot, kind) in scope_nonlocal.iter_mut().zip(TRACKED) {
                    *slot |= sc.start.as_ref().is_some_and(|l| list_has_kind(l, kind))
                        || sc.end.as_ref().is_some_and(|l| list_has_kind(l, kind));
                }
            }
        };
        each_selector(sheets, shadow, &mut |sel| {
            for kind in TRACKED {
                if !complex_has_kind(sel, kind) { continue; }
                if let Some(part) = &sel.part {
                    let i = kind as usize;
                    if sel.compounds.len() != 1 || outer_compound_reads_nonlocal(&sel.compounds[0])
                        || part.state.iter().any(|s| matches!(s, SimpleSelector::Pseudo(p) if pseudo_has_kind(p, kind)))
                    {
                        filters.part_nonlocal[i] = true;
                    } else {
                        filters.part_host_keys[i].insert_compound(&sel.compounds[0]);
                        filters.part_nonlocal[i] |= filters.part_host_keys[i].match_all;
                    }
                    continue;
                }
                let filter = match kind {
                    TrackedPseudo::Hover => &mut filters.hover,
                    TrackedPseudo::Active => &mut filters.active,
                    TrackedPseudo::Focus => &mut filters.focus,
                    TrackedPseudo::FocusWithin => &mut filters.focus_within,
                };
                filter.scan_complex(sel, kind, &[], None);
            }
        }, &mut scope);
        filters.hover.has_nonlocal_hover |= scope_nonlocal[0];
        filters.active.has_nonlocal_hover |= scope_nonlocal[1];
        filters.focus.has_nonlocal_hover |= scope_nonlocal[2];
        filters.focus_within.has_nonlocal_hover |= scope_nonlocal[3];
        any_shadow_selector(shadow, &mut |sel| {
            if TRACKED.into_iter().any(|kind| complex_has_kind(sel, kind)) {
                filters.has_shadow_nonlocal_pseudo |= shadow_selector_reads_outer_dom(sel);
                filters.has_shadow_host_or_slotted_pseudo |= has_host_or_slotted(sel);
            }
            false // Visit every selector, including those in later adopted sheets.
        });
        filters
    }
}

impl HoverFilter {
    #[cfg(test)]
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let mut filter = Self::default();
        let mut nonlocal = false;
        let mut scope = |rule: &CssRule| {
            if let CssRule::Scope(sc) = rule {
                nonlocal |= sc.start.as_ref().is_some_and(|l| list_has_kind(l, TrackedPseudo::Hover))
                    || sc.end.as_ref().is_some_and(|l| list_has_kind(l, TrackedPseudo::Hover));
            }
        };
        each_selector(sheets, shadow, &mut |sel| {
            if complex_has_kind(sel, TrackedPseudo::Hover) {
                filter.scan_complex(sel, TrackedPseudo::Hover, &[], None);
            }
        }, &mut scope);
        filter.has_nonlocal_hover |= nonlocal;
        filter
    }

    /// Scans `sel` whose subject is the element `outer` (the compound holding
    /// the `:is()`/`:where()`/`:not()` it sits in) describes, with `outer_right`
    /// the combinators from that element toward the outer subject.
    fn scan_complex(
        &mut self,
        sel: &ComplexSelector,
        kind: TrackedPseudo,
        outer_right: &[Combinator],
        outer: Option<(&[SimpleSelector], bool)>,
    ) {
        if self.has_nonlocal_hover {
            return;
        }
        if sel.slotted.as_ref().is_some_and(|c| compound_has_kind(c, kind)) || sel.part.is_some() {
            self.has_nonlocal_hover = true;
            return;
        }
        for (idx, comp) in sel.compounds.iter().enumerate() {
            if !compound_has_kind(comp, kind) {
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
                if pseudo_matches_kind(p, kind) {
                    direct = true;
                    continue;
                }
                match p {
                    PseudoClass::Is(list) | PseudoClass::Where(list) | PseudoClass::Not(list) => {
                        let negated = matches!(p, PseudoClass::Not(_));
                        let own: Vec<SimpleSelector> = keyed.iter()
                            .filter(|k| !matches!(k, SimpleSelector::Pseudo(PseudoClass::Not(_))))
                            .cloned().collect();
                        for inner in list.selectors.iter().filter(|i| complex_has_kind(i, kind)) {
                            self.scan_complex(inner, kind, &right, Some((&own, negated)));
                        }
                    }
                    PseudoClass::Has(rels) if rels.iter().any(|r| complex_has_kind(&r.selector, kind)) => {
                        if rels.iter().any(|r| !safe_has_relative_selector(&r.selector)) {
                            self.has_nonlocal_hover = true;
                            return;
                        }
                        let anchor: Vec<_> = keyed.iter()
                            .filter(|s| !matches!(s, SimpleSelector::Pseudo(PseudoClass::Not(_))))
                            .cloned().collect();
                        for r in rels.iter().filter(|r| complex_has_kind(&r.selector, kind)) {
                            let keys = match r.leading {
                                Combinator::NextSibling | Combinator::SubsequentSibling => &mut self.has_prev_sibling_keys,
                                Combinator::Child if only_direct_child(r) => &mut self.has_parent_keys,
                                Combinator::Descendant | Combinator::Child => &mut self.has_ancestor_keys,
                            };
                            keys.insert_simples(&anchor);
                            if keys.match_all {
                                self.has_nonlocal_hover = true;
                                return;
                            }
                        }
                        key_sibling_reach(&right, &anchor, &mut self.has_anchor_next_sibling_keys,
                            &mut self.has_anchor_subseq_sibling_keys);
                    }
                    p if pseudo_has_kind(p, kind) => {
                        self.has_nonlocal_hover = true;
                        return;
                    }
                    _ => {}
                }
            }
            if direct {
                self.self_keys.insert_simples(&keyed);
                key_sibling_reach(&right, &keyed, &mut self.next_sibling_keys, &mut self.subseq_sibling_keys);
            }
        }
    }

    /// How far a change of `node`'s pseudo-state reaches.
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

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn may_affect_any(&self, dom: &Dom, changed: &[NodeId]) -> bool {
        if self.has_nonlocal_hover {
            return !changed.is_empty();
        }
        changed.iter().any(|&n| self.impact_of(dom, n) != HoverImpact::None)
    }
}

fn key_sibling_reach(right: &[Combinator], simples: &[SimpleSelector], next: &mut KeySet, subsequent: &mut KeySet) {
    use Combinator::{NextSibling, SubsequentSibling};
    match right {
        [SubsequentSibling, ..] | [NextSibling, NextSibling | SubsequentSibling, ..] => subsequent.insert_simples(simples),
        [NextSibling, ..] => next.insert_simples(simples),
        _ => {}
    }
}

/// The next element sibling: elements are the slots with a tag atom (the dense
/// `tag_atoms` array, no `NodeData` read).
pub(crate) fn next_element_sibling(dom: &Dom, node: NodeId) -> Option<NodeId> {
    std::iter::successors(dom.next_sibling(node), |&n| dom.next_sibling(n)).find(|&n| !dom.tag_atom(n).is_none())
}

pub(crate) fn prev_element_sibling(dom: &Dom, node: NodeId) -> Option<NodeId> {
    std::iter::successors(dom.prev_sibling(node), |&n| dom.prev_sibling(n)).find(|&n| !dom.tag_atom(n).is_none())
}

/// True when `sel` (inside `:has(...)`) stays strictly within the directional
/// region implied by its leading combinator (descendants/children for Descendant/Child,
/// or following siblings and their descendants for NextSibling/SubsequentSibling),
/// without inner `:is()`/`:where()`/`:not()` combinators that could reach left of the anchor
/// (e.g. `.a:has(+ :is(.on ~ .b))`) or `:nth-child(... of ...)`.
fn safe_has_relative_selector(sel: &ComplexSelector) -> bool {
    if sel.slotted.is_some() || sel.part.is_some() {
        return false;
    }
    fn safe_simples(simples: &[SimpleSelector], allow_combinators_in_fn: bool) -> bool {
        for s in simples {
            let SimpleSelector::Pseudo(p) = s else { continue };
            match p {
                PseudoClass::Has(_)
                | PseudoClass::NthChild { of: Some(_), .. }
                | PseudoClass::NthLastChild { of: Some(_), .. } => return false,
                PseudoClass::Is(list) | PseudoClass::Where(list) | PseudoClass::Not(list) => {
                    for inner in &list.selectors {
                        if (!allow_combinators_in_fn && inner.compounds.len() > 1)
                            || !safe_has_relative_selector(inner)
                        {
                            return false;
                        }
                    }
                }
                _ => {}
            }
        }
        true
    }
    // Any sibling combinator inside a `:has(...)` compound chain can reach siblings
    // of descendants (still under the anchor for Descendant/Child, or following siblings
    // of the anchor for NextSibling/SubsequentSibling), EXCEPT functional `:is()`/`:where()`/`:not()`
    // with combinators on a top-level compound of a sibling-leading relative selector can
    // reach *left* of the anchor (`.a:has(+ :is(.on ~ .b))`). Disallowing combinators inside
    // `:is()`/`:where()`/`:not()` within `:has()` closes that counterexample soundly.
    sel.compounds.iter().all(|c| safe_simples(&c.simples, false))
}

/// Called for a safe relative selector, so functional branches contain no combinators or nested `:has()`.
fn only_direct_child(rel: &RelativeSelector) -> bool {
    fn reads_descendants(comp: &Compound) -> bool {
        comp.simples.iter().any(|s| match s {
            SimpleSelector::Pseudo(
                PseudoClass::Valid | PseudoClass::Invalid | PseudoClass::Empty | PseudoClass::FocusWithin | PseudoClass::Dir(_),
            ) => true,
            SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l)) =>
                l.selectors.iter().any(|s| s.compounds.iter().any(reads_descendants)),
            _ => false,
        })
    }
    rel.leading == Combinator::Child && matches!(rel.selector.compounds.as_slice(), [c] if !reads_descendants(c))
}

fn contains_sibling(sel: &ComplexSelector) -> bool {
    sel.compounds.iter().enumerate().any(|(i, c)| {
        (i + 1 < sel.compounds.len() && matches!(c.combinator, Combinator::NextSibling | Combinator::SubsequentSibling))
            || c.simples.iter().any(|s| matches!(s,
                SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l))
                if l.selectors.iter().any(contains_sibling)))
    })
}

/// Which elements an attribute or class change restyles: the changed element's
/// subtree, siblings a sibling rule reaches, and outer `:has(...)` anchors
/// keyed by static selector keys.
#[derive(Default)]
pub(crate) struct AttrInvalidator {
    /// True if any rule uses `@scope`, `:nth-child(... of ...)`, an unkeyable/complex `:has(...)`,
    /// or `::slotted(:has(...))`.
    pub(crate) has_nonlocal_selectors: bool,
    /// RHS (affected sibling) keys of `Combinator::NextSibling` (`+`).
    pub(crate) next_sibling_target_keys: KeySet,
    /// RHS (affected sibling) keys of `Combinator::SubsequentSibling` (`~`), and of
    /// `+` chains that reach two or more siblings on.
    pub(crate) subseq_sibling_target_keys: KeySet,
    /// Outer anchor keys of `:has(<descendant/child ...>)`: checked against strict ancestors of `n`.
    pub(crate) has_ancestor_keys: KeySet,
    /// Keyed anchors of `:has(> X)` where X depends only on the direct child and its surroundings.
    pub(crate) has_parent_keys: KeySet,
    /// Outer anchor keys of `:has(+ / ~ ...)`: checked against previous element siblings of every inclusive ancestor of `n`.
    pub(crate) has_prev_sibling_keys: KeySet,
    /// True if any rule uses `:valid` or `:invalid` (which inspect descendants of `<form>`/`<fieldset>`).
    pub(crate) has_valid_invalid: bool,
    /// True if any shadow tree stylesheet contains `:has(...)` (e.g. `:host(:has(.x))`).
    pub(crate) shadow_has_selector: bool,
    /// Every key the selectors read, for diffing element snapshots.
    pub(crate) deps: SelectorDeps,
}

impl AttrInvalidator {
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let mut inv = Self::default();
        let mut has_scope = false;
        each_selector(sheets, shadow, &mut |sel| inv.scan_complex(sel, None, false, None), &mut |_| has_scope = true);
        inv.has_nonlocal_selectors |= has_scope;
        if !shadow.shadow_engines.is_empty() || !shadow.shadow_adopted.is_empty() {
            inv.shadow_has_selector = any_shadow_selector(shadow, &mut shadow_selector_reads_outer_dom);
        }
        inv.deps = SelectorDeps::build(sheets, shadow);
        inv
    }

    fn scan_complex(
        &mut self,
        sel: &ComplexSelector,
        outer: Option<(&[SimpleSelector], bool)>,
        has_outer_left_of_sibling: bool,
        outer_ancestor_key: Option<&[SimpleSelector]>,
    ) {
        let n = sel.compounds.len();
        if has_outer_left_of_sibling && n > 1 && contains_sibling(sel) {
            // A sibling hop inside the LHS of another sibling hop can escape both subtrees.
            self.has_nonlocal_selectors = true;
        }
        for (j, comp) in sel.compounds.iter().enumerate() {
            // `sel.compounds` is stored right-to-left: `comp.combinator` joins `comp` to its
            // left neighbour (`j + 1`), while `sel.compounds[j - 1].combinator` joins `comp`
            // to its right neighbour (`j - 1`).
            let right_sibling = j + 1 < n
                && matches!(comp.combinator, Combinator::NextSibling | Combinator::SubsequentSibling);
            let left_of_sibling = j > 0
                && matches!(sel.compounds[j - 1].combinator, Combinator::NextSibling | Combinator::SubsequentSibling);
            // Only child/descendant edges prove a strict ancestor of this compound.
            // An enclosing functional selector shares the inner subject (j == 0).
            let ancestor_key = || (j + 1..n)
                .take_while(|&k| matches!(sel.compounds[k - 1].combinator, Combinator::Child | Combinator::Descendant))
                .map(|k| sel.compounds[k].simples.as_slice())
                .find(|simples| compound_keys(simples, &mut Vec::new()))
                .or_else(|| if j == 0 { outer_ancestor_key } else { None });
            let mut own_simples: Vec<SimpleSelector> = Vec::new();
            match outer.filter(|_| j == 0) {
                Some((outer_simples, true)) => own_simples.extend(outer_simples.iter().cloned()),
                Some((outer_simples, false)) => {
                    own_simples.extend(outer_simples.iter().cloned());
                    own_simples.extend(comp.simples.iter().cloned());
                }
                None => own_simples.extend(comp.simples.iter().cloned()),
            }
            for s in &comp.simples {
                let SimpleSelector::Pseudo(p) = s else { continue };
                match p {
                    PseudoClass::NthChild { of: Some(_), .. } | PseudoClass::NthLastChild { of: Some(_), .. } => {
                        self.has_nonlocal_selectors = true;
                    }
                    PseudoClass::Valid | PseudoClass::Invalid => {
                        self.has_valid_invalid = true;
                    }
                    PseudoClass::Has(rels) => {
                        if rels.iter().any(|r| !safe_has_relative_selector(&r.selector)) {
                            self.has_nonlocal_selectors = true;
                        } else {
                            // compound_keys only extracts positive keys. If the anchor is
                            // unkeyed, a strict ancestor covers it and its siblings together.
                            let keyed = compound_keys(&own_simples, &mut Vec::new());
                            if !keyed {
                                if let Some(ancestor) = ancestor_key() {
                                    self.has_ancestor_keys.insert_simples(ancestor);
                                    continue;
                                }
                            }
                            for r in rels {
                                let keys = match r.leading {
                                    Combinator::NextSibling | Combinator::SubsequentSibling => &mut self.has_prev_sibling_keys,
                                    Combinator::Child if keyed && only_direct_child(r) => &mut self.has_parent_keys,
                                    Combinator::Child | Combinator::Descendant => &mut self.has_ancestor_keys,
                                };
                                keys.insert_simples(&own_simples);
                                self.has_nonlocal_selectors |= keys.match_all;
                            }
                        }
                    }
                    PseudoClass::Is(list) | PseudoClass::Where(list) | PseudoClass::Not(list) => {
                        let negated = matches!(p, PseudoClass::Not(_));
                        let pass: Vec<SimpleSelector> = own_simples.iter()
                            .filter(|k| !matches!(k, SimpleSelector::Pseudo(PseudoClass::Not(_))))
                            .cloned().collect();
                        let ancestor = ancestor_key();
                        for inner in &list.selectors {
                            self.scan_complex(
                                inner,
                                Some((&pass, negated)),
                                has_outer_left_of_sibling || left_of_sibling,
                                ancestor,
                            );
                        }
                    }
                    _ => {}
                }
            }
            // `compounds[j].combinator` joins it to its left neighbour; the last one's is unused.
            if !right_sibling {
                continue;
            }
            let chain: Vec<Combinator> = sel.compounds[j..n - 1].iter().map(|c| c.combinator)
                .take_while(|c| matches!(c, Combinator::NextSibling | Combinator::SubsequentSibling)).collect();
            if chain.len() >= 2 || chain.contains(&Combinator::SubsequentSibling) {
                self.subseq_sibling_target_keys.insert_simples(&own_simples);
            } else {
                self.next_sibling_target_keys.insert_simples(&own_simples);
            }
        }
        if let Some(slotted) = &sel.slotted {
            if slotted.simples.iter().any(|s| matches!(
                s,
                SimpleSelector::Pseudo(
                    PseudoClass::Has(_)
                        | PseudoClass::NthChild { of: Some(_), .. }
                        | PseudoClass::NthLastChild { of: Some(_), .. }
                )
            )) {
                self.has_nonlocal_selectors = true;
            }
        }
    }
}

#[cfg(test)]
#[path = "../style_inval_tests.rs"]
mod tests;
