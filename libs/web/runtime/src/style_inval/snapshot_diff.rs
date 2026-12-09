//! Element snapshots against the elements: which changes a selector can read, and how far
//! each one reaches.
//!
//! The DOM records an element's `id`, classes, pseudo state and each mutated attribute's old
//! value before its first change (`ElementSnapshot`), with no cap on how many elements a
//! turn touches. [`snapshot_changes`] diffs each queued element against its snapshot: only
//! classes added or removed, an `id` that changed, attributes whose value differs at the end
//! (a change undone in the same turn is none), the pseudo state and the form control state.
//! A change restyles only when a selector of any sheet ([`SelectorDeps::used`]), a UA rule, a
//! presentational hint, a pseudo-class or `attr()` can read it; it walks the element's
//! siblings only when a compound left of `+`/`~` names it, and its ancestors and their earlier
//! siblings only when a `:has()` argument does ([`Reach`]). So 400 `data-ved` writes no
//! selector names restyle nothing, and toggling `.hovered` on an element with 12 classes
//! leaves the sibling rules of the other 11 alone.
//!
//! Attributes count as read unless they are in a style-inert family no UA rule, hint or
//! pseudo-class reads (`data-*`, `aria-*`, `js*`, `on*` handlers and a few scripting and
//! accessibility ones): those restyle only where an author selector or `attr()` names them.
//! Unknown attributes always restyle, so a presentational hint is never missed.
//!
//! Cost: O(changed classes + changed attributes) hash lookups per element, O(snapshots) to
//! index them; [`SelectorDeps::build`] scans every selector once per style engine.
#![forbid(unsafe_code)]

use super::{any_shadow_selector, each_selector, next_element_sibling, prev_element_sibling, AttrInvalidator};
use crate::js_host::WebHost;
use crate::shadow_js::DocumentShadow;
use crate::style_patch::MAX_PATCH_SUBTREE_NODES;
use crate::tree_build::Sheets;
use makepad_web_css::media::Condition;
use makepad_web_css::selector::{Combinator, Compound, PseudoClass, SimpleSelector};
use makepad_web_css::tokenizer::tokenize;
use makepad_web_css::{ComplexSelector, CssRule, Declaration, Token};
use makepad_web_dom::{AttrNamespace, Dom, ElementData, ElementSnapshot, Namespace, NodeData, NodeId};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;

/// More than `NUM / DEN` of the arena's elements with CSS-relevant changes restyle the whole
/// document: past half, one full pass costs less than the subtree passes and their sibling and
/// `:has()` walks.
pub(crate) const SNAPSHOT_FULL_RESTYLE_RATIO_NUM: usize = 1;
pub(crate) const SNAPSHOT_FULL_RESTYLE_RATIO_DEN: usize = 2;
/// The ratio applies from this many relevant elements: fewer subtrees cost less than a full pass.
const SNAPSHOT_RATIO_MIN_NODES: usize = 32;
/// More snapshots than this, held for over half the arena's nodes, restyle in full undiffed.
const SNAPSHOT_DIFF_MAX: usize = 4096;

/// How far one element's change reaches past its own subtree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reach {
    /// The siblings a `+`/`~` rule can reach.
    pub siblings: bool,
    /// The `:has()` anchors among its ancestors and their earlier siblings, and the
    /// `<form>`/`<fieldset>` ancestors of `:valid`/`:invalid`.
    pub has: bool,
}

impl Reach {
    pub(crate) const SELF: Self = Self { siblings: false, has: false };
    pub(crate) const ALL: Self = Self { siblings: true, has: true };

    fn union(self, other: Self) -> Self {
        Self { siblings: self.siblings || other.siblings, has: self.has || other.has }
    }
}

fn lower(s: &str) -> Cow<'_, str> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) { Cow::Owned(s.to_ascii_lowercase()) } else { Cow::Borrowed(s) }
}

/// Every class, id and attribute name some selectors mention, at any depth (`:is()`, `:not()`,
/// `:has()`, `:host()`, `::slotted()`, `::part()` states, `:nth-child(of)`). ASCII-lowercased,
/// so quirks mode's case-insensitive classes and ids are covered too.
#[derive(Default, Debug)]
pub(crate) struct DepKeys {
    pub classes: HashSet<String>,
    pub ids: HashSet<String>,
    pub attrs: HashSet<String>,
    /// `:target`, which reads the `id`.
    pub target: bool,
}

impl DepKeys {
    fn add_simple(&mut self, s: &SimpleSelector) {
        match s {
            SimpleSelector::Id(id) => { self.ids.insert(id.to_ascii_lowercase()); }
            SimpleSelector::Class(c) => { self.classes.insert(c.to_ascii_lowercase()); }
            SimpleSelector::Attr { name, .. } => { self.attrs.insert(name.to_ascii_lowercase()); }
            SimpleSelector::Pseudo(p) | SimpleSelector::PostPseudo(p) => match p {
                PseudoClass::Target => self.target = true,
                PseudoClass::Not(l) | PseudoClass::Is(l) | PseudoClass::Where(l)
                | PseudoClass::NthChild { of: Some(l), .. } | PseudoClass::NthLastChild { of: Some(l), .. } => {
                    l.selectors.iter().for_each(|sel| self.add_complex(sel));
                }
                PseudoClass::Has(rels) => rels.iter().for_each(|r| self.add_complex(&r.selector)),
                PseudoClass::Host(Some(c)) => self.add_compound(c),
                _ => {}
            },
            SimpleSelector::Universal(_) | SimpleSelector::Type(..) => {}
        }
    }

    fn add_compound(&mut self, c: &Compound) {
        c.simples.iter().for_each(|s| self.add_simple(s));
    }

    pub(crate) fn add_complex(&mut self, sel: &ComplexSelector) {
        sel.compounds.iter().for_each(|c| self.add_compound(c));
        sel.slotted.iter().for_each(|c| self.add_compound(c));
        sel.part.iter().flat_map(|p| &p.state).for_each(|s| self.add_simple(s));
    }

    fn has_class(&self, class: &str) -> bool {
        self.classes.contains(lower(class).as_ref())
    }

    /// Whether a change of the `id` from or to `id` is read: by an id selector, `[id]` or `:target`.
    fn reads_id(&self, id: &str) -> bool {
        self.target || self.attrs.contains("id") || self.ids.contains(lower(id).as_ref())
    }
}

/// What the document's selectors read, for diffing element snapshots.
#[derive(Default, Debug)]
pub(crate) struct SelectorDeps {
    /// What any selector mentions: document, adopted and shadow-tree sheets, `@scope` preludes.
    pub used: DepKeys,
    /// What the compounds left of a `+`/`~` mention: a change of anything else on an element
    /// cannot change which of its siblings match.
    pub sibling_lhs: DepKeys,
    /// What `:has()` arguments mention: a change of anything else cannot change which of the
    /// element's ancestors (or their earlier siblings) match a `:has()`.
    pub has_inner: DepKeys,
    /// A declaration or a shadow tree's style text uses `attr()`: any attribute can be read.
    pub attr_fn: bool,
}

impl SelectorDeps {
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let deps = RefCell::new(Self::default());
        each_selector(sheets, shadow, &mut |sel| deps.borrow_mut().scan(sel), &mut |rule| {
            if let CssRule::Scope(sc) = rule {
                sc.start.iter().chain(&sc.end).flat_map(|l| &l.selectors).for_each(|sel| deps.borrow_mut().scan(sel));
            }
        });
        let mut deps = deps.into_inner();
        any_shadow_selector(shadow, &mut |sel| {
            deps.scan(sel);
            false
        });
        sheets_read_attr(sheets, shadow, &mut deps);
        deps
    }

    fn scan(&mut self, sel: &ComplexSelector) {
        self.used.add_complex(sel);
        self.scan_nested(sel);
    }

    /// The sibling left-hand sides and `:has()` arguments of `sel`, at any depth.
    fn scan_nested(&mut self, sel: &ComplexSelector) {
        for (j, comp) in sel.compounds.iter().enumerate() {
            // `compounds[j - 1].combinator` joins compound `j` to its right neighbour.
            if j > 0 && matches!(sel.compounds[j - 1].combinator, Combinator::NextSibling | Combinator::SubsequentSibling) {
                self.sibling_lhs.add_compound(comp);
            }
            comp.simples.iter().for_each(|s| self.scan_simple(s));
        }
        for s in sel.slotted.iter().flat_map(|c| &c.simples).chain(sel.part.iter().flat_map(|p| &p.state)) {
            self.scan_simple(s);
        }
    }

    fn scan_simple(&mut self, s: &SimpleSelector) {
        let (SimpleSelector::Pseudo(p) | SimpleSelector::PostPseudo(p)) = s else { return };
        match p {
            PseudoClass::Not(l) | PseudoClass::Is(l) | PseudoClass::Where(l)
            | PseudoClass::NthChild { of: Some(l), .. } | PseudoClass::NthLastChild { of: Some(l), .. } => {
                l.selectors.iter().for_each(|sel| self.scan_nested(sel));
            }
            PseudoClass::Has(rels) => {
                for r in rels {
                    self.has_inner.add_complex(&r.selector);
                    self.scan_nested(&r.selector);
                }
            }
            PseudoClass::Host(Some(c)) => c.simples.iter().for_each(|s| self.scan_simple(s)),
            _ => {}
        }
    }

    /// The reach of a change `read` tells the key sets apart for: `None` when no selector and
    /// no `attr()` reads it.
    fn reach(&self, read: impl Fn(&DepKeys) -> bool) -> Option<Reach> {
        (self.attr_fn || read(&self.used)).then(|| Reach { siblings: read(&self.sibling_lhs), has: read(&self.has_inner) })
    }

    /// How far `e`'s changes since `snap` reach (`None`: nothing reads them), and whether one
    /// may feed the layout input directly, as the DOM's changed-element list records it.
    pub(crate) fn diff(&self, dom: &Dom, node: NodeId, e: &ElementData, snap: &ElementSnapshot) -> (Option<Reach>, bool) {
        // Pseudo-classes, form control state and untracked baselines read state no key tells.
        if snap.untracked || snap.form_state || snap.pseudo != e.pseudo {
            return (Some(Reach::ALL), true);
        }
        let new_id = e.id();
        let id_changed = snap.id.as_deref() != new_id;
        let classes_changed = snap.classes != e.classes;
        if e.ns != Namespace::Html {
            let attr_changed = snap.attrs.iter().any(|(ns, name, old)| old.as_deref() != e.attr_ns(*ns, name));
            return if id_changed || classes_changed || attr_changed {
                (Some(Reach::ALL), true)
            } else {
                (None, false)
            };
        }
        let own_attr_fn = e.attr("style").map_or(InlineAttrFn::None, inline_attr_fn);
        let mut reach: Option<Reach> = None;
        let mut add = |r: Option<Reach>| reach = match (reach, r) { (Some(a), Some(b)) => Some(a.union(b)), (a, b) => a.or(b) };
        if id_changed {
            add(self.reach(|d| snap.id.as_deref().into_iter().chain(new_id).any(|id| d.reads_id(id))));
            if own_attr_fn.reads("id") {
                add(Some(Reach::SELF));
            }
        }
        if classes_changed {
            let added = e.classes.iter().filter(|c| !snap.classes.contains(c));
            for class in snap.classes.iter().filter(|c| !e.classes.contains(c)).chain(added) {
                add(self.reach(|d| d.has_class(class)));
            }
            if own_attr_fn.reads("class") {
                add(Some(Reach::SELF));
            }
        }
        let mut layout = false;
        for (ns, name, old) in &snap.attrs {
            if old.as_deref() == e.attr_ns(*ns, name) {
                continue;
            }
            layout |= dom.attr_affects_layout_input_on(node, *ns, name);
            let plain = *ns == AttrNamespace::None;
            let lname = lower(name);
            match lname.as_ref() {
                // Read through `snap.id` above.
                "id" if plain => {}
                // Class selectors read the list above; `[class...]` and inline `attr(class)` read the text.
                "class" if plain => {
                    add(self.reach(|d| d.attrs.contains("class")));
                    if own_attr_fn.reads("class") {
                        add(Some(Reach::SELF));
                    }
                }
                // The element's own declarations; `[style*=...]` reads the text.
                "style" if plain => add(Some(self.reach(|d| d.attrs.contains("style")).unwrap_or(Reach::SELF))),
                n if plain && is_style_inert_attr(n) => {
                    add(self.reach(|d| d.attrs.contains(n)).or(own_attr_fn.reads(n).then_some(Reach::SELF)));
                }
                // UA rules, presentational hints and pseudo-classes may read any other attribute.
                _ => add(Some(Reach::ALL)),
            }
        }
        (reach, layout)
    }
}

/// Attribute families no UA rule, presentational hint or pseudo-class reads (`name` is
/// lowercase): a change of one restyles only where an author selector or `attr()` names it.
pub(crate) fn is_style_inert_attr(name: &str) -> bool {
    ["data-", "aria-", "js", "on"].iter().any(|p| name.len() > p.len() && name.starts_with(p))
        || matches!(name, "role" | "tabindex" | "autocomplete" | "autocapitalize" | "autocorrect" | "spellcheck"
            | "enterkeyhint" | "inputmode" | "translate" | "nonce" | "itemprop" | "itemscope" | "itemtype"
            | "itemid" | "itemref" | "elementtiming")
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum InlineAttrFn {
    None,
    Any,
    Named(Vec<String>),
}

impl InlineAttrFn {
    fn reads(&self, name: &str) -> bool {
        match self {
            Self::None => false,
            Self::Any => true,
            Self::Named(names) => names.iter().any(|n| n == name),
        }
    }
}

fn may_have_attr_fn(text: &str) -> bool {
    text.as_bytes().contains(&b'\\') || text.as_bytes().windows(5).any(|w| w.eq_ignore_ascii_case(b"attr("))
}

fn collect_attr_tokens(tokens: &[Token], out: &mut DepKeys) -> bool {
    let mut i = 0;
    while i < tokens.len() {
        if matches!(&tokens[i], Token::Function(f) if f.eq_ignore_ascii_case("attr")) {
            let mut j = i + 1;
            while matches!(tokens.get(j), Some(Token::Whitespace)) {
                j += 1;
            }
            if let Some(Token::Ident(name)) = tokens.get(j) {
                out.attrs.insert(name.to_ascii_lowercase());
            } else {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn inline_attr_fn(text: &str) -> InlineAttrFn {
    if !may_have_attr_fn(text) {
        return InlineAttrFn::None;
    }
    let tokens = tokenize(text);
    let mut keys = DepKeys::default();
    if collect_attr_tokens(&tokens, &mut keys) {
        return InlineAttrFn::Any;
    }
    if keys.attrs.is_empty() {
        InlineAttrFn::None
    } else {
        InlineAttrFn::Named(keys.attrs.into_iter().collect())
    }
}

fn text_reads_attr(text: &str) -> bool {
    may_have_attr_fn(text)
        && tokenize(text).iter().any(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("attr")))
}

fn decls_read_attr(decls: &[Declaration], deps: &mut SelectorDeps) {
    for d in decls {
        if collect_attr_tokens(&d.value, &mut deps.used) {
            deps.attr_fn = true;
        }
        if d.value.is_empty() && d.raw.as_deref().is_some_and(text_reads_attr) {
            deps.attr_fn = true;
        }
    }
}

fn rules_read_attr(rules: &[CssRule], deps: &mut SelectorDeps) {
    for r in rules {
        match r {
            CssRule::Style(s) => decls_read_attr(&s.declarations, deps),
            CssRule::Keyframes(k) => k.keyframes.iter().for_each(|f| decls_read_attr(&f.declarations, deps)),
            CssRule::Media(m) => rules_read_attr(&m.rules, deps),
            CssRule::Supports(s) => rules_read_attr(&s.rules, deps),
            CssRule::Container(c) => {
                // An unnamed `@container style(...)` rule stores its query in `style` (empty `condition`),
                // which can read parent attributes via `attr()`.
                if c.name.is_none() && matches!(&c.condition, Condition::And(v) if v.is_empty()) {
                    deps.attr_fn = true;
                }
                rules_read_attr(&c.rules, deps);
            }
            CssRule::LayerBlock(l) => rules_read_attr(&l.rules, deps),
            CssRule::Scope(sc) => rules_read_attr(&sc.rules, deps),
            _ => {}
        }
    }
}

/// Scans declarations of the document's, adopted, and shadow-tree sheets for `attr()` and
/// `@container style(...)` queries.
fn sheets_read_attr(sheets: &Sheets, shadow: &DocumentShadow, deps: &mut SelectorDeps) {
    fn slot(sheets: &Sheets, idx: usize, deps: &mut SelectorDeps) {
        let s = &sheets.slots[idx];
        s.imports.iter().for_each(|&i| slot(sheets, i, deps));
        if let Some(sh) = s.sheet.as_ref() {
            rules_read_attr(&sh.rules, deps);
        }
    }
    sheets.roots.iter().for_each(|&r| slot(sheets, r, deps));
    for &(_, id) in &shadow.document_adopted {
        if let Some(sh) = shadow.sheets.get(&id) {
            rules_read_attr(&sh.parsed.rules, deps);
        }
    }
    for adopted in shadow.shadow_adopted.values() {
        for &(_, id) in adopted {
            if let Some(sh) = shadow.sheets.get(&id) {
                rules_read_attr(&sh.parsed.rules, deps);
            }
        }
    }
    if shadow.shadow_style_sources.values().flatten().any(|t| text_reads_attr(t)) {
        deps.attr_fn = true;
    }
}

/// The queued elements a restyle must look at after diffing their snapshots.
#[derive(Default, Debug)]
pub(crate) struct SnapshotChanges {
    /// Elements with a change a selector, hint or `attr()` reads, and how far each reaches.
    pub mutated: Vec<(NodeId, Reach)>,
    /// Elements whose change only the layout input may read.
    pub layout_only: Vec<NodeId>,
    /// The elements whose change may feed the layout input directly.
    pub layout_input: HashSet<NodeId>,
}

impl SnapshotChanges {
    /// Every element whose layout input the restyle must check.
    pub(crate) fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.mutated.iter().map(|&(n, _)| n).chain(self.layout_only.iter().copied())
    }

    /// Adds the parents of structural or text edits, which reach everything.
    pub(crate) fn add_structural(&mut self, parents: Vec<NodeId>) {
        for p in parents {
            match self.mutated.iter_mut().find(|(n, _)| *n == p) {
                Some(entry) => entry.1 = Reach::ALL,
                None => self.mutated.push((p, Reach::ALL)),
            }
        }
    }
}

/// Appends the items `list` does not hold yet, in order: O(list + items).
pub(crate) fn push_unique(list: &mut Vec<NodeId>, items: impl IntoIterator<Item = NodeId>) {
    let mut seen: HashSet<NodeId> = list.iter().copied().collect();
    list.extend(items.into_iter().filter(|&n| seen.insert(n)));
}

/// False when the pending snapshots are too many to diff: past `SNAPSHOT_DIFF_MAX`, held for
/// over half the arena's nodes, a full restyle costs less.
pub(crate) fn snapshots_worth_diffing(dom: &Dom) -> bool {
    let held = dom.element_snapshot_count();
    held <= SNAPSHOT_DIFF_MAX || held * 2 <= dom.node_count()
}

/// The arena's elements, counted up to `limit` (the slots with a tag atom).
fn elements_up_to(dom: &Dom, limit: usize) -> usize {
    let slots = (1..dom.slot_count()).filter_map(|i| u32::try_from(i).ok().and_then(NonZeroU32::new).map(NodeId));
    slots.filter(|&n| !dom.tag_atom(n).is_none()).take(limit).count()
}

/// True when `relevant` changed elements are more than the ratio of the arena's elements.
pub(crate) fn past_full_restyle_ratio(dom: &Dom, relevant: usize) -> bool {
    if relevant < SNAPSHOT_RATIO_MIN_NODES {
        return false;
    }
    let limit = (relevant * SNAPSHOT_FULL_RESTYLE_RATIO_DEN).div_ceil(SNAPSHOT_FULL_RESTYLE_RATIO_NUM);
    elements_up_to(dom, limit) * SNAPSHOT_FULL_RESTYLE_RATIO_NUM < relevant * SNAPSHOT_FULL_RESTYLE_RATIO_DEN
}

/// Diffs the queued elements `nodes` against their snapshots, taking every pending snapshot:
/// the elements with a change something reads, how far each reaches, and those whose change
/// may feed the layout input. An element without a snapshot counts as changed in every way
/// (`layout_input` says whether its change touched the layout input). `None` when only a
/// full restyle is exact or cheaper: the DOM changed since its last reconciliation (its
/// snapshots stay for the next one), too many snapshots ([`snapshots_worth_diffing`]), or
/// more relevant elements than the ratio of the arena's ([`past_full_restyle_ratio`]).
pub(crate) fn snapshot_changes(host: &mut WebHost, nodes: Vec<NodeId>, layout_input: &[NodeId]) -> Option<SnapshotChanges> {
    let mut out = SnapshotChanges::default();
    if nodes.is_empty() {
        return Some(out);
    }
    if host.page.generation != Some(host.page.dom.generation()) {
        return None;
    }
    if !snapshots_worth_diffing(&host.page.dom) {
        host.page.dom.clear_element_snapshots();
        return None;
    }
    let snaps = host.page.dom.take_element_snapshots();
    let inv = host.paint_cache.attr_invalidator.get_or_insert_with(|| AttrInvalidator::build(&host.page.sheets, &host.shadow));
    let dom = &host.page.dom;
    let doc = host.page.doc;
    let by_node: HashMap<NodeId, &ElementSnapshot> = snaps.iter().map(|s| (s.node, s)).collect();
    let listed: HashSet<NodeId> = layout_input.iter().copied().collect();
    let mut seen = HashSet::with_capacity(nodes.len());
    for n in nodes {
        if !seen.insert(n) {
            continue;
        }
        let comp_root = dom.composed_root(n);
        if comp_root != doc {
            if matches!(dom.node(comp_root).map(|r| &r.data), Some(NodeData::Document { .. })) {
                return None;
            }
            continue;
        }
        let (reach, layout) = match (by_node.get(&n), dom.element_data(n)) {
            (Some(snap), Some(e)) => inv.deps.diff(dom, n, e, snap),
            _ => (Some(Reach::ALL), listed.contains(&n)),
        };
        if layout {
            out.layout_input.insert(n);
        }
        match reach {
            Some(r) => out.mutated.push((n, r)),
            None if layout => out.layout_only.push(n),
            None => {}
        }
    }
    (!past_full_restyle_ratio(dom, out.mutated.len())).then_some(out)
}

/// Queues `n` with `reach`, or widens the reach it was queued with (a node is processed at
/// most once per reach it gains). Returns whether it was queued.
fn enqueue(queued: &mut HashMap<NodeId, Reach>, queue: &mut Vec<(NodeId, Reach)>, n: NodeId, reach: Reach) -> bool {
    match queued.get_mut(&n) {
        None => {
            queued.insert(n, reach);
            queue.push((n, reach));
            true
        }
        Some(old) if old.union(reach) != *old => {
            *old = old.union(reach);
            queue.push((n, *old));
            true
        }
        Some(_) => false,
    }
}

impl AttrInvalidator {
    /// The restyle roots for the elements in `mutated`: each one, plus the siblings a sibling
    /// rule can reach, plus outer `:has(...)` anchors and `<form>`/`<fieldset>` ancestors when
    /// `:valid`/`:invalid` rules exist, deduplicated and without roots inside another root.
    /// Detached elements are dropped. `None` when only a full restyle is sound.
    #[cfg(test)]
    pub(crate) fn expand_roots(&self, dom: &Dom, doc: NodeId, mutated: &[NodeId]) -> Option<Vec<NodeId>> {
        let all: Vec<(NodeId, Reach)> = mutated.iter().map(|&n| (n, Reach::ALL)).collect();
        self.expand_reach(dom, doc, &all)
    }

    /// [`Self::expand_roots`] with each element's [`Reach`]: an element walks its siblings and
    /// its `:has()` anchors only when its change can reach them. The siblings and anchors found
    /// reach everything, as a sibling's or an anchor's new match can reach further.
    pub(crate) fn expand_reach(&self, dom: &Dom, doc: NodeId, mutated: &[(NodeId, Reach)]) -> Option<Vec<NodeId>> {
        if self.has_nonlocal_selectors {
            return None;
        }
        let mut queued: HashMap<NodeId, Reach> = HashMap::new();
        let mut queue: Vec<(NodeId, Reach)> = Vec::new();
        for &(n, reach) in mutated {
            let root = dom.subtree_root(n);
            let is_doc_or_shadow = matches!(
                dom.node(n).map(|r| &r.data),
                Some(NodeData::Document { .. } | NodeData::ShadowRoot { .. })
            );
            if root != doc {
                let other_document = matches!(dom.node(root).map(|r| &r.data), Some(NodeData::Document { .. }));
                if dom.shadow_host(root).is_some() || other_document {
                    return None;
                }
                continue;
            }
            if is_doc_or_shadow {
                return None;
            }
            if dom.element_data(n).is_none() {
                continue;
            }
            if self.shadow_has_selector {
                return None;
            }
            enqueue(&mut queued, &mut queue, n, reach);
        }
        let mut roots: Vec<NodeId> = Vec::new();
        let mut scanned_subseq: HashSet<NodeId> = HashSet::new();
        let matches = |keys: &super::KeySet, n: NodeId| dom.element_data(n).is_some_and(|e| keys.matches(e));
        while let Some((n, reach)) = queue.pop() {
            if queued.len() > MAX_PATCH_SUBTREE_NODES {
                return None;
            }
            roots.push(n);
            if reach.siblings && !self.next_sibling_target_keys.is_empty() {
                if let Some(sib) = next_element_sibling(dom, n).filter(|&s| matches(&self.next_sibling_target_keys, s)) {
                    if enqueue(&mut queued, &mut queue, sib, Reach::ALL) && queued.len() > MAX_PATCH_SUBTREE_NODES {
                        return None;
                    }
                }
            }
            if reach.siblings && !self.subseq_sibling_target_keys.is_empty() {
                let mut at = next_element_sibling(dom, n);
                while let Some(sib) = at {
                    if !scanned_subseq.insert(sib) {
                        break;
                    }
                    if matches(&self.subseq_sibling_target_keys, sib)
                        && enqueue(&mut queued, &mut queue, sib, Reach::ALL)
                        && queued.len() > MAX_PATCH_SUBTREE_NODES
                    {
                        return None;
                    }
                    at = next_element_sibling(dom, sib);
                }
            }
            if !reach.has {
                continue;
            }
            if self.has_valid_invalid {
                for anc in dom.ancestors(n) {
                    if dom.element_data(anc).is_some_and(|e| e.is_html("form") || e.is_html("fieldset")) {
                        enqueue(&mut queued, &mut queue, anc, Reach::ALL);
                    }
                }
            }
            if !self.has_parent_keys.is_empty() {
                if let Some(parent) = dom.parent(n).filter(|&p| matches(&self.has_parent_keys, p)) {
                    enqueue(&mut queued, &mut queue, parent, Reach::ALL);
                }
            }
            if !self.has_ancestor_keys.is_empty() {
                for anc in dom.ancestors(n).filter(|&a| matches(&self.has_ancestor_keys, a)) {
                    enqueue(&mut queued, &mut queue, anc, Reach::ALL);
                }
            }
            if !self.has_prev_sibling_keys.is_empty() {
                for anc in std::iter::once(n).chain(dom.ancestors(n)) {
                    let mut prev = prev_element_sibling(dom, anc);
                    while let Some(ps) = prev {
                        if matches(&self.has_prev_sibling_keys, ps) {
                            enqueue(&mut queued, &mut queue, ps, Reach::ALL);
                        }
                        prev = prev_element_sibling(dom, ps);
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        roots.retain(|&r| seen.insert(r));
        roots.retain(|&r| !dom.ancestors(r).any(|a| seen.contains(&a)));
        Some(roots)
    }
}
