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

use crate::interaction::TrackedPseudo;
use crate::shadow_js::DocumentShadow;
use crate::tree_build::Sheets;
use makepad_web_css::selector::{AttrCase, AttrOp, Combinator, Compound, NsPrefix, PseudoClass, RelativeSelector, SimpleSelector};
use makepad_web_css::{ComplexSelector, CssRule, SelectorList, StyleEngine, Stylesheet};
use makepad_web_dom::{Dom, ElementData, NodeId};
use makepad_compact_str::CompactStr;
use std::borrow::Cow;
use std::collections::HashSet;

pub(crate) use crate::session::push_unique;
pub(crate) use snapshot_diff::{snapshot_changes, DepKeys, SelectorDeps, SnapshotChanges};
#[cfg(test)]
use snapshot_diff::{is_style_inert_attr, Reach};

/// An attribute a selector tests: its lowercased name and, for `[name=value]`,
/// the value and whether it compares case-sensitively.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AttrKey {
    pub name: CompactStr,
    pub eq: Option<(CompactStr, bool)>,
}

impl AttrKey {
    fn matches(&self, name: &str, value: &str) -> bool {
        name.eq_ignore_ascii_case(&self.name) && match &self.eq {
            None => true,
            Some((v, true)) => v == value,
            Some((v, false)) => value.eq_ignore_ascii_case(v),
        }
    }
}

/// The static keys of a set of compounds; an element matching none of them
/// cannot match any of the compounds.
#[derive(Default, Debug)]
pub(crate) struct KeySet {
    pub match_all: bool,
    pub tags: HashSet<CompactStr>,
    pub classes: HashSet<CompactStr>,
    pub ids: HashSet<CompactStr>,
    pub attrs: Vec<AttrKey>,
    attr_dedup: HashSet<AttrKey>,
}

/// The most specific key of one compound.
enum Key {
    Id(CompactStr),
    Class(CompactStr),
    Attr(AttrKey),
    Tag(CompactStr),
}

fn plain_key(simples: &[SimpleSelector]) -> Option<Key> {
    let find = |f: fn(&SimpleSelector) -> Option<Key>| simples.iter().find_map(f);
    find(|s| if let SimpleSelector::Id(id) = s { Some(Key::Id(id.clone())) } else { None })
        .or_else(|| find(|s| if let SimpleSelector::Class(c) = s { Some(Key::Class(c.clone())) } else { None }))
        .or_else(|| find(|s| match s {
            // A qualified selector can read a different spelling via a namespace binding.
            SimpleSelector::Attr { ns: NsPrefix::None, name, op, value, case, .. } => {
                let sensitive = matches!(case, AttrCase::Sensitive);
                let value = if sensitive { value.clone() } else { value.to_ascii_lowercase().into() };
                let eq = matches!(op, AttrOp::Equals).then_some((value, sensitive));
                Some(Key::Attr(AttrKey { name: name.to_ascii_lowercase().into(), eq }))
            }
            _ => None,
        }))
        .or_else(|| find(|s| if let SimpleSelector::Type(_, t) = s { Some(Key::Tag(t.to_ascii_lowercase().into())) } else { None }))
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

    /// Keys elements that have the attribute `name`, whatever its value.
    pub(crate) fn insert_attr_presence(&mut self, name: &str) {
        let key = AttrKey { name: name.into(), eq: None };
        if self.attr_dedup.insert(key.clone()) { self.attrs.push(key); }
    }

    /// Whether `e` can match one of the compounds: O(1) per key kind.
    pub(crate) fn matches(&self, e: &ElementData) -> bool {
        if self.match_all {
            return true;
        }
        if !self.tags.is_empty()
            && (self.tags.contains(e.tag.as_str())
                || (e.tag.bytes().any(|b| b.is_ascii_uppercase())
                    && self.tags.contains(e.tag.to_ascii_lowercase().as_str())))
        {
            return true;
        }
        if !self.ids.is_empty() && e.id().is_some_and(|id| self.ids.contains(id)) {
            return true;
        }
        if !self.classes.is_empty() && e.classes.iter().any(|c| self.classes.contains(c.as_str())) {
            return true;
        }
        self.attrs.iter().any(|k| e.attrs.iter().any(|a| k.matches(&a.name, &a.value)))
    }
}

fn pseudo_matches_kind(p: &PseudoClass, kind: TrackedPseudo) -> bool {
    matches!(
        (p, kind),
        (PseudoClass::Hover, TrackedPseudo::Hover)
            | (PseudoClass::Active, TrackedPseudo::Active)
            | (PseudoClass::Focus | PseudoClass::FocusVisible, TrackedPseudo::Focus)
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
        PseudoClass::Host(Some(comp)) | PseudoClass::HostContext(comp) => compound_has_kind(comp, kind),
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

pub(crate) const TRACKED: [TrackedPseudo; 4] = [TrackedPseudo::Hover, TrackedPseudo::Active, TrackedPseudo::Focus, TrackedPseudo::FocusWithin];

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
/// and `scope` on every `@scope` prelude. Shadow-tree sheets are not among them.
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
        if let Some(sheet) = shadow.active_sheet(id) {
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
            if let Some(sheet) = shadow.active_sheet(id) {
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
            PseudoClass::Host(Some(c)) | PseudoClass::HostContext(c) => outer_compound_reads_nonlocal(c),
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
            SimpleSelector::Pseudo(PseudoClass::Has(_) | PseudoClass::HostContext(_)) => true,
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

/// Calls `f` on every compound a shadow tree's selector matches against elements of outer trees:
/// the arguments of `:host()`, `:host-context()` and `::slotted()`.
fn each_outer_compound(sel: &ComplexSelector, f: &mut dyn FnMut(&Compound)) {
    sel.slotted.iter().for_each(&mut *f);
    for s in sel.compounds.iter().flat_map(|c| &c.simples) {
        match s {
            SimpleSelector::Pseudo(PseudoClass::Host(Some(c)) | PseudoClass::HostContext(c)) => f(c),
            SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l)) => {
                l.selectors.iter().for_each(|inner| each_outer_compound(inner, f));
            }
            _ => {}
        }
    }
}

/// Whether one compound holds both `:host` and `:has()`: its anchor is the host, and what it
/// looks for is in the shadow tree.
fn anchors_has_at_host(sel: &ComplexSelector) -> bool {
    fn holds(c: &Compound, kind: fn(&PseudoClass) -> bool) -> bool {
        c.simples.iter().any(|s| matches!(s, SimpleSelector::Pseudo(p) if kind(p) || matches!(p,
            PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l)
                if l.selectors.iter().flat_map(|s| &s.compounds).any(|c| holds(c, kind)))))
    }
    sel.compounds.iter().any(|c| holds(c, |p| matches!(p, PseudoClass::Host(_) | PseudoClass::HostContext(_)))
        && holds(c, |p| matches!(p, PseudoClass::Has(_))))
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

/// All interactive pseudo-state invalidation filters, one of each per [`TrackedPseudo`], built in
/// one pass over the sheets of the document and of the shadow trees.
#[derive(Default)]
pub(crate) struct PseudoFilters {
    /// By what selectors read of the elements of their own tree.
    pub(crate) own_tree: [HoverFilter; 4],
    /// Single-compound `::part()` hosts whose own pseudo-state matters.
    pub(crate) part_host_keys: [KeySet; 4],
    /// Part-state, complex or unkeyable `::part()` rules.
    pub(crate) part_nonlocal: [bool; 4],
    /// A shadow tree's selector reads the state beyond its host and what is slotted in it.
    pub(crate) shadow_nonlocal: [bool; 4],
    /// A shadow tree's selector reads the state of its host or of a slotted element.
    pub(crate) shadow_outer: [bool; 4],
}

impl PseudoFilters {
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let mut filters = Self::default();
        // The built-in UA stylesheet's focus ring (`:focus-visible` on controls, links, `[tabindex]`
        // and `[contenteditable]`) is not among `sheets`: key every element it can reach.
        for tag in ["input", "select", "textarea", "button", "a", "area", "summary"] {
            filters.own_tree[TrackedPseudo::Focus as usize].self_keys.tags.insert(tag.into());
        }
        for name in ["tabindex", "contenteditable"] {
            filters.own_tree[TrackedPseudo::Focus as usize].self_keys.insert_attr_presence(name);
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
            TRACKED.into_iter().filter(|&kind| complex_has_kind(sel, kind)).for_each(|kind| filters.scan(sel, kind));
        }, &mut scope);
        for (filter, nonlocal) in filters.own_tree.iter_mut().zip(scope_nonlocal) { filter.has_nonlocal_hover |= nonlocal; }
        let scoped = shadow.shadow_engines.values().any(StyleEngine::has_scopes);
        any_shadow_selector(shadow, &mut |sel| {
            for kind in TRACKED.into_iter().filter(|&kind| complex_has_kind(sel, kind)) {
                filters.shadow_nonlocal[kind as usize] |= scoped || shadow_selector_reads_outer_dom(sel);
                filters.shadow_outer[kind as usize] |= has_host_or_slotted(sel);
                filters.scan(&without_outer_compounds(sel), kind);
            }
            false // Visit every selector, including those in later adopted sheets.
        });
        filters
    }

    fn scan(&mut self, sel: &ComplexSelector, kind: TrackedPseudo) {
        let i = kind as usize;
        let Some(part) = &sel.part else { return self.own_tree[i].scan_complex(sel, kind, &[], None) };
        if sel.compounds.len() != 1 || outer_compound_reads_nonlocal(&sel.compounds[0])
            || part.state.iter().any(|s| matches!(s, SimpleSelector::Pseudo(p) if pseudo_has_kind(p, kind)))
        {
            self.part_nonlocal[i] = true;
        } else {
            self.part_host_keys[i].insert_compound(&sel.compounds[0]);
            self.part_nonlocal[i] |= self.part_host_keys[i].match_all;
        }
    }
}

/// `sel` less what it asks of the elements of outer trees in the arguments of `:host()` and
/// `::slotted()`.
fn without_outer_compounds(sel: &ComplexSelector) -> ComplexSelector {
    let mut sel = sel.clone();
    sel.slotted = None;
    for s in sel.compounds.iter_mut().flat_map(|c| &mut c.simples) {
        if let SimpleSelector::Pseudo(p @ (PseudoClass::Host(_) | PseudoClass::HostContext(_))) = s { *p = PseudoClass::Host(None); }
    }
    sel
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

/// Where text can determine directionality, as in `dom_adapter::auto_direction`.
enum DirectionBoundary {
    Automatic,
    Isolated,
    Inherited,
}

fn direction_boundary(e: &ElementData) -> DirectionBoundary {
    let dir = e.attr("dir").unwrap_or("");
    if dir.eq_ignore_ascii_case("ltr") || dir.eq_ignore_ascii_case("rtl") {
        DirectionBoundary::Isolated
    } else if e.is_html("bdi") || dir.eq_ignore_ascii_case("auto") {
        DirectionBoundary::Automatic
    } else if matches!(e.tag.as_str(), "script" | "style" | "textarea") {
        DirectionBoundary::Isolated
    } else {
        DirectionBoundary::Inherited
    }
}

/// A child-list edit can affect descendants of a child with unchanged
/// inherited style. Simple sibling and positional tests have to match at
/// the changed list. A nested selector may instead match further down.
#[derive(Default)]
pub(crate) struct StructuralReach {
    boundary: KeySet,
    nested: KeySet,
}

impl StructuralReach {
    // :is(), :where() and :not() test the same element. A single compound
    // in each arm keeps its positional tests there, even under negation.
    // A combinator in an arm can instead test an ancestor of that element.
    fn reaches_outside(c: &Compound) -> bool {
        c.simples.iter().any(|s| match s {
            SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l)) =>
                l.selectors.iter().any(|branch| match branch.compounds.as_slice() {
                    [inner] => Self::reaches_outside(inner),
                    _ => true,
                }),
            SimpleSelector::Pseudo(PseudoClass::Has(rels)) =>
                rels.iter().any(|r| !safe_has_relative_selector(&r.selector)),
            _ => false,
        })
    }

    // Compounds are subject first. For ".x + .y b" or ".y:last-child b"
    // it is the .y child whose descendants can change independently of it.
    fn add(&mut self, sel: &ComplexSelector) -> bool {
        let Some(subject) = sel.compounds.first() else { return false };
        let through_host = sel.part.is_some() || sel.slotted.is_some();
        let mut below = through_host;
        let mut reads = false;
        for (i, c) in sel.compounds.iter().enumerate() {
            if i != 0 {
                let rhs = &sel.compounds[i - 1];
                match rhs.combinator {
                    Combinator::Child | Combinator::Descendant => below = true,
                    Combinator::NextSibling | Combinator::SubsequentSibling if below => {
                        reads = true;
                        self.boundary.insert_compound(rhs);
                    }
                    _ => {}
                }
            }
            for simple in &c.simples {
                if let SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l)) = simple {
                    // A nested selector's subject is the current compound.
                    for branch in &l.selectors {
                        if self.add(branch) {
                            reads = true;
                            self.nested.insert_compound(subject);
                        }
                    }
                }
            }
            if !below || !outer_compound_reads_nonlocal(c) { continue; }
            reads = true;
            if !compound_keys(&c.simples, &mut Vec::new()) {
                // Even an unkeyed anchor must have a matching subject.
                self.nested.insert_compound(subject);
            } else if compound_reads_implicit(c) || Self::reaches_outside(c) {
                self.nested.insert_compound(c);
            } else {
                // A positional test reads its immediate siblings. An anchor
                // inside a clean child cannot see outside that child. A
                // changed anchor above the list is a separate restyle root.
                self.boundary.insert_compound(c);
            }
        }
        if through_host && reads { self.nested.match_all = true; }
        reads
    }

    pub(crate) fn crosses(&self, dom: &Dom, parent: NodeId) -> bool {
        let Some(e) = dom.element_data(parent) else { return true };
        // Only the first legend exempts its controls from disabledness.
        // Its own style can stay unchanged as another legend takes its place.
        if e.is_html("fieldset") && e.attr("disabled").is_some() { return true; }
        // CSS direction can be overridden while :dir() still follows the first strong character.
        if matches!(direction_boundary(e), DirectionBoundary::Automatic) { return true; }
        if self.boundary.is_empty() && self.nested.is_empty() { return false; }
        if self.nested.match_all || self.boundary.matches(e) || e.shadow_root.is_some() || e.is_html("slot")
            || dom.quirks_mode(dom.composed_root(parent)) == makepad_web_dom::QuirksMode::Quirks {
            return true;
        }
        if dom.children(parent).any(|n| dom.dirty_bits(n) == 0
            && dom.element_data(n).is_some_and(|e| self.boundary.matches(e))) {
            return true;
        }
        !self.nested.is_empty() && std::iter::once(parent).chain(dom.ancestors(parent)).chain(dom.descendants(parent))
            .any(|n| dom.element_data(n).is_some_and(|e| e.shadow_root.is_some() || e.is_html("slot") || self.nested.matches(e)))
    }
}

/// Which elements an attribute or class change restyles: the changed element's
/// subtree, siblings a sibling rule reaches, and outer `:has(...)` anchors
/// keyed by static selector keys.
#[derive(Default)]
pub(crate) struct AttrInvalidator {
    /// True if any rule uses `@scope`, `:nth-child(... of ...)`, an unsafe/nested `:has(...)`,
    /// an unkeyed sibling-RHS `:has(...)`, `::slotted(:has(...))`, or form peer state.
    pub(crate) has_nonlocal_selectors: bool,
    /// Rechecking direct children alone cannot prove their descendants unchanged.
    pub(crate) structural_descendants: StructuralReach,
    /// True if any safe `:has(...)` has an unkeyable anchor (with no keyed ancestor).
    /// Only mutations touching `deps.unkeyed_has_inner` (or structure/pseudo) fall back to full restyle.
    pub(crate) has_unkeyed_has: bool,
    /// Required first children in unkeyed `:has(> key ...)` branches. An unrestricted
    /// branch disables the filter for the whole sheet set.
    unkeyed_has_children: KeySet,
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
    /// Every key the selectors read, for diffing element snapshots.
    pub(crate) deps: SelectorDeps,
}

/// These tests can read attributes beyond the names recorded in DepKeys,
/// including namespace bindings and the state of a radio group elsewhere.
fn reads_implicit_attributes(sel: &ComplexSelector) -> bool {
    sel.slotted.is_some() || sel.part.is_some() || sel.pseudo_element.is_some()
        || sel.compounds.iter().any(compound_reads_implicit)
}

fn compound_reads_implicit(c: &Compound) -> bool {
    fn implicit(s: &SimpleSelector) -> bool {
        if let SimpleSelector::Attr { ns, .. } = s { return !matches!(ns, NsPrefix::None); }
        let (SimpleSelector::Pseudo(p) | SimpleSelector::PostPseudo(p)) = s else { return false };
        match p {
            PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l)
            | PseudoClass::NthChild { of: Some(l), .. } | PseudoClass::NthLastChild { of: Some(l), .. } => {
                l.selectors.iter().any(reads_implicit_attributes)
            }
            PseudoClass::Has(rels) => rels.iter().any(|r| reads_implicit_attributes(&r.selector)),
            // Structural-only pseudos depend on DOM tree topology (already Reach::ALL on structural edits).
            PseudoClass::Root
            | PseudoClass::FirstChild
            | PseudoClass::LastChild
            | PseudoClass::OnlyChild
            | PseudoClass::FirstOfType
            | PseudoClass::LastOfType
            | PseudoClass::OnlyOfType
            | PseudoClass::Empty
            | PseudoClass::NthChild { of: None, .. }
            | PseudoClass::NthLastChild { of: None, .. }
            | PseudoClass::NthOfType { .. }
            | PseudoClass::NthLastOfType { .. } => false,
            _ => true,
        }
    }
    c.simples.iter().any(implicit)
}

impl AttrInvalidator {
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let mut inv = Self::default();
        let mut unkeyed_has_inner = DepKeys::default();
        let mut unkeyed_has_implicit = false;
        let mut has_scope = false;
        let mut nonlocal_state = false;
        let mut deps = SelectorDeps::build(sheets, shadow);
        let mut scan = |sel: &ComplexSelector, unbounded: bool| {
            inv.structural_descendants.add(sel);
            if inv.scan_complex(sel, None, false, None, &mut unkeyed_has_inner, &mut unkeyed_has_implicit) || unbounded {
                inv.has_nonlocal_selectors = true;
                deps.nonlocal.add_complex(sel);
                nonlocal_state |= unbounded || reads_implicit_attributes(sel);
            }
        };
        each_selector(sheets, shadow, &mut |sel| scan(sel, false), &mut |_| has_scope = true);
        // A tree's rules reach its own elements, its host's parts and slotted children, which all
        // render inside the host: the keys of every tree's selectors are one set with the
        // document's, and an outer element a selector names is keyed by what it says of it.
        for engine in shadow.shadow_engines.values() {
            let scoped = engine.has_scopes();
            has_scope |= scoped;
            engine.any_author_selector(|sel| {
                scan(sel, scoped || anchors_has_at_host(sel));
                each_outer_compound(sel, &mut |c| scan(&ComplexSelector {
                    compounds: vec![c.clone()], pseudo_element: None, slotted: None, part: None, specificity: sel.specificity,
                }, false));
                false
            });
        }
        // A removed subtree can have held the checked radio of a group
        // or a form's first submit button. Only its parent is still known.
        inv.has_nonlocal_selectors |= has_scope || deps.form_peers;
        inv.deps = deps;
        inv.deps.nonlocal_attr_keys_complete = inv.has_nonlocal_selectors && !has_scope && !nonlocal_state;
        inv.deps.has_unkeyed_has = inv.has_unkeyed_has;
        inv.deps.unkeyed_has_inner = unkeyed_has_inner;
        inv.deps.unkeyed_has_implicit = unkeyed_has_implicit;
        // A state or namespace dependency may originate outside the keyed
        // branch. Keep it through the ancestor filter for the full cascade.
        inv.unkeyed_has_children.match_all |= unkeyed_has_implicit;
        inv
    }

    fn scan_complex(
        &mut self,
        sel: &ComplexSelector,
        outer: Option<(&[SimpleSelector], bool)>,
        has_outer_left_of_sibling: bool,
        outer_ancestor_key: Option<&[SimpleSelector]>,
        unkeyed_has_inner: &mut DepKeys,
        unkeyed_has_implicit: &mut bool,
    ) -> bool {
        let mut nonlocal = false;
        let n = sel.compounds.len();
        if has_outer_left_of_sibling && n > 1 && contains_sibling(sel) {
            // A sibling hop inside the LHS of another sibling hop can escape both subtrees.
            nonlocal = true;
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
            // Only a positive nested subject combines its keys with the outer ones.
            let own_simples = match outer.filter(|_| j == 0) {
                Some((outer_simples, true)) => Cow::Borrowed(outer_simples),
                Some((outer_simples, false)) if !outer_simples.is_empty() => {
                    Cow::Owned([outer_simples, comp.simples.as_slice()].concat())
                }
                _ => Cow::Borrowed(comp.simples.as_slice()),
            };
            for s in &comp.simples {
                let SimpleSelector::Pseudo(p) = s else { continue };
                match p {
                    PseudoClass::NthChild { of: Some(_), .. } | PseudoClass::NthLastChild { of: Some(_), .. } => {
                        nonlocal = true;
                    }
                    PseudoClass::Valid | PseudoClass::Invalid => {
                        self.has_valid_invalid = true;
                    }
                    PseudoClass::Has(rels) => {
                        if rels.iter().any(|r| !safe_has_relative_selector(&r.selector)) {
                            nonlocal = true;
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
                            if keyed {
                                for r in rels {
                                    let keys = match r.leading {
                                        Combinator::NextSibling | Combinator::SubsequentSibling => &mut self.has_prev_sibling_keys,
                                        Combinator::Child if only_direct_child(r) => &mut self.has_parent_keys,
                                        Combinator::Child | Combinator::Descendant => &mut self.has_ancestor_keys,
                                    };
                                    keys.insert_simples(&own_simples);
                                }
                            } else if right_sibling || outer.is_some_and(|(_, neg)| neg) {
                                nonlocal = true;
                            } else {
                                self.has_unkeyed_has = true;
                                for r in rels {
                                    match r.selector.compounds.last() {
                                        Some(first) if r.leading == Combinator::Child && !contains_sibling(&r.selector) => {
                                            self.unkeyed_has_children.insert_compound(first);
                                        }
                                        _ => self.unkeyed_has_children.match_all = true,
                                    }
                                    unkeyed_has_inner.add_complex(&r.selector);
                                    *unkeyed_has_implicit |= reads_implicit_attributes(&r.selector);
                                }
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
                            nonlocal |= self.scan_complex(
                                inner,
                                Some((&pass, negated)),
                                has_outer_left_of_sibling || left_of_sibling,
                                ancestor,
                                unkeyed_has_inner,
                                unkeyed_has_implicit,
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
                nonlocal = true;
            }
        }
        nonlocal
    }
}

#[cfg(test)]
#[path = "../style_inval_tests.rs"]
mod tests;
