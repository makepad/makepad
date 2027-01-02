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
//! Attributes in metadata families and custom attributes on ordinary HTML containers
//! restyle only where an author selector or `attr()` reads them. Other elements can take
//! tag-specific hints, control state or direct layout inputs even from unstyled attributes.
//!
//! Cost: O(changed classes + changed attributes) hash lookups per element, O(snapshots) to
//! index them; [`SelectorDeps::build`] scans every selector once per style engine.
#![forbid(unsafe_code)]

use super::{any_shadow_selector, direction_boundary, each_selector, next_element_sibling, prev_element_sibling,
    AttrInvalidator, DirectionBoundary};
use crate::js_host::WebHost;
use crate::relayout_local::flat_ancestors;
use crate::shadow_js::DocumentShadow;
use crate::tree_build::Sheets;
use makepad_web_css::selector::{Combinator, Compound, PseudoClass, SimpleSelector};
use makepad_web_css::tokenizer::tokenize;
use makepad_web_css::{ComplexSelector, CssRule, Declaration, Token};
use makepad_web_dom::{AttrNamespace, Dom, ElementData, ElementSnapshot, Namespace, NodeData, NodeId};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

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
    /// Unkeyable `:has(...)` selectors whose relative selector reads this change.
    pub unkeyed_has: bool,
    /// A selector whose reach we cannot bound can read this change.
    pub nonlocal: bool,
}

impl Reach {
    pub(crate) const SELF: Self = Self { siblings: false, has: false, unkeyed_has: false, nonlocal: false };
    pub(crate) const ALL: Self = Self { siblings: true, has: true, unkeyed_has: true, nonlocal: true };
    /// Propagated to siblings and keyed `:has()` anchors whose own DOM state did not mutate.
    const CASCADE: Self = Self { siblings: true, has: true, ..Self::SELF };

    fn union(self, other: Self) -> Self {
        Self {
            siblings: self.siblings || other.siblings,
            has: self.has || other.has,
            unkeyed_has: self.unkeyed_has || other.unkeyed_has,
            nonlocal: self.nonlocal || other.nonlocal,
        }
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
    /// `:state()`, which reads an element's custom state set.
    pub states: bool,
}

impl DepKeys {
    /// Repeated selectors usually already have the spelling stored in the set.
    fn add_name(keys: &mut HashSet<String>, name: &str) {
        if !keys.contains(name) { keys.insert(name.to_ascii_lowercase()); }
    }

    fn add_simple(&mut self, s: &SimpleSelector) {
        match s {
            SimpleSelector::Id(id) => Self::add_name(&mut self.ids, id),
            SimpleSelector::Class(c) => Self::add_name(&mut self.classes, c),
            SimpleSelector::Attr { name, .. } => Self::add_name(&mut self.attrs, name),
            SimpleSelector::Pseudo(p) | SimpleSelector::PostPseudo(p) => match p {
                PseudoClass::Target => self.target = true,
                PseudoClass::CustomState(_) => self.states = true,
                PseudoClass::Not(l) | PseudoClass::Is(l) | PseudoClass::Where(l)
                | PseudoClass::NthChild { of: Some(l), .. } | PseudoClass::NthLastChild { of: Some(l), .. } => {
                    l.selectors.iter().for_each(|sel| self.add_complex(sel));
                }
                PseudoClass::Has(rels) => rels.iter().for_each(|r| self.add_complex(&r.selector)),
                PseudoClass::Host(Some(c)) | PseudoClass::HostContext(c) => self.add_compound(c),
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
    /// Keys read by unbounded selectors and scope preludes.
    pub nonlocal: DepKeys,
    /// A radio group or a form's first submit button can span disjoint subtrees.
    pub(super) form_peers: bool,
    /// Apart from the form attributes checked below, all nonlocal selectors
    /// test attributes explicitly, without scope or namespace dependencies.
    pub(super) nonlocal_attr_keys_complete: bool,
    /// What the compounds left of a `+`/`~` mention: a change of anything else on an element
    /// cannot change which of its siblings match.
    pub sibling_lhs: DepKeys,
    /// What `:has()` arguments mention: a change of anything else cannot change which of the
    /// element's ancestors (or their earlier siblings) match a `:has()`.
    pub has_inner: DepKeys,
    /// True when at least one safe `:has(...)` has an unkeyable anchor.
    pub has_unkeyed_has: bool,
    /// Keys mentioned inside unkeyable `:has(...)` relative selectors.
    pub unkeyed_has_inner: DepKeys,
    /// An unkeyed `:has()` argument can read state or a namespace binding.
    pub unkeyed_has_implicit: bool,
    /// An `attr()` dependency whose name is unknown, including registered initial values.
    pub attr_fn: bool,
    descendants: DescendantTargets,
}

/// Keys used exclusively on ancestors can invalidate the selector subjects directly.
/// One use on the subject, inside a selector list, or across a sibling hop disqualifies
/// that key. The regular subtree path then also covers inheritance and structural edits.
#[derive(Default, Debug)]
struct DescendantTargets {
    classes: HashMap<String, super::KeySet>,
    attrs: HashMap<String, super::KeySet>,
    other: DepKeys,
}

impl DescendantTargets {
    fn scan(&mut self, sel: &ComplexSelector) {
        let Some((subject, ancestors)) = sel.compounds.split_first() else { return };
        if sel.part.is_some() || sel.slotted.is_some() || sel.compounds.iter().any(|c|
            matches!(c.combinator, Combinator::NextSibling | Combinator::SubsequentSibling))
        {
            self.other.add_complex(sel);
            return;
        }
        self.other.add_compound(subject);
        for simple in ancestors.iter().flat_map(|c| &c.simples) {
            let (by_name, name) = match simple {
                SimpleSelector::Class(c) => (&mut self.classes, c),
                SimpleSelector::Attr { name, .. } => (&mut self.attrs, name),
                _ => { self.other.add_simple(simple); continue; }
            };
            let targets = match by_name.get_mut(name.as_str()) {
                Some(targets) => targets,
                None => by_name.entry(name.to_ascii_lowercase()).or_default(),
            };
            targets.insert_compound(subject);
        }
    }

    fn for_change(&self, e: &ElementData, snap: &ElementSnapshot) -> Option<Vec<&super::KeySet>> {
        if snap.id.as_deref() != e.id() || snap.custom_states || e.attr("style").is_some() {
            return None;
        }
        let mut keys = Vec::new();
        let added = e.classes.iter().filter(|c| !snap.classes.contains(c));
        for c in snap.classes.iter().filter(|c| !e.classes.contains(c)).chain(added) {
            if self.other.has_class(c) { return None; }
            if let Some(targets) = self.classes.get(lower(c).as_ref()) { keys.push(targets); }
        }
        for (ns, name, _) in &snap.attrs {
            if *ns != AttrNamespace::None { return None; }
            let name = lower(name);
            if name == "class" {
                if self.other.attrs.contains("class") || self.attrs.contains_key("class") { return None; }
                continue;
            }
            if !is_style_inert_attr(e, &name) || self.other.attrs.contains(name.as_ref()) { return None; }
            if let Some(targets) = self.attrs.get(name.as_ref()) { keys.push(targets); }
        }
        (!keys.is_empty() && !keys.iter().any(|k| k.match_all)).then_some(keys)
    }
}

impl SelectorDeps {
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let deps = RefCell::new(Self::default());
        each_selector(sheets, shadow, &mut |sel| deps.borrow_mut().scan(sel), &mut |rule| {
            if let CssRule::Scope(sc) = rule {
                for sel in sc.start.iter().chain(&sc.end).flat_map(|l| &l.selectors) {
                    let mut deps = deps.borrow_mut();
                    deps.scan(sel);
                    deps.nonlocal.add_complex(sel);
                }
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
        self.descendants.scan(sel);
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
            PseudoClass::Indeterminate | PseudoClass::Default => self.form_peers = true,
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
            PseudoClass::Host(Some(c)) | PseudoClass::HostContext(c) => c.simples.iter().for_each(|s| self.scan_simple(s)),
            _ => {}
        }
    }

    /// The reach of a change `read` tells the key sets apart for: `None` when no selector and
    /// no `attr()` reads it.
    fn reach(&self, read: impl Fn(&DepKeys) -> bool) -> Option<Reach> {
        (self.attr_fn || read(&self.used)).then(|| Reach {
            nonlocal: read(&self.nonlocal),
            siblings: read(&self.sibling_lhs),
            has: read(&self.has_inner),
            unkeyed_has: self.has_unkeyed_has && read(&self.unkeyed_has_inner),
        })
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
            if self.form_peers && e.is_html("form") { add(Some(Reach::ALL)); }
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
        if snap.custom_states {
            add(self.reach(|d| d.states));
        }
        let mut layout = false;
        for (ns, name, old) in &snap.attrs {
            if old.as_deref() == e.attr_ns(*ns, name) {
                continue;
            }
            let plain = *ns == AttrNamespace::None;
            let lname = lower(name);
            let author_only = plain && !lname.contains(':') && is_style_inert_attr(e, &lname);
            layout |= !author_only && dom.attr_affects_layout_input_on(node, *ns, name);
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
                n if author_only => {
                    add(self.reach(|d| d.attrs.contains(n)).or(own_attr_fn.reads(n).then_some(Reach::SELF)));
                }
                // Preserve UA, hint, sibling and keyed-anchor processing. Keep
                // qualified names and namespace bindings for [prefix|attr].
                _ => add(Some(Reach {
                    nonlocal: !self.nonlocal_attr_keys_complete || !plain || lname.contains(':')
                        || self.form_peers && (e.is_html("input") || e.is_html("button"))
                            && matches!(lname.as_ref(), "form" | "type" | "checked" | "name")
                        || self.nonlocal.attrs.contains(lname.as_ref()),
                    unkeyed_has: !self.has_unkeyed_has || self.unkeyed_has_implicit
                        || self.unkeyed_has_inner.attrs.contains(lname.as_ref()),
                    ..Reach::ALL
                })),
            }
        }
        (reach, layout)
    }
}

/// Lowercase, unqualified attributes with no UA, hint, pseudo or direct box input.
pub(crate) fn is_style_inert_attr(e: &ElementData, name: &str) -> bool {
    ["data-", "aria-", "js", "on"].iter().any(|p| name.len() > p.len() && name.starts_with(p))
        || matches!(name, "role" | "autocomplete" | "autocapitalize" | "autocorrect" | "spellcheck"
            | "enterkeyhint" | "inputmode" | "translate" | "nonce" | "itemprop" | "itemscope" | "itemtype"
            | "itemid" | "itemref" | "elementtiming")
        || e.ns == Namespace::Html && !e.form_associated
            && matches!(e.tag.as_str(), "html" | "body" | "div" | "span" | "main" | "section"
                | "aside" | "article" | "nav" | "header" | "footer")
            && !matches!(name, "class" | "id" | "style" | "lang" | "dir" | "contenteditable" | "hidden"
                | "inert" | "title" | "tabindex" | "autofocus" | "popover" | "open" | "draggable"
                | "part" | "exportparts" | "slot" | "name" | "is" | "xmlns" | "disabled"
                | "bgcolor" | "background" | "align" | "valign" | "marginwidth" | "marginheight"
                | "text" | "link" | "alink" | "vlink" | "width" | "height" | "border" | "clear"
                | "rules" | "overflow" | "reversed" | "size" | "sizes" | "src" | "srcset" | "type")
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

fn collect_attr_tokens(tokens: &[Token], mut read: impl FnMut(String)) -> bool {
    let mut i = 0;
    while i < tokens.len() {
        if matches!(&tokens[i], Token::Function(f) if f.eq_ignore_ascii_case("attr")) {
            let mut j = i + 1;
            while matches!(tokens.get(j), Some(Token::Whitespace)) {
                j += 1;
            }
            if let Some(Token::Ident(name)) = tokens.get(j) {
                read(name.to_ascii_lowercase());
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
    let mut names = HashSet::new();
    if collect_attr_tokens(&tokens, |name| { names.insert(name); }) {
        return InlineAttrFn::Any;
    }
    if names.is_empty() {
        InlineAttrFn::None
    } else {
        InlineAttrFn::Named(names.into_iter().collect())
    }
}

fn text_reads_attr(text: &str) -> bool {
    may_have_attr_fn(text)
        && tokenize(text).iter().any(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("attr")))
}

fn decls_read_attr(decls: &[Declaration], deps: &mut SelectorDeps) {
    for d in decls {
        // attr() reads the element itself, including in its generated content,
        // even if every selector mentions this key only on an ancestor.
        if collect_attr_tokens(&d.value, |name| {
            deps.used.attrs.insert(name.clone());
            deps.descendants.other.attrs.insert(name);
        }) {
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
                // A `style()` query can read parent attributes via `attr()`.
                if c.reads_parent_style() {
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
        if let Some(sh) = shadow.active_sheet(id) {
            rules_read_attr(&sh.parsed.rules, deps);
        }
    }
    for adopted in shadow.shadow_adopted.values() {
        for &(_, id) in adopted {
            if let Some(sh) = shadow.active_sheet(id) {
                rules_read_attr(&sh.parsed.rules, deps);
            }
        }
    }
    for (root, texts) in shadow.shadow_style_sources.values().flatten() {
        // A tree with a link or import uses the expanded sheets in place of its style texts.
        if let Some(sheets) = shadow.linked_sheets.get(root) {
            for sheet in sheets { rules_read_attr(&sheet.rules, deps); }
        } else if texts.iter().any(|t| text_reads_attr(t)) {
            deps.attr_fn = true;
        }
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
    /// Those of them that changed in their form control state alone.
    pub control_state: HashSet<NodeId>,
}

impl SnapshotChanges {
    /// Every element whose layout input the restyle must check.
    pub(crate) fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.mutated.iter().map(|&(n, _)| n).chain(self.layout_only.iter().copied())
    }

    /// Text can change :dir() in a sibling branch. The UA sheet reads
    /// it on [dir] and bdi even when no author selector mentions it.
    fn add_direction_ancestor(&mut self, dom: &Dom, node: NodeId) {
        for n in dom.ancestors(node) {
            let Some(e) = dom.element_data(n) else { break };
            match direction_boundary(e) {
                DirectionBoundary::Automatic => {
                    self.mutated.push((n, Reach::CASCADE));
                    break;
                }
                DirectionBoundary::Isolated => break,
                DirectionBoundary::Inherited => {}
            }
        }
    }

    /// A structural edit restyles its parent, including any anchor inside that subtree.
    pub(crate) fn add_structural(&mut self, dom: &Dom, inv: &AttrInvalidator, parents: &[NodeId]) {
        for &p in parents {
            let reach = Reach { unkeyed_has: inv.unkeyed_has_above(dom, p, None), ..Reach::ALL };
            // expand_reach unions this with any attribute change at p.
            self.mutated.push((p, reach));
            if dom.element_data(p).is_some_and(|e| matches!(direction_boundary(e), DirectionBoundary::Inherited)) {
                self.add_direction_ancestor(dom, p);
            }
        }
    }
}

/// False when the pending snapshots are too many to diff: past `SNAPSHOT_DIFF_MAX`, held for
/// over half the arena's nodes, a full restyle costs less.
pub(crate) fn snapshots_worth_diffing(dom: &Dom) -> bool {
    let held = dom.element_snapshot_count();
    held <= SNAPSHOT_DIFF_MAX || held * 2 <= dom.node_count()
}

/// Diffs the queued elements `nodes` against their snapshots, taking every pending snapshot of the document:
/// the elements with a change something reads, how far each reaches, and those whose change
/// may feed the layout input. An element without a snapshot counts as changed in every way
/// (`layout_input` says whether its change touched the layout input). `None` when only a
/// full restyle is exact or cheaper: the DOM changed since its last reconciliation (its
/// snapshots stay for the next one), too many snapshots ([`snapshots_worth_diffing`]), or
/// more CSS-relevant changes than the incremental restyle budget.
pub(crate) fn snapshot_changes(host: &mut WebHost, nodes: Vec<NodeId>, layout_input: &[NodeId]) -> Option<SnapshotChanges> {
    let mut out = SnapshotChanges::default();
    if nodes.is_empty() {
        return Some(out);
    }
    if host.page.generation != Some(host.page.dom.generation()) {
        return None;
    }
    if !snapshots_worth_diffing(&host.page.dom) {
        host.drop_element_snapshots();
        return None;
    }
    let snaps = if host.frames.by_iframe.is_empty() {
        host.page.dom.take_element_snapshots()
    } else {
        host.page.dom.take_element_snapshots_of(host.page.doc)
    };
    let inv = host.paint_cache.attr_invalidator.get_or_insert_with(|| AttrInvalidator::build(&host.page.sheets, &host.shadow));
    // Both @property and script registrations can supply an attr() through var().
    inv.deps.attr_fn |= host.engine.registry().has_attr_fn();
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
            (Some(snap), Some(e)) => {
                // A new or removed boundary changes which branch's text
                // determines the enclosing automatic direction.
                if snap.untracked || snap.attrs.iter().any(|(ns, key, old)|
                    *ns == AttrNamespace::None && key == "dir" && old.as_deref() != e.attr("dir"))
                {
                    out.add_direction_ancestor(dom, n);
                }
                if snap.form_state && !snap.untracked && snap.attrs.is_empty() { out.control_state.insert(n); }
                let (mut reach, layout) = inv.deps.diff(dom, n, e, snap);
                if let Some(r) = &mut reach {
                    if r.unkeyed_has && inv.has_unkeyed_has && !snap.untracked {
                        r.unkeyed_has = inv.unkeyed_has_above(dom, n, Some(snap));
                    }
                }
                (reach, layout)
            }
            _ => {
                out.add_direction_ancestor(dom, n);
                (Some(Reach::ALL), listed.contains(&n))
            }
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
    let budget = crate::style_patch::patch_budget(&host.styles);
    if let &[(root, Reach::SELF)] = out.mutated.as_slice() {
        if !inv.deps.attr_fn && out.layout_input.is_empty() && !dom.has_dirty_descendants(root)
            && dom.quirks_mode(doc) != makepad_web_dom::QuirksMode::Quirks
            && host.shadow.shadow_engines.values().next().is_none()
        {
            if let Some(keys) = dom.element_data(root).and_then(|e| inv.deps.descendants.for_change(e, by_node[&root])) {
                let targets: Vec<_> = dom.descendants(root).filter(|&n|
                    dom.element_data(n).is_some_and(|e| keys.iter().any(|k| k.matches(e))))
                    .take(budget + 1).map(|n| (n, Reach::SELF)).collect();
                if targets.len() <= budget {
                    out.mutated = targets;
                    host.page.dom.clear_dirty_bits(root);
                }
            }
        }
    }
    (out.mutated.len() <= budget).then_some(out)
}

/// Queues `n` with `reach`, or widens the reach it was queued with (a node is processed at
/// most once per reach it gains).
fn enqueue(queued: &mut HashMap<NodeId, Reach>, queue: &mut Vec<(NodeId, Reach)>, n: NodeId, reach: Reach) {
    match queued.get_mut(&n) {
        None => {
            queued.insert(n, reach);
            queue.push((n, reach));
        }
        Some(old) if old.union(reach) != *old => {
            *old = old.union(reach);
            queue.push((n, *old));
        }
        Some(_) => {}
    }
}

impl AttrInvalidator {
    /// With only child/descendant hops after the first child, an anchor strictly
    /// above the edit requires that child on the path from the edit to the root.
    fn unkeyed_has_above(&self, dom: &Dom, node: NodeId, snap: Option<&ElementSnapshot>) -> bool {
        let keys = &self.unkeyed_has_children;
        if !self.has_unkeyed_has { return false; }
        if keys.match_all || ((!keys.classes.is_empty() || !keys.ids.is_empty())
            && dom.quirks_mode(dom.composed_root(node)) == makepad_web_dom::QuirksMode::Quirks)
        {
            return true;
        }
        // A removed key is absent from the live tree. Its own snapshot still
        // invalidates its former anchor, including in a batch with tree edits.
        snap.is_some_and(|old| {
            old.id.as_deref().is_some_and(|id| keys.ids.contains(id))
                || old.classes.iter().any(|c| keys.classes.contains(c.as_str()))
                || old.attrs.iter().any(|(_, name, value)| value.as_ref().is_some_and(|v|
                    keys.attrs.iter().any(|key| key.matches(name, v))))
        }) || std::iter::once(node).chain(dom.ancestors(node))
            .any(|n| dom.element_data(n).is_some_and(|e| keys.matches(e)))
    }

    /// The restyle roots for the elements in `mutated`: each one, plus the siblings a sibling
    /// rule can reach, plus outer `:has(...)` anchors and `<form>`/`<fieldset>` ancestors when
    /// `:valid`/`:invalid` rules exist, deduplicated and without roots inside another root.
    /// Siblings and ancestors are those in the element's own tree, as its selectors see them.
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
        if self.has_nonlocal_selectors && mutated.iter().any(|&(_, r)| r.nonlocal) {
            return None;
        }
        let mut queued: HashMap<NodeId, Reach> = HashMap::new();
        let mut queue: Vec<(NodeId, Reach)> = Vec::new();
        for &(n, reach) in mutated {
            let root = dom.composed_root(n);
            if root != doc {
                if matches!(dom.node(root).map(|r| &r.data), Some(NodeData::Document { .. })) {
                    return None;
                }
                continue;
            }
            if matches!(dom.node(n).map(|r| &r.data), Some(NodeData::Document { .. } | NodeData::ShadowRoot { .. })) {
                return None;
            }
            if dom.element_data(n).is_none() {
                continue;
            }
            enqueue(&mut queued, &mut queue, n, reach);
            if self.has_unkeyed_has && reach.unkeyed_has {
                let keys = &self.unkeyed_has_children;
                if keys.match_all || dom.subtree_root(n) != doc
                    || dom.quirks_mode(doc) == makepad_web_dom::QuirksMode::Quirks
                {
                    return None;
                }
                // Each branch starts with a keyed child, then stays below it.
                // The highest candidate anchor covers the others and their
                // siblings. Include n for a key removed since the snapshot.
                let child = dom.ancestors(n).filter(|&a| dom.element_data(a).is_some_and(|e| keys.matches(e)))
                    .last().unwrap_or(n);
                let anchor = dom.parent(child).filter(|&a| dom.element_data(a).is_some())?;
                enqueue(&mut queued, &mut queue, anchor, Reach::CASCADE);
            }
        }
        let mut roots: Vec<NodeId> = Vec::new();
        let mut scanned_subseq: HashSet<NodeId> = HashSet::new();
        let mut scanned_prev = HashSet::new();
        let matches = |keys: &super::KeySet, n: NodeId| dom.element_data(n).is_some_and(|e| keys.matches(e));
        while let Some((n, reach)) = queue.pop() {
            roots.push(n);
            if reach.siblings && !self.next_sibling_target_keys.is_empty() {
                if let Some(sib) = next_element_sibling(dom, n).filter(|&s| matches(&self.next_sibling_target_keys, s)) {
                    enqueue(&mut queued, &mut queue, sib, Reach::CASCADE);
                }
            }
            if reach.siblings && !self.subseq_sibling_target_keys.is_empty() {
                let mut at = next_element_sibling(dom, n);
                while let Some(sib) = at {
                    if !scanned_subseq.insert(sib) {
                        break;
                    }
                    if matches(&self.subseq_sibling_target_keys, sib) {
                        enqueue(&mut queued, &mut queue, sib, Reach::CASCADE);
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
                        enqueue(&mut queued, &mut queue, anc, Reach::CASCADE);
                    }
                }
            }
            if !self.has_parent_keys.is_empty() {
                if let Some(parent) = dom.parent(n).filter(|&p| matches(&self.has_parent_keys, p)) {
                    enqueue(&mut queued, &mut queue, parent, Reach::CASCADE);
                }
            }
            if !self.has_ancestor_keys.is_empty() {
                for anc in dom.ancestors(n).filter(|&a| matches(&self.has_ancestor_keys, a)) {
                    enqueue(&mut queued, &mut queue, anc, Reach::CASCADE);
                }
            }
            if !self.has_prev_sibling_keys.is_empty() {
                for anc in std::iter::once(n).chain(dom.ancestors(n)) {
                    let mut prev = prev_element_sibling(dom, anc);
                    while let Some(ps) = prev {
                        // All triggers use the same union of anchor keys. Each
                        // prefix, like each ~ suffix, needs just one scan.
                        if !scanned_prev.insert(ps) { break; }
                        if matches(&self.has_prev_sibling_keys, ps) {
                            enqueue(&mut queued, &mut queue, ps, Reach::CASCADE);
                        }
                        prev = prev_element_sibling(dom, ps);
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        roots.retain(|&r| seen.insert(r));
        // What a root holds in the flat tree restyles with it.
        roots.retain(|&r| !flat_ancestors(dom, r).any(|a| seen.contains(&a)));
        Some(roots)
    }
}

#[test]
fn dependency_names_fold_ascii_but_target_keys_keep_their_case() {
    let list = makepad_web_css::parse_selector_str(
        ".ÉRow[DATA-X] #Item, .Érow[data-x] #item, .érow[data-x] .Cell"
    ).unwrap();
    let mut deps = SelectorDeps::default();
    for selector in &list.selectors { deps.scan(selector); }
    assert_eq!(deps.used.attrs, HashSet::from(["data-x".to_owned()]));
    assert_eq!(deps.used.ids, HashSet::from(["item".into()]));
    assert_eq!(deps.descendants.classes["Érow"].ids, HashSet::from(["Item".into(), "item".into()]));
    assert_eq!(deps.descendants.classes["érow"].classes, HashSet::from(["Cell".into()]));
    assert_eq!(deps.descendants.attrs["data-x"].ids.len(), 2);
}
