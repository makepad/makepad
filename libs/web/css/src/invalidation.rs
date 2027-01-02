#![forbid(unsafe_code)]
//! Which elements a DOM change can restyle, compiled from the rules: for a
//! class, an id, an attribute or a dynamic state that changed on one element,
//! for a child list or text emptiness change and for a slot whose assigned
//! nodes changed, an [`Invalidation`] says what restyles relative to that
//! element. It never needs the DOM: the caller walks its tree as the
//! [`Reach`] bits say and filters with the [`KeySet`]s through
//! [`SelectorElement`].
//!
//! The dependencies are kept apart from the style sharing features
//! (`share_meta.rs`), which answer a different question (may two elements
//! share a style), and like them are built once per rule set on first use.
//! What `@scope` preludes and `@container` conditions add is noted as the
//! engine adds them. A feature in a non-subject compound of a selector
//! inside `:is()`, `:where()`, `:not()`, `:nth-child(of)` or `:has()`
//! widens conservatively: never fewer elements than can change.

use std::sync::Arc;

use crate::container_query::{ContainerCondition, ContainerLeaf};
use crate::engine::{RuleSet, StyleEngine};
use crate::fast_hash::FastMap;
use crate::restyle_damage::{mask_ops, RestyleDamage};
use crate::selector::{Combinator, ComplexSelector, Compound, PseudoClass, RelativeSelector, SelectorElement, SelectorList, SimpleSelector};
use crate::shorthand::BLOCK_HAS_SIBLING_FN;
use crate::ComputedStyle;

/// The elements an invalidation reaches, relative to the element that changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Reach(pub u32);

mask_ops!(Reach);

impl Reach {
    pub const NONE: Self = Self(0);
    /// The changed element.
    pub const SELF: Self = Self(1 << 0);
    /// Its descendants in its tree that match the descendant keys.
    pub const DESCENDANTS: Self = Self(1 << 1);
    /// Its next element sibling, when it matches the sibling keys.
    pub const NEXT_SIBLING: Self = Self(1 << 2);
    /// Its following element siblings that match the sibling keys.
    pub const FOLLOWING_SIBLINGS: Self = Self(1 << 3);
    /// Its preceding element siblings that match the sibling keys.
    pub const PRECEDING_SIBLINGS: Self = Self(1 << 4);
    /// The descendants (matching the descendant keys) of the siblings the sibling bits reach.
    pub const SIBLING_SUBTREES: Self = Self(1 << 5);
    /// Its parent element.
    pub const PARENT: Self = Self(1 << 6);
    /// Its ancestors, through shadow roots to their hosts.
    pub const ANCESTORS: Self = Self(1 << 7);
    /// The preceding siblings of its ancestors.
    pub const ANCESTOR_SIBLINGS: Self = Self(1 << 8);
    /// The slot it is assigned to.
    pub const ASSIGNED_SLOT: Self = Self(1 << 9);
    /// The nodes assigned to it and to every slot the other bits reach.
    pub const SLOT_ASSIGNEES: Self = Self(1 << 10);
    /// The elements (matching the descendant keys) of its shadow tree and of
    /// the shadow trees of every element the other bits reach.
    pub const SHADOW_TREE: Self = Self(1 << 11);
    /// Every shadow host at or below it, through shadow trees, with their whole shadow trees.
    pub const HOST_CONTEXT: Self = Self(1 << 12);
    /// The elements with a `part` attribute in its shadow tree and in those
    /// of every element the other bits reach.
    pub const PARTS: Self = Self(1 << 13);

    const SIBLINGS: Self = Self(Self::NEXT_SIBLING.0 | Self::FOLLOWING_SIBLINGS.0 | Self::PRECEDING_SIBLINGS.0);
    const BELOW: Self = Self(Self::DESCENDANTS.0 | Self::SIBLING_SUBTREES.0);
    /// The bits that apply to every element the others reach.
    const CARRIED: Self = Self(Self::SLOT_ASSIGNEES.0 | Self::SHADOW_TREE.0 | Self::HOST_CONTEXT.0 | Self::PARTS.0);

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl std::ops::BitOrAssign for Reach {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// One thing an element must have to be reached.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Id(Box<str>),
    Class(Box<str>),
    /// An attribute by its lowercase local name, in any namespace.
    Attr(Box<str>),
    /// A local name, compared ASCII case-insensitively.
    Tag(Box<str>),
}

/// A filter of the elements a reach covers: any element, or the elements
/// with at least one of the keys. The empty set lets nothing through.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeySet {
    any: bool,
    keys: Vec<Key>,
}

impl KeySet {
    pub const ANY: KeySet = KeySet { any: true, keys: Vec::new() };

    fn one(key: Key) -> Self {
        Self { any: false, keys: vec![key] }
    }

    #[inline]
    pub fn is_any(&self) -> bool {
        self.any
    }

    pub fn is_empty(&self) -> bool {
        !self.any && self.keys.is_empty()
    }

    /// The keys, when the set is not [`Self::is_any`].
    pub fn keys(&self) -> &[Key] {
        &self.keys
    }

    pub fn contains(&self, key: &Key) -> bool {
        self.any || self.keys.binary_search(key).is_ok()
    }

    pub fn union(&mut self, other: &KeySet) {
        if self.any || other.is_empty() {
            return;
        }
        if other.any {
            *self = Self::ANY;
            return;
        }
        self.keys.extend(other.keys.iter().cloned());
        self.keys.sort_unstable();
        self.keys.dedup();
    }

    /// True when `el` may be reached.
    pub fn matches<E: SelectorElement>(&self, el: E) -> bool {
        self.any || self.keys.iter().any(|k| match k {
            Key::Id(id) => el.id() == Some(id),
            Key::Class(c) => el.has_class(c),
            Key::Tag(t) => el.local_name().eq_ignore_ascii_case(t),
            Key::Attr(name) => {
                let mut found = false;
                let listed = el.each_attr_name(|n| found |= n.eq_ignore_ascii_case(name)
                    || n.rsplit_once(':').is_some_and(|(_, local)| local.eq_ignore_ascii_case(name)));
                found || !listed && (el.attr(name).is_some() || el.attr_any_ns(name).is_some())
            }
        })
    }
}

/// What restyles when one feature changes on an element.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Invalidation {
    /// What restyles relative to the changed element.
    pub reach: Reach,
    /// The descendants [`Reach::DESCENDANTS`], [`Reach::SIBLING_SUBTREES`]
    /// and [`Reach::SHADOW_TREE`] cover, here and after the anchors.
    pub descendant_keys: KeySet,
    /// The siblings the sibling bits cover, here and after the anchors.
    pub sibling_keys: KeySet,
    /// The `:has()` and `:has-slotted` anchors whose match the change may
    /// flip, relative to the changed element ([`Reach::SELF`],
    /// [`Reach::PARENT`], [`Reach::ANCESTORS`], [`Reach::PRECEDING_SIBLINGS`],
    /// [`Reach::ANCESTOR_SIBLINGS`], [`Reach::ASSIGNED_SLOT`]).
    pub anchors: Reach,
    /// What restyles relative to each of those anchors.
    pub anchor_reach: Reach,
}

impl Invalidation {
    pub fn is_empty(&self) -> bool {
        self.reach.is_empty() && self.anchors.is_empty()
    }

    pub fn merge(&mut self, other: &Invalidation) {
        self.reach |= other.reach;
        self.anchors |= other.anchors;
        self.anchor_reach |= other.anchor_reach;
        self.descendant_keys.union(&other.descendant_keys);
        self.sibling_keys.union(&other.sibling_keys);
    }

    /// Everything below and beside the changed element: what a change no
    /// rule names in particular gets.
    fn subtree() -> Self {
        Self { reach: Reach::SELF | Reach::DESCENDANTS, descendant_keys: KeySet::ANY, ..Self::default() }
    }
}

/// A dynamic state an element holds, as the matcher reads it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StateMask(pub u16);

mask_ops!(StateMask);

impl StateMask {
    pub const HOVER: Self = Self(1 << 0);
    pub const ACTIVE: Self = Self(1 << 1);
    pub const FOCUS: Self = Self(1 << 2);
    pub const FOCUS_VISIBLE: Self = Self(1 << 3);
    pub const FOCUS_WITHIN: Self = Self(1 << 4);
    /// `:checked`.
    pub const CHECKED: Self = Self(1 << 5);
    /// `:disabled`, `:enabled`.
    pub const DISABLED: Self = Self(1 << 6);
    /// `:link`, `:visited`, `:any-link` and their relative forms.
    pub const LINK: Self = Self(1 << 7);
    /// `:target` and the scroll target and search match states.
    pub const TARGET: Self = Self(1 << 8);
    /// `:defined`.
    pub const DEFINED: Self = Self(1 << 9);
    /// `:state()`.
    pub const CUSTOM: Self = Self(1 << 10);
    /// Validity, mutability, requiredness, placeholder, range and default
    /// states of form controls, and meter regions.
    pub const FORM: Self = Self(1 << 11);
    /// `:modal`, `:popover-open`, `:fullscreen`.
    pub const TOP_LAYER: Self = Self(1 << 12);
    /// `:animated-image`.
    pub const MEDIA: Self = Self(1 << 13);

    const COUNT: usize = 14;
}

/// The state a pseudo-class reads, if one the caller tracks per element.
fn state_of(p: &PseudoClass) -> Option<StateMask> {
    use PseudoClass as P;
    Some(match p {
        P::Hover => StateMask::HOVER,
        P::Active => StateMask::ACTIVE,
        P::Focus => StateMask::FOCUS,
        P::FocusVisible => StateMask::FOCUS_VISIBLE,
        P::FocusWithin => StateMask::FOCUS_WITHIN,
        P::Checked => StateMask::CHECKED,
        P::Disabled | P::Enabled => StateMask::DISABLED,
        P::Link | P::Visited | P::AnyLink | P::LinkTo(_) | P::RelativeLink | P::RelativeVisited => StateMask::LINK,
        P::Target | P::TargetCurrent | P::TargetBefore | P::TargetAfter | P::SearchCurrent(_) => StateMask::TARGET,
        P::Defined => StateMask::DEFINED,
        P::CustomState(_) => StateMask::CUSTOM,
        P::Valid | P::Invalid | P::ReadOnly | P::ReadWrite | P::Required | P::Optional | P::PlaceholderShown
        | P::Indeterminate | P::Default | P::InRange | P::OutOfRange | P::Meter(_) => StateMask::FORM,
        P::Modal | P::PopoverOpen | P::Fullscreen => StateMask::TOP_LAYER,
        P::AnimatedImage => StateMask::MEDIA,
        _ => return None,
    })
}

/// What a container's change is.
#[derive(Clone, Copy, Debug, Default)]
pub struct ContainerChange<'a> {
    /// The container's `container-name`s.
    pub names: &'a [String],
    /// Its size (size queries and container units).
    pub size: bool,
    /// Its computed values (`style()` queries).
    pub style: bool,
    pub scroll_state: bool,
    pub anchored: bool,
    /// Its `container-type` or `container-name`: a query may pick another container.
    pub kind: bool,
}

/// How far below a changed container its query dependents can be.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContainerReach {
    #[default]
    None,
    /// The children: unnamed `style()` queries ask the parent.
    Children,
    /// The descendants down to and including the next container of the same
    /// kind, which answers its own descendants' unnamed queries.
    NearestDescendants,
    /// Every descendant: a named query passes nested containers.
    AllDescendants,
}

/// What the `@container` rules and container units of a style sheet read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainerDependencies {
    pub size_unnamed: bool,
    /// Names whose size queries some rule asks; sorted.
    pub size_names: Vec<Box<str>>,
    pub style_unnamed: bool,
    pub style_names: Vec<Box<str>>,
    pub scroll_unnamed: bool,
    pub scroll_names: Vec<Box<str>>,
    pub anchored_unnamed: bool,
    pub anchored_names: Vec<Box<str>>,
    /// Names asked with no condition (`@container card { ... }`).
    pub name_only: Vec<Box<str>>,
    /// Container units in some declaration.
    pub units: bool,
}

impl ContainerDependencies {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Notes the conditions of one `@container` rule.
    pub(crate) fn note(&mut self, conditions: &[ContainerCondition]) {
        for c in conditions {
            let name = c.name.as_deref();
            let Some(condition) = &c.condition else {
                self.name_only.extend(name.map(Box::from));
                continue;
            };
            let has = |want: fn(&ContainerLeaf) -> bool| crate::container::leaves_any(condition, &want);
            let kinds = [
                (has(|l| matches!(l, ContainerLeaf::Size(_))), &mut self.size_unnamed, &mut self.size_names),
                (has(|l| matches!(l, ContainerLeaf::Style(_))), &mut self.style_unnamed, &mut self.style_names),
                (has(|l| matches!(l, ContainerLeaf::Scroll(_))), &mut self.scroll_unnamed, &mut self.scroll_names),
                (has(|l| matches!(l, ContainerLeaf::Anchored(_))), &mut self.anchored_unnamed, &mut self.anchored_names),
            ];
            for (asked, unnamed, names) in kinds {
                match (asked, name) {
                    (false, _) => {}
                    (true, None) => *unnamed = true,
                    (true, Some(n)) => names.push(n.into()),
                }
            }
        }
        for names in [&mut self.size_names, &mut self.style_names, &mut self.scroll_names, &mut self.anchored_names, &mut self.name_only] {
            names.sort_unstable();
            names.dedup();
        }
    }

    fn union(&mut self, other: &ContainerDependencies) {
        self.size_unnamed |= other.size_unnamed;
        self.style_unnamed |= other.style_unnamed;
        self.scroll_unnamed |= other.scroll_unnamed;
        self.anchored_unnamed |= other.anchored_unnamed;
        self.units |= other.units;
        for (mine, theirs) in [
            (&mut self.size_names, &other.size_names),
            (&mut self.style_names, &other.style_names),
            (&mut self.scroll_names, &other.scroll_names),
            (&mut self.anchored_names, &other.anchored_names),
            (&mut self.name_only, &other.name_only),
        ] {
            mine.extend(theirs.iter().cloned());
            mine.sort_unstable();
            mine.dedup();
        }
    }

    /// How far below a container that changed so its dependents can be.
    pub fn reach(&self, change: &ContainerChange<'_>) -> ContainerReach {
        let named = |names: &[Box<str>]| change.names.iter().any(|n| names.binary_search_by(|x| (**x).cmp(n.as_str())).is_ok());
        let any_query = self.size_unnamed || self.style_unnamed || self.scroll_unnamed || self.anchored_unnamed
            || !(self.size_names.is_empty() && self.style_names.is_empty() && self.scroll_names.is_empty()
                && self.anchored_names.is_empty() && self.name_only.is_empty());
        if change.kind && (any_query || self.units) {
            return ContainerReach::AllDescendants;
        }
        let mut reach = ContainerReach::None;
        let mut take = |asked: bool, r: ContainerReach| if asked { reach = reach.max(r) };
        take(change.size && (named(&self.size_names)), ContainerReach::AllDescendants);
        take(change.size && (self.size_unnamed || self.units), ContainerReach::NearestDescendants);
        take(change.style && named(&self.style_names), ContainerReach::AllDescendants);
        take(change.style && self.style_unnamed, ContainerReach::Children);
        take(change.scroll_state && named(&self.scroll_names), ContainerReach::AllDescendants);
        take(change.scroll_state && self.scroll_unnamed, ContainerReach::NearestDescendants);
        take(change.anchored && named(&self.anchored_names), ContainerReach::AllDescendants);
        take(change.anchored && self.anchored_unnamed, ContainerReach::NearestDescendants);
        reach
    }
}

/// The invalidation dependencies of a rule set, or of an engine's `@scope`
/// preludes and `@container` conditions.
#[derive(Debug, Default)]
pub struct InvalidationIndex {
    by_class: FastMap<Box<str>, Invalidation>,
    by_id: FastMap<Box<str>, Invalidation>,
    /// By lowercase local name.
    by_attr: FastMap<Box<str>, Invalidation>,
    by_state: [Invalidation; StateMask::COUNT],
    /// `attr()` in a declaration: any attribute change of the element.
    any_attr: Invalidation,
    /// Relative to an inserted or removed node (for a removed one, at its old place).
    child_list: Invalidation,
    /// Relative to a text node whose data became or stopped being empty.
    text_emptiness: Invalidation,
    /// Relative to a slot whose assigned nodes changed.
    slot_assignment: Invalidation,
    /// Some `@scope` has no prelude: its root is the owner `<style>`'s parent.
    implicit_scope: bool,
    containers: ContainerDependencies,
}

/// What a feature found on an element matching the compound being walked records.
#[derive(Clone, Debug)]
struct Target {
    inv: Invalidation,
}

impl Target {
    fn new(reach: Reach, subject: KeySet) -> Self {
        let mut inv = Invalidation { reach, ..Invalidation::default() };
        if reach.intersects(Reach::BELOW | Reach::SHADOW_TREE) {
            inv.descendant_keys = subject.clone();
        }
        if reach.intersects(Reach::SIBLINGS) {
            inv.sibling_keys = subject;
        }
        Self { inv }
    }

    /// The target of an element X related to this one's element Y by `p`
    /// (Y is X's descendant or sibling); `y` are the keys Y must have.
    fn compose(&self, p: Reach, y: &KeySet) -> Target {
        if p == Reach::SELF {
            return self.clone();
        }
        let inv = &self.inv;
        let mut out = Invalidation { anchors: inv.anchors, anchor_reach: inv.anchor_reach, ..Invalidation::default() };
        if !inv.anchors.is_empty() {
            // An anchor between X and Y has a reach no bit says: restyle the region.
            out.reach = inv.reach | Reach::SELF | p | inv.anchor_reach.intersect(Reach::CARRIED);
            out.anchors |= Reach::SELF | Reach::ANCESTORS | Reach::ANCESTOR_SIBLINGS;
            out.descendant_keys = KeySet::ANY;
            out.sibling_keys = KeySet::ANY;
            return Target { inv: out };
        }
        let r = inv.reach;
        let mut reach = r.intersect(Reach::CARRIED);
        if p.contains(Reach::SELF) {
            reach |= r;
        }
        let below = p.intersects(Reach::DESCENDANTS);
        let beside = p.intersect(Reach::SIBLINGS);
        if r.contains(Reach::SELF) {
            reach |= p.intersect(Reach::BELOW | Reach::SIBLINGS);
        }
        if below && r.intersects(Reach::BELOW | Reach::SIBLINGS) {
            reach |= Reach::DESCENDANTS;
        }
        if !beside.is_empty() && r.intersects(Reach::BELOW) {
            reach |= Reach::SIBLING_SUBTREES | beside;
        }
        let r_beside = r.intersect(Reach::SIBLINGS);
        if !beside.is_empty() && !r_beside.is_empty() {
            // Siblings of siblings: the same way only when both go the same way.
            let fwd = |b: Reach| b.intersects(Reach::NEXT_SIBLING | Reach::FOLLOWING_SIBLINGS);
            let back = |b: Reach| b.intersects(Reach::PRECEDING_SIBLINGS);
            reach |= match (fwd(beside), back(beside), fwd(r_beside), back(r_beside)) {
                (true, false, true, false) => Reach::FOLLOWING_SIBLINGS,
                (false, true, false, true) => Reach::PRECEDING_SIBLINGS,
                _ => Reach::SELF | Reach::FOLLOWING_SIBLINGS | Reach::PRECEDING_SIBLINGS,
            };
        }
        if p.intersects(Reach::SIBLING_SUBTREES) && r.intersects(Reach::BELOW | Reach::SIBLINGS) {
            reach |= Reach::SIBLING_SUBTREES | beside;
        }
        out.reach = reach;
        out.descendant_keys = inv.descendant_keys.clone();
        if r.contains(Reach::SELF) && p.intersects(Reach::BELOW) {
            out.descendant_keys.union(y);
        }
        if below && !r_beside.is_empty() {
            out.descendant_keys.union(&inv.sibling_keys);
        }
        out.sibling_keys = inv.sibling_keys.clone();
        if !beside.is_empty() {
            out.sibling_keys.union(y);
        }
        if reach.intersects(Reach::BELOW) && out.descendant_keys.is_empty() {
            out.descendant_keys = KeySet::ANY;
        }
        if reach.intersects(Reach::SIBLINGS) && out.sibling_keys.is_empty() {
            out.sibling_keys = KeySet::ANY;
        }
        Target { inv: out }
    }

    /// The target of an element X whose `:has()`, `:has-slotted` or `:empty`
    /// match this one's element Y reads, Y being found from X by `anchors`.
    fn anchored(&self, anchors: Reach) -> Target {
        let mut inv = self.inv.clone();
        if inv.anchors.is_empty() {
            inv.anchors = anchors;
            inv.anchor_reach = inv.reach;
            inv.reach = Reach::NONE;
        } else {
            inv.anchors |= anchors | Reach::ANCESTORS | Reach::ANCESTOR_SIBLINGS;
        }
        Target { inv }
    }

    /// The target of a compound with `:host`: what lies below it is in its shadow tree.
    fn into_shadow(&self) -> Target {
        let mut inv = self.inv.clone();
        for r in [&mut inv.reach, &mut inv.anchor_reach] {
            if r.intersects(Reach::BELOW) {
                *r = Reach(r.0 & !(Reach::BELOW.0 | Reach::SIBLINGS.0)) | Reach::SHADOW_TREE;
            }
        }
        Target { inv }
    }
}

impl Reach {
    #[inline]
    const fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

/// The relation of a compound's element to the one before it (towards the subject) by `c`.
fn step(c: Combinator) -> Reach {
    match c {
        Combinator::Descendant | Combinator::Child => Reach::DESCENDANTS,
        Combinator::NextSibling => Reach::NEXT_SIBLING,
        Combinator::SubsequentSibling => Reach::FOLLOWING_SIBLINGS,
    }
}

/// Where a `:has()` anchor is from an element matching compound `j` of `rel`.
fn has_path(rel: &RelativeSelector, j: usize) -> Reach {
    let compounds = &rel.selector.compounds;
    let steps = compounds[j..compounds.len() - 1].iter().map(|c| c.combinator).chain([rel.leading]);
    // Sibling steps before the first step up stay among the element's own siblings.
    let (mut up, mut children, mut up_sib) = (0, 0, false);
    for c in steps {
        match c {
            Combinator::Descendant => up += 1,
            Combinator::Child => {
                up += 1;
                children += 1;
            }
            Combinator::NextSibling | Combinator::SubsequentSibling => up_sib |= up > 0,
        }
    }
    match (up, up_sib) {
        (0, _) => Reach::PRECEDING_SIBLINGS,
        (_, true) => Reach::ANCESTORS | Reach::ANCESTOR_SIBLINGS,
        (1, false) if children == 1 => Reach::PARENT,
        _ => Reach::ANCESTORS,
    }
}

/// The keys an element matching `c` must have (one of them): its most
/// selective, or what every arm of an `:is()`/`:where()` in it asks.
fn compound_keys(c: &Compound) -> KeySet {
    let mut best: Option<(u8, Key)> = None;
    let mut arms = None;
    for x in &c.simples {
        let key = match x {
            SimpleSelector::Id(id) => (0, Key::Id(id.as_str().into())),
            SimpleSelector::Class(class) => (1, Key::Class(class.as_str().into())),
            SimpleSelector::Attr { name, .. } => (2, Key::Attr(name.to_ascii_lowercase().into())),
            SimpleSelector::Type(_, tag) => (3, Key::Tag(tag.to_ascii_lowercase().into())),
            SimpleSelector::Pseudo(PseudoClass::Is(l) | PseudoClass::Where(l)) => {
                if arms.is_none() {
                    arms = arm_keys(l);
                }
                continue;
            }
            _ => continue,
        };
        if best.as_ref().is_none_or(|(rank, _)| key.0 < *rank) {
            best = Some(key);
        }
    }
    match (best, arms) {
        (Some((_, key)), _) => KeySet::one(key),
        (None, Some(arms)) => arms,
        (None, None) => KeySet::ANY,
    }
}

/// The keys of the subjects of `l`, when every arm has some.
fn arm_keys(l: &SelectorList) -> Option<KeySet> {
    let mut union = KeySet::default();
    for s in &l.selectors {
        let keys = compound_keys(&s.compounds[0]);
        if keys.any {
            return None;
        }
        union.union(&keys);
    }
    (!union.keys.is_empty()).then_some(union)
}

/// Walks selectors and records what their features reach.
struct Collect<'a> {
    index: &'a mut InvalidationIndex,
}

fn record(map: &mut FastMap<Box<str>, Invalidation>, name: &str, t: &Target) {
    match map.get_mut(name) {
        Some(inv) => inv.merge(&t.inv),
        None => {
            map.insert(name.into(), t.inv.clone());
        }
    }
}

impl Collect<'_> {
    /// One rule's selector, from the subject's target `subject` (what a
    /// feature of the subject compound reaches).
    fn selector(&mut self, s: &ComplexSelector, subject: Target) {
        let compounds = &s.compounds;
        let mut t = subject;
        for (i, c) in compounds.iter().enumerate() {
            if let Some(right) = i.checked_sub(1).map(|r| &compounds[r]) {
                let keys = compound_keys(right);
                // Inserting or removing a node changes what the siblings after it follow.
                if matches!(right.combinator, Combinator::NextSibling | Combinator::SubsequentSibling) {
                    self.index.child_list.merge(&t.compose(Reach::FOLLOWING_SIBLINGS, &keys).inv);
                }
                t = t.compose(step(right.combinator), &keys);
            }
            self.compound(c, &t);
        }
    }

    fn rule(&mut self, s: &ComplexSelector) {
        if let Some(slotted) = &s.slotted {
            self.compound(slotted, &Target::new(Reach::SELF, KeySet::ANY));
            let slot = Target::new(Reach::SELF | Reach::SLOT_ASSIGNEES, compound_keys(&s.compounds[0]));
            self.selector(s, slot);
            self.index.slot_assignment.merge(&Target::new(Reach::SLOT_ASSIGNEES, KeySet::ANY).inv);
            return;
        }
        if let Some(part) = &s.part {
            let own = Target::new(Reach::SELF, KeySet::ANY);
            part.state.iter().for_each(|x| self.simple(x, &own));
            let host = Target::new(Reach::SELF | Reach::PARTS, compound_keys(&s.compounds[0]));
            self.selector(s, host);
            record(&mut self.index.by_attr, "part", &own);
            record(&mut self.index.by_attr, "exportparts", &Target::new(Reach::PARTS, KeySet::ANY));
            return;
        }
        self.selector(s, Target::new(Reach::SELF, compound_keys(&s.compounds[0])));
    }

    fn compound(&mut self, c: &Compound, t: &Target) {
        let host = c.simples.iter().any(|x| matches!(x, SimpleSelector::Pseudo(PseudoClass::Host(_) | PseudoClass::HostContext(_))));
        let shadow;
        let t = if host {
            shadow = t.into_shadow();
            &shadow
        } else {
            t
        };
        for x in &c.simples {
            self.simple(x, t);
        }
    }

    fn simple(&mut self, x: &SimpleSelector, t: &Target) {
        match x {
            SimpleSelector::Id(id) => record(&mut self.index.by_id, id, t),
            SimpleSelector::Class(class) => record(&mut self.index.by_class, class, t),
            SimpleSelector::Attr { name, .. } => record(&mut self.index.by_attr, &crate::values::lowercase(name), t),
            SimpleSelector::Type(..) | SimpleSelector::Universal(_) => {}
            SimpleSelector::Pseudo(p) | SimpleSelector::PostPseudo(p) => self.pseudo(p, t),
        }
    }

    /// A positional pseudo-class: inserting or removing a sibling moves the elements `side` of it.
    fn positional(&mut self, t: &Target, side: Reach) {
        let moved = t.compose(side, &KeySet::ANY);
        self.index.child_list.merge(&moved.inv);
    }

    fn pseudo(&mut self, p: &PseudoClass, t: &Target) {
        use PseudoClass as P;
        if let Some(state) = state_of(p) {
            let at = state.0.trailing_zeros() as usize;
            self.index.by_state[at].merge(&t.inv);
        }
        match p {
            P::Not(l) | P::Is(l) | P::Where(l) => self.nested(l, t),
            P::NthChild { of, .. } => {
                self.positional(t, Reach::FOLLOWING_SIBLINGS);
                if let Some(l) = of {
                    // A sibling that starts or stops matching moves the count of those after it.
                    self.nested(l, &t.compose(Reach::SELF | Reach::FOLLOWING_SIBLINGS, &KeySet::ANY));
                }
            }
            P::NthLastChild { of, .. } => {
                self.positional(t, Reach::PRECEDING_SIBLINGS);
                if let Some(l) = of {
                    self.nested(l, &t.compose(Reach::SELF | Reach::PRECEDING_SIBLINGS, &KeySet::ANY));
                }
            }
            P::FirstChild | P::FirstOfType | P::NthOfType { .. } => self.positional(t, Reach::FOLLOWING_SIBLINGS),
            P::LastChild | P::LastOfType | P::NthLastOfType { .. } => self.positional(t, Reach::PRECEDING_SIBLINGS),
            P::OnlyChild | P::OnlyOfType => self.positional(t, Reach::FOLLOWING_SIBLINGS | Reach::PRECEDING_SIBLINGS),
            P::Empty => {
                let parent = t.anchored(Reach::PARENT);
                self.index.child_list.merge(&parent.inv);
                self.index.text_emptiness.merge(&parent.inv);
            }
            P::Has(rels) => {
                for rel in rels {
                    let mut all = Reach::NONE;
                    for (j, c) in rel.selector.compounds.iter().enumerate() {
                        let path = has_path(rel, j);
                        all |= path;
                        self.compound(c, &t.anchored(path));
                    }
                    // A subtree coming or going under an anchor can hold what it asks for.
                    self.index.child_list.merge(&t.anchored(all).inv);
                }
            }
            P::HasSlotted(list) => {
                let slot = t.anchored(Reach::ASSIGNED_SLOT);
                if let Some(l) = list {
                    self.nested(l, &slot);
                }
                self.index.slot_assignment.merge(&t.inv);
            }
            P::Host(Some(c)) => self.compound(c, t),
            P::HostContext(c) => self.compound(c, &Target::new(Reach::SELF | Reach::HOST_CONTEXT, KeySet::ANY)),
            P::Lang(_) => {
                let inherited = t.compose(Reach::SELF | Reach::DESCENDANTS, &KeySet::ANY);
                record(&mut self.index.by_attr, "lang", &inherited);
                record(&mut self.index.by_attr, "xml:lang", &inherited);
            }
            P::Dir(_) => {
                let inherited = t.compose(Reach::SELF | Reach::DESCENDANTS, &KeySet::ANY);
                record(&mut self.index.by_attr, "dir", &inherited);
            }
            P::LinkTo(_) => record(&mut self.index.by_attr, "href", t),
            P::Open => record(&mut self.index.by_attr, "open", t),
            P::Meter(_) => {
                for name in ["min", "max", "low", "high", "value", "optimum"] {
                    record(&mut self.index.by_attr, name, t);
                }
            }
            _ => {}
        }
    }

    /// The selectors of a functional pseudo-class whose subject is `t`'s element.
    fn nested(&mut self, l: &SelectorList, t: &Target) {
        for s in &l.selectors {
            self.selector(s, t.clone());
        }
    }
}

impl InvalidationIndex {
    /// The dependencies of every rule of `set`.
    pub(crate) fn of(set: &RuleSet) -> Self {
        let mut index = Self::default();
        let mut c = Collect { index: &mut index };
        for rule in &set.rules {
            c.rule(&rule.selector);
            let block = &rule.block;
            let tokens = || block.normal.iter().chain(&block.important).map(|p| p.tokens());
            if block.flags & BLOCK_HAS_SIBLING_FN != 0 {
                // `sibling-index()` and `sibling-count()` move with every sibling.
                let own = Target::new(Reach::SELF, KeySet::ANY);
                c.positional(&own, Reach::FOLLOWING_SIBLINGS | Reach::PRECEDING_SIBLINGS);
            }
            if tokens().any(crate::share_meta::has_attr_fn) {
                c.index.any_attr.reach |= Reach::SELF;
            }
            if !c.index.containers.units && tokens().any(crate::container::has_container_unit) {
                c.index.containers.units = true;
            }
        }
        index
    }

    /// Notes an `@scope` prelude: a root or limit that comes or goes, or
    /// another root a nearer one shadows, changes its whole subtree.
    pub(crate) fn note_scope(&mut self, start: Option<&SelectorList>, end: Option<&SelectorList>) {
        self.implicit_scope |= start.is_none();
        let mut c = Collect { index: self };
        for s in start.iter().chain(&end).flat_map(|l| &l.selectors) {
            c.selector(s, Target { inv: Invalidation::subtree() });
        }
    }

    /// Notes the conditions of an `@container` rule.
    pub(crate) fn note_container(&mut self, conditions: &[ContainerCondition]) {
        self.containers.note(conditions);
    }
}

/// The invalidations of one change from every index of an engine, borrowed.
#[derive(Clone, Copy, Debug, Default)]
pub struct InvalidationRef<'a> {
    parts: [Option<&'a Invalidation>; 6],
}

impl<'a> InvalidationRef<'a> {
    fn push(&mut self, inv: Option<&'a Invalidation>) {
        let Some(inv) = inv.filter(|i| !i.is_empty()) else { return };
        if let Some(slot) = self.parts.iter_mut().find(|p| p.is_none()) {
            *slot = Some(inv);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &'a Invalidation> + '_ {
        self.parts.iter().flatten().copied()
    }

    pub fn is_empty(&self) -> bool {
        self.parts[0].is_none()
    }

    pub fn reach(&self) -> Reach {
        self.iter().fold(Reach::NONE, |r, i| r | i.reach)
    }

    pub fn anchors(&self) -> Reach {
        self.iter().fold(Reach::NONE, |r, i| r | i.anchors)
    }

    pub fn anchor_reach(&self) -> Reach {
        self.iter().fold(Reach::NONE, |r, i| r | i.anchor_reach)
    }

    /// True when a descendant `el` of a reached element may restyle.
    pub fn descendant_matches<E: SelectorElement>(&self, el: E) -> bool {
        self.iter().any(|i| i.descendant_keys.matches(el))
    }

    /// True when a sibling `el` of a reached element may restyle.
    pub fn sibling_matches<E: SelectorElement>(&self, el: E) -> bool {
        self.iter().any(|i| i.sibling_keys.matches(el))
    }

    pub fn to_invalidation(&self) -> Invalidation {
        let mut out = Invalidation::default();
        self.iter().for_each(|i| out.merge(i));
        out
    }
}

/// An engine's invalidation dependencies: its rules, its presentational
/// hints and what its `@scope` and `@container` rules add.
#[derive(Clone, Copy, Debug)]
pub struct Invalidations<'a> {
    parts: [&'a InvalidationIndex; 3],
}

impl<'a> Invalidations<'a> {
    fn gather(&self, f: impl Fn(&'a InvalidationIndex) -> Option<&'a Invalidation>) -> InvalidationRef<'a> {
        let mut out = InvalidationRef::default();
        self.parts.iter().for_each(|p| out.push(f(p)));
        out
    }

    /// A class added to or removed from an element.
    pub fn class(&self, name: &str) -> InvalidationRef<'a> {
        self.gather(|p| p.by_class.get(name))
    }

    /// An element's `id` that was or became `name`.
    pub fn id(&self, name: &str) -> InvalidationRef<'a> {
        self.gather(|p| p.by_id.get(name))
    }

    /// An attribute, by local name in any namespace, set, changed or removed.
    /// For `class` and `id`, [`Self::class_change`] and [`Self::id_change`] add the values.
    pub fn attr(&self, name: &str) -> InvalidationRef<'a> {
        let lower;
        let name = if name.bytes().any(|b| b.is_ascii_uppercase()) {
            lower = name.to_ascii_lowercase();
            lower.as_str()
        } else {
            name
        };
        let local = name.rsplit_once(':').map_or(name, |(_, local)| local);
        let mut out = self.gather(|p| p.by_attr.get(name));
        if local != name {
            self.parts.iter().for_each(|p| out.push(p.by_attr.get(local)));
        }
        self.parts.iter().for_each(|p| out.push(Some(&p.any_attr)));
        out
    }

    /// A dynamic state that flipped (one [`StateMask`] bit).
    pub fn state(&self, state: StateMask) -> InvalidationRef<'a> {
        let at = state.0.trailing_zeros() as usize;
        self.gather(|p| p.by_state.get(at))
    }

    /// Every state of `states` that flipped.
    pub fn states(&self, states: StateMask) -> Invalidation {
        let mut out = Invalidation::default();
        for at in 0..StateMask::COUNT {
            if states.0 & (1 << at) != 0 {
                out.merge(&self.state(StateMask(1 << at)).to_invalidation());
            }
        }
        out
    }

    /// The `class` attribute went from `old` to `new`: the classes in one but not the other.
    pub fn class_change<'s>(&self, old: impl IntoIterator<Item = &'s str>, new: impl IntoIterator<Item = &'s str>) -> Invalidation {
        let mut old: Vec<&str> = old.into_iter().collect();
        let mut new: Vec<&str> = new.into_iter().collect();
        old.sort_unstable();
        old.dedup();
        new.sort_unstable();
        new.dedup();
        let mut out = self.attr("class").to_invalidation();
        for c in old.iter().filter(|c| new.binary_search(c).is_err()).chain(new.iter().filter(|c| old.binary_search(c).is_err())) {
            out.merge(&self.class(c).to_invalidation());
        }
        out
    }

    /// The `id` attribute went from `old` to `new`.
    pub fn id_change(&self, old: Option<&str>, new: Option<&str>) -> Invalidation {
        let mut out = self.attr("id").to_invalidation();
        if old != new {
            for id in old.into_iter().chain(new) {
                out.merge(&self.id(id).to_invalidation());
            }
        }
        out
    }

    /// A node inserted or removed: relative to it, at its place (for a
    /// removed node, its old parent and siblings).
    pub fn child_list(&self) -> InvalidationRef<'a> {
        self.gather(|p| Some(&p.child_list))
    }

    /// A text node whose data became or stopped being empty.
    pub fn text_emptiness(&self) -> InvalidationRef<'a> {
        self.gather(|p| Some(&p.text_emptiness))
    }

    /// A slot whose assigned nodes changed (assignment, redistribution, a
    /// rename, fallback content); the slottables that moved restyle too.
    pub fn slot_assignment(&self) -> InvalidationRef<'a> {
        self.gather(|p| Some(&p.slot_assignment))
    }

    /// True when a `<style>` element that moved changes the root of an
    /// implicit `@scope`: its old and new parents' subtrees restyle.
    pub fn has_implicit_scope(&self) -> bool {
        self.parts.iter().any(|p| p.implicit_scope)
    }

    /// What the rules read of query containers.
    pub fn containers(&self) -> ContainerDependencies {
        let mut out = ContainerDependencies::default();
        self.parts.iter().for_each(|p| out.union(&p.containers));
        out
    }

    /// How far below a changed container its query dependents can be.
    pub fn container_reach(&self, change: &ContainerChange<'_>) -> ContainerReach {
        self.parts.iter().map(|p| p.containers.reach(change)).max().unwrap_or_default()
    }
}

/// The elements whose state flips when a state held along an ancestor chain
/// (`:hover`, `:active`, `:focus-within`) moves from chain `old` to chain
/// `new`, each nearest first: all but the root-side part they share. A
/// removed focused subtree is a move to an empty chain, `old` being the
/// ancestry the journal kept.
pub fn chain_flips<'a, T: PartialEq + Copy>(old: &'a [T], new: &'a [T]) -> impl Iterator<Item = T> + 'a {
    let shared = old.iter().rev().zip(new.iter().rev()).take_while(|(a, b)| a == b).count();
    old[..old.len() - shared].iter().chain(&new[..new.len() - shared]).copied()
}

/// How much of the pipeline an element's style change reruns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StyleDiff {
    #[default]
    None,
    /// A transform or opacity the compositor applies.
    CompositorOnly,
    /// Repaint, display items or ink overflow; no layout.
    PaintOnly,
    /// Layout from this box (its geometry, its subtree or its stacking).
    LayoutSelf,
    /// The box tree changes here.
    BoxRebuild,
}

impl StyleDiff {
    pub fn of_damage(d: RestyleDamage) -> Self {
        if d.intersects(RestyleDamage::REBUILD_BOX) {
            Self::BoxRebuild
        } else if d.intersects(RestyleDamage::RELAYOUT_SELF | RestyleDamage::RELAYOUT_SUBTREE | RestyleDamage::STACKING) {
            Self::LayoutSelf
        } else if d.intersects(RestyleDamage::REPAINT | RestyleDamage::REBUILD_DISPLAY_ITEMS | RestyleDamage::RECALC_OVERFLOW) {
            Self::PaintOnly
        } else if d.is_empty() {
            Self::None
        } else {
            Self::CompositorOnly
        }
    }

    /// The diff from `old` (none for a new box) to `new`; O(1) when they share the `Arc`.
    pub fn between(old: Option<&Arc<ComputedStyle>>, new: &Arc<ComputedStyle>) -> Self {
        match old {
            None => Self::BoxRebuild,
            Some(old) if Arc::ptr_eq(old, new) => Self::None,
            Some(old) => Self::of_damage(old.restyle_damage(new)),
        }
    }
}

impl RuleSet {
    /// The rule set's invalidation dependencies, built on first use.
    pub(crate) fn invalidation_index(&self) -> &Arc<InvalidationIndex> {
        self.invalidation.get_or_init(|| Arc::new(InvalidationIndex::of(self)))
    }
}

impl StyleEngine {
    /// Which elements a DOM change can restyle under this engine's rules.
    pub fn invalidation(&self) -> Invalidations<'_> {
        Invalidations { parts: [&**self.rules.invalidation_index(), &**self.pres_hints.invalidation_index(), &self.inval_extra] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_stylesheet, StyleEngine};

    fn engine(css: &str) -> StyleEngine {
        let mut e = StyleEngine::new();
        e.add_author_stylesheet(parse_stylesheet(css));
        e
    }

    fn class(e: &StyleEngine, name: &str) -> Invalidation {
        e.invalidation().class(name).to_invalidation()
    }

    fn has_class_key(keys: &KeySet, name: &str) -> bool {
        keys.contains(&Key::Class(name.into()))
    }

    #[test]
    fn plain_combinators_reach_self_descendants_and_siblings_with_subject_keys() {
        let e = engine(".a { color: red } .b .c { color: red } .d + .e { color: red } .f ~ .g .h { color: red } span.k > i { color: red }");
        assert_eq!(class(&e, "a").reach, Reach::SELF);
        let b = class(&e, "b");
        assert_eq!(b.reach, Reach::DESCENDANTS);
        assert!(has_class_key(&b.descendant_keys, "c") && !b.descendant_keys.is_any());
        assert_eq!(class(&e, "c").reach, Reach::SELF);
        let d = class(&e, "d");
        assert_eq!(d.reach, Reach::NEXT_SIBLING);
        assert!(has_class_key(&d.sibling_keys, "e"));
        let f = class(&e, "f");
        assert!(f.reach.contains(Reach::FOLLOWING_SIBLINGS | Reach::SIBLING_SUBTREES) && !f.reach.contains(Reach::SELF));
        assert!(has_class_key(&f.sibling_keys, "g") && has_class_key(&f.descendant_keys, "h"));
        assert!(class(&e, "k").descendant_keys.contains(&Key::Tag("i".into())));
        assert!(e.invalidation().class("unused").is_empty(), "a class no rule names restyles nothing");
        assert!(e.invalidation().child_list().reach().contains(Reach::FOLLOWING_SIBLINGS), "sibling combinators move with insertions");
    }

    #[test]
    fn has_reaches_anchors_upward_and_their_descendants() {
        let e = engine(".card:has(.badge) .title { color: red } li:has(+ .sel) { color: red } \
            p:has(> .direct) { color: red } div:has(~ .x .y) { color: red } :has(.n:hover) { color: red }");
        let badge = class(&e, "badge");
        assert_eq!((badge.reach, badge.anchors, badge.anchor_reach), (Reach::NONE, Reach::ANCESTORS, Reach::DESCENDANTS));
        assert!(has_class_key(&badge.descendant_keys, "title"), "an anchor restyles the titles below it");
        assert_eq!(class(&e, "card").reach, Reach::DESCENDANTS, "the anchor's own class reaches down as usual");
        let sel = class(&e, "sel");
        assert_eq!((sel.anchors, sel.anchor_reach), (Reach::PRECEDING_SIBLINGS, Reach::SELF));
        assert_eq!(class(&e, "direct").anchors, Reach::PARENT);
        assert_eq!(class(&e, "y").anchors, Reach::ANCESTORS | Reach::ANCESTOR_SIBLINGS);
        assert_eq!(class(&e, "x").anchors, Reach::PRECEDING_SIBLINGS);
        assert_eq!(e.invalidation().state(StateMask::HOVER).anchors(), Reach::ANCESTORS);
        let list = e.invalidation().child_list().to_invalidation();
        assert!(list.anchors.contains(Reach::ANCESTORS | Reach::PARENT | Reach::PRECEDING_SIBLINGS));
    }

    #[test]
    fn shadow_rules_reach_slots_hosts_and_parts() {
        let e = engine("::slotted(.y) { color: red } .wrap slot::slotted(*) { color: red } \
            :host(.on) { color: red } :host(.dark) .inner { color: red } :host-context(.theme) b { color: red } \
            .x::part(label) { color: red } ::part(icon):hover { color: red }");
        assert_eq!(class(&e, "y").reach, Reach::SELF, "a slottable's own class");
        let wrap = class(&e, "wrap");
        assert!(wrap.reach.contains(Reach::DESCENDANTS | Reach::SLOT_ASSIGNEES));
        assert!(wrap.descendant_keys.contains(&Key::Tag("slot".into())), "only slots below lead to assignees");
        assert!(e.invalidation().slot_assignment().reach().contains(Reach::SLOT_ASSIGNEES));
        assert_eq!(class(&e, "on").reach, Reach::SELF);
        let dark = class(&e, "dark");
        assert_eq!(dark.reach, Reach::SHADOW_TREE);
        assert!(has_class_key(&dark.descendant_keys, "inner"));
        assert!(class(&e, "theme").reach.contains(Reach::HOST_CONTEXT));
        assert_eq!(class(&e, "x").reach, Reach::SELF | Reach::PARTS);
        assert_eq!(e.invalidation().attr("part").reach(), Reach::SELF);
        assert_eq!(e.invalidation().attr("exportparts").reach(), Reach::PARTS);
        assert_eq!(e.invalidation().state(StateMask::HOVER).reach(), Reach::SELF, "a part's own state");
    }

    #[test]
    fn has_slotted_follows_assignment_text_and_redistribution() {
        let e = engine("slot:has-slotted(.pic) + .caption { color: red } slot:has-slotted { outline: 1px solid }");
        let pic = class(&e, "pic");
        assert_eq!(pic.anchors, Reach::ASSIGNED_SLOT, "a slottable's class flips its slot");
        assert_eq!(pic.anchor_reach, Reach::NEXT_SIBLING, "the caption after a slot that flips");
        assert!(has_class_key(&pic.sibling_keys, "caption"));
        // Manual assignment, a slot rename, fallback or text slottables all change the
        // assigned nodes: the slot and what its match reaches restyle.
        let slots = e.invalidation().slot_assignment().reach();
        assert!(slots.contains(Reach::SELF | Reach::NEXT_SIBLING), "{slots:?}");
    }

    #[test]
    fn scope_roots_limits_and_nesting_reach_their_subtrees() {
        let e = engine("@scope (.root) to (.limit) { p { color: red } } \
            @scope (.outer) { @scope (.inner) to (.stop + .after) { b { color: red } } }");
        let subtree = Reach::SELF | Reach::DESCENDANTS;
        for name in ["root", "limit", "outer", "inner", "after"] {
            let inv = class(&e, name);
            assert!(inv.reach.contains(subtree) && inv.descendant_keys.is_any(), "{name}: {inv:?}");
        }
        let stop = class(&e, "stop");
        assert!(stop.reach.contains(Reach::NEXT_SIBLING | Reach::SIBLING_SUBTREES) && !stop.reach.contains(Reach::SELF), "{stop:?}");
        assert!(!e.invalidation().has_implicit_scope());
        assert!(engine("@scope { p { color: red } }").invalidation().has_implicit_scope(), "relocating its <style> moves the root");
    }

    #[test]
    fn nth_of_selectors_reach_the_siblings_whose_count_moves() {
        let e = engine("li:nth-child(2 of .x) { color: red } li:nth-last-child(1 of .y) { color: red } \
            :nth-last-child(2 of .z) span { color: red } li:last-child { color: red }");
        let x = class(&e, "x");
        assert!(x.reach.contains(Reach::SELF | Reach::FOLLOWING_SIBLINGS) && !x.reach.intersects(Reach::PRECEDING_SIBLINGS));
        let y = class(&e, "y");
        assert!(y.reach.contains(Reach::SELF | Reach::PRECEDING_SIBLINGS), "preceding siblings: {y:?}");
        let z = class(&e, "z");
        assert!(z.reach.contains(Reach::DESCENDANTS | Reach::SIBLING_SUBTREES | Reach::PRECEDING_SIBLINGS), "{z:?}");
        let list = e.invalidation().child_list().reach();
        assert!(list.contains(Reach::FOLLOWING_SIBLINGS | Reach::PRECEDING_SIBLINGS | Reach::SIBLING_SUBTREES));
    }

    #[test]
    fn hover_focus_and_control_states_follow_their_chains() {
        let e = engine(".menu:hover .item { color: red } form:focus-within { color: red } input:checked + label { color: red } \
            :disabled { color: gray } input:invalid { color: red } p:empty { display: none } :lang(fr) q { color: red }");
        let hover = e.invalidation().state(StateMask::HOVER).to_invalidation();
        assert_eq!(hover.reach, Reach::DESCENDANTS);
        assert!(has_class_key(&hover.descendant_keys, "item"));
        assert_eq!(e.invalidation().state(StateMask::FOCUS_WITHIN).reach(), Reach::SELF);
        let checked = e.invalidation().state(StateMask::CHECKED).to_invalidation();
        assert!(checked.reach.contains(Reach::NEXT_SIBLING), "{checked:?}");
        assert!(checked.sibling_keys.contains(&Key::Tag("label".into())));
        assert_eq!(e.invalidation().state(StateMask::DISABLED).reach(), Reach::SELF);
        assert!(e.invalidation().states(StateMask::FORM | StateMask::DISABLED).reach.contains(Reach::SELF));
        assert_eq!(e.invalidation().text_emptiness().anchors(), Reach::PARENT);
        assert!(e.invalidation().attr("LANG").reach().contains(Reach::DESCENDANTS), "lang inherits down");
        // A focus move flips :focus-within on the ancestors the chains do not share; removing
        // the focused subtree flips its whole old ancestry.
        let (old, new) = ([5, 4, 2, 1], [7, 6, 2, 1]);
        assert_eq!(chain_flips(&old, &new).collect::<Vec<_>>(), [5, 4, 7, 6]);
        assert_eq!(chain_flips(&old, &[]).collect::<Vec<_>>(), [5, 4, 2, 1]);
        assert_eq!(chain_flips(&old, &old).count(), 0);
    }

    #[test]
    fn container_dependencies_pass_nested_containers_for_named_queries() {
        let e = engine("@container outer (width > 400px) { .x { color: red } } \
            @container (width > 10px) { .y { color: red } } \
            @container style(--dark: 1) { .z { color: red } } \
            @container card style(--a: 1) { .w { color: red } } \
            @container bar scroll-state(stuck: top) { .v { color: red } } \
            .u { width: 10cqw }");
        let deps = e.invalidation().containers();
        assert!(deps.size_unnamed && deps.style_unnamed && deps.units);
        assert_eq!(deps.size_names, [Box::from("outer")]);
        let names = ["outer".to_string()];
        let size = ContainerChange { names: &names, size: true, ..Default::default() };
        assert_eq!(e.invalidation().container_reach(&size), ContainerReach::AllDescendants, "past the nearest size container");
        let other = ["inner".to_string()];
        let inner = ContainerChange { names: &other, size: true, ..Default::default() };
        assert_eq!(e.invalidation().container_reach(&inner), ContainerReach::NearestDescendants);
        let style = ContainerChange { style: true, ..Default::default() };
        assert_eq!(e.invalidation().container_reach(&style), ContainerReach::Children, "unnamed style() asks the parent");
        let card = ["card".to_string()];
        let card_style = ContainerChange { names: &card, style: true, ..Default::default() };
        assert_eq!(e.invalidation().container_reach(&card_style), ContainerReach::AllDescendants);
        let bar = ["bar".to_string()];
        let scroll = ContainerChange { names: &bar, scroll_state: true, ..Default::default() };
        assert_eq!(e.invalidation().container_reach(&scroll), ContainerReach::AllDescendants);
        let kind = ContainerChange { kind: true, ..Default::default() };
        assert_eq!(e.invalidation().container_reach(&kind), ContainerReach::AllDescendants);
        assert_eq!(engine(".a { color: red }").invalidation().container_reach(&size), ContainerReach::None);
    }

    #[test]
    fn index_follows_added_sheets_and_attr_functions() {
        let mut e = engine(".a { color: red }");
        assert!(e.invalidation().class("late").is_empty());
        e.add_author_stylesheet(parse_stylesheet(".late .b { color: red } [data-x] { content: attr(title) }"));
        assert_eq!(class(&e, "late").reach, Reach::DESCENDANTS);
        assert_eq!(e.invalidation().attr("data-x").reach(), Reach::SELF);
        assert_eq!(e.invalidation().attr("title").reach(), Reach::SELF, "attr() reads any attribute");
        let change = e.invalidation().class_change(["a", "x"], ["x", "late"]);
        assert!(change.reach.contains(Reach::SELF | Reach::DESCENDANTS));
        assert!(e.invalidation().id_change(Some("q"), Some("q")).reach.contains(Reach::SELF), "attr() again");
    }

    #[test]
    fn style_diff_ranks_damage() {
        use crate::restyle_damage::RestyleDamage as D;
        assert_eq!(StyleDiff::of_damage(D::empty()), StyleDiff::None);
        assert_eq!(StyleDiff::of_damage(D::COMPOSITE_OPACITY | D::COMPOSITE_TRANSFORM), StyleDiff::CompositorOnly);
        assert_eq!(StyleDiff::of_damage(D::REPAINT | D::COMPOSITE_OPACITY), StyleDiff::PaintOnly);
        assert_eq!(StyleDiff::of_damage(D::STACKING), StyleDiff::LayoutSelf);
        assert_eq!(StyleDiff::of_damage(D::RELAYOUT_SUBTREE | D::REPAINT), StyleDiff::LayoutSelf);
        assert_eq!(StyleDiff::of_damage(D::REBUILD_BOX | D::REPAINT), StyleDiff::BoxRebuild);
        let style = Arc::new(ComputedStyle::default());
        assert_eq!(StyleDiff::between(Some(&style), &style), StyleDiff::None);
        assert_eq!(StyleDiff::between(None, &style), StyleDiff::BoxRebuild);
        assert_eq!(StyleDiff::between(Some(&Arc::new(ComputedStyle::default())), &style), StyleDiff::None);
        assert!(StyleDiff::LayoutSelf > StyleDiff::PaintOnly);
    }

    #[test]
    fn key_sets_filter_elements() {
        use crate::ua::tests::El;
        let mut keys = KeySet::one(Key::Tag("LABEL".to_ascii_lowercase().into()));
        assert!(keys.matches(El("label")) && !keys.matches(El("input")));
        keys.union(&KeySet::one(Key::Class("x".into())));
        assert!(!keys.matches(El("input")) && keys.keys().len() == 2);
        keys.union(&KeySet::ANY);
        assert!(keys.is_any() && keys.matches(El("input")));
        assert!(!KeySet::default().matches(El("label")));
    }
}
