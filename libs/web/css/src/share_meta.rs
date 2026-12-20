#![forbid(unsafe_code)]
//! Read-only selector and declaration-block features of a rule set, for a caller that shares
//! one computed style between elements (a style sharing cache).
//!
//! Two elements with the same parent style, tag, classes, state and the attributes some
//! selector names match the same rules, with one exception set: the *revalidation rules*,
//! whose selectors read what those checks do not compare (sibling position and combinators,
//! `:has()`, `:empty`, `:lang()`, `:dir()`, `:target`, top-layer and validity state, `:scope`,
//! `@scope`). [`StyleEngine::revalidation_matches`] lists which of those match an element, so
//! the caller compares the lists. The features are built once per rule set, on first use.

use crate::bloom::AncestorBloom;
use crate::container::ContainerScope;
use crate::engine::{RuleSet, StyleEngine};
use crate::media_cache::matches_media;
use crate::selector::{Combinator, ComplexSelector, PseudoClass, PseudoElement, SelectorElement, SimpleSelector};
use crate::shorthand::BLOCK_HAS_SIBLING_FN;
use crate::{ComputedStyle, StyleScratch, Token, ViewportCtx};
use std::sync::Arc;

const F_ATTR_FN: u32 = 1 << 0;
const F_SIBLING_FN: u32 = 1 << 1;
const F_TARGET: u32 = 1 << 2;
const F_STYLE_QUERY: u32 = 1 << 3;
const F_SCOPE: u32 = 1 << 4;
const F_QUERY_PARENT_CUSTOM: u32 = 1 << 5;

/// The pseudo-elements an element's own style computation matches rules for.
const REVAL_PSEUDOS: [Option<PseudoElement>; 6] = [
    None,
    Some(PseudoElement::Marker),
    Some(PseudoElement::Before),
    Some(PseudoElement::After),
    Some(PseudoElement::FirstLetter),
    Some(PseudoElement::FirstLine),
];

/// What a style sharing cache reads of a rule set (or of an engine's `@scope` preludes).
#[derive(Debug, Default)]
pub(crate) struct RuleFeatures {
    /// Every `#id` any selector names, anywhere in it; sorted.
    ids: Vec<Box<str>>,
    /// Every attribute name (lowercase) any selector names, anywhere in it; sorted.
    attrs: Vec<Box<str>>,
    flags: u32,
    /// One bit per rule: its match needs revalidation.
    reval: Vec<u64>,
    any_reval: bool,
    /// Names were noted since the lists were last sorted ([`Self::sort_notes`]).
    unsorted: bool,
}

/// Visits the parts of selectors the features depend on.
struct Collect<'a> {
    f: &'a mut RuleFeatures,
    reval: bool,
}

impl Collect<'_> {
    fn complex(&mut self, s: &ComplexSelector) {
        if s.pseudo_element == Some(PseudoElement::SliderFill) {
            self.meter_attrs();
        }
        for c in &s.compounds {
            if matches!(c.combinator, Combinator::NextSibling | Combinator::SubsequentSibling) {
                self.reval = true;
            }
            c.simples.iter().for_each(|x| self.simple(x));
        }
        s.slotted.iter().flat_map(|c| &c.simples).for_each(|x| self.simple(x));
        s.part.iter().flat_map(|p| &p.state).for_each(|x| self.simple(x));
    }

    fn meter_attrs(&mut self) {
        self.f.attrs.extend(["min", "max", "low", "high", "value", "optimum"].map(Box::<str>::from));
    }

    fn simple(&mut self, s: &SimpleSelector) {
        match s {
            SimpleSelector::Id(id) => self.f.ids.push(id.as_str().into()),
            SimpleSelector::Attr { ns, name, .. } => {
                self.f.attrs.push(name.to_ascii_lowercase().into());
                self.reval |= !matches!(ns, crate::selector::NsPrefix::None);
            }
            SimpleSelector::Pseudo(p) | SimpleSelector::PostPseudo(p) => self.pseudo(p),
            SimpleSelector::Universal(ns) | SimpleSelector::Type(ns, _) => {
                self.reval |= !matches!(ns, crate::selector::NsPrefix::Any);
            }
            SimpleSelector::Class(_) => {}
        }
    }

    fn pseudo(&mut self, p: &PseudoClass) {
        use PseudoClass as P;
        match p {
            P::Not(l) | P::Is(l) | P::Where(l) => l.selectors.iter().for_each(|s| self.complex(s)),
            P::NthChild { of, .. } | P::NthLastChild { of, .. } => {
                self.reval = true;
                of.iter().flat_map(|l| &l.selectors).for_each(|s| self.complex(s));
            }
            P::Has(rel) => {
                self.reval = true;
                rel.iter().for_each(|r| self.complex(&r.selector));
            }
            P::Host(c) => c.iter().flat_map(|c| &c.simples).for_each(|x| self.simple(x)),
            P::HasSlotted(list) => {
                self.reval = true;
                list.iter().flat_map(|l| &l.selectors).for_each(|s| self.complex(s));
            }
            P::HostContext(c) => {
                self.reval = true;
                c.simples.iter().for_each(|x| self.simple(x));
            }
            P::Target => {
                self.f.flags |= F_TARGET;
                self.reval = true;
            }
            P::LinkTo(_) => self.f.attrs.push("href".into()),
            P::Open => self.f.attrs.push("open".into()),
            P::Meter(_) => self.meter_attrs(),
            P::FirstChild | P::LastChild | P::OnlyChild | P::FirstOfType | P::LastOfType | P::OnlyOfType
            | P::NthOfType { .. } | P::NthLastOfType { .. } | P::Empty | P::Lang(_) | P::Dir(_) | P::Scope | P::Root
            | P::Modal | P::PopoverOpen | P::Fullscreen | P::AnimatedImage | P::TargetCurrent | P::TargetBefore | P::TargetAfter | P::SearchCurrent(_)
            | P::FocusWithin | P::Valid | P::Invalid | P::ReadOnly | P::ReadWrite | P::Required | P::Optional
            | P::PlaceholderShown | P::Indeterminate | P::Default | P::InRange | P::OutOfRange | P::CustomState(_) => self.reval = true,
            // The element's own state, which the caller compares (`PseudoState`, the DOM state bits).
            P::Hover | P::Active | P::Focus | P::FocusVisible | P::Checked | P::Disabled | P::Enabled | P::Link | P::Visited
            | P::AnyLink | P::RelativeLink | P::RelativeVisited | P::Defined | P::Heading(_) | P::HighlightName(_) | P::Never => {}
        }
    }
}

/// True when `tokens` call `attr()`: the value reads the element's attributes.
pub(crate) fn has_attr_fn(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("attr")))
}

impl RuleFeatures {
    fn of(set: &RuleSet) -> Self {
        let mut f = Self { reval: vec![0; set.rules.len().div_ceil(64)], ..Self::default() };
        for (i, rule) in set.rules.iter().enumerate() {
            let mut c = Collect { f: &mut f, reval: rule.scope != 0 };
            c.complex(&rule.selector);
            if c.reval {
                f.reval[i / 64] |= 1 << (i % 64);
                f.any_reval = true;
            }
            let block = &rule.block;
            if block.flags & BLOCK_HAS_SIBLING_FN != 0 {
                f.flags |= F_SIBLING_FN;
            }
            if block.normal.iter().chain(&block.important).any(|p| has_attr_fn(p.tokens())) {
                f.flags |= F_ATTR_FN;
            }
        }
        f.finish();
        f
    }

    fn finish(&mut self) {
        for list in [&mut self.ids, &mut self.attrs] {
            list.sort_unstable();
            list.dedup();
            list.shrink_to_fit();
        }
    }

    /// Notes the selectors of an `@scope` prelude; [`Self::sort_notes`] makes them searchable.
    pub(crate) fn note_selectors<'a>(&mut self, selectors: impl Iterator<Item = &'a ComplexSelector>) {
        self.flags |= F_SCOPE;
        for s in selectors {
            Collect { f: self, reval: false }.complex(s);
        }
        self.unsorted = true;
    }

    /// Sorts the names noted since the last call: once per sheet, not once per prelude.
    pub(crate) fn sort_notes(&mut self) {
        if std::mem::take(&mut self.unsorted) {
            self.finish();
        }
    }

    /// Notes a `@container` rule, with or without a `style()` query.
    pub(crate) fn note_container(&mut self, style_query: bool, compares_parent_values: bool) {
        if style_query {
            self.flags |= F_STYLE_QUERY;
        }
        if compares_parent_values {
            self.flags |= F_QUERY_PARENT_CUSTOM;
        }
    }

    fn has_id(&self, id: &str) -> bool {
        self.ids.binary_search_by(|x| (**x).cmp(id)).is_ok()
    }

    /// Takes an element's attribute name, mixed case in an XML document.
    fn has_attr(&self, name: &str) -> bool {
        self.attrs.binary_search_by(|x| x.bytes().cmp(name.bytes().map(|b| b.to_ascii_lowercase()))).is_ok()
    }

    #[inline]
    fn needs_reval(&self, rule: u32) -> bool {
        self.reval.get(rule as usize / 64).is_some_and(|w| w & (1 << (rule % 64)) != 0)
    }
}

impl RuleSet {
    pub(crate) fn features(&self) -> &RuleFeatures {
        self.features.get_or_init(|| Arc::new(RuleFeatures::of(self)))
    }

    /// True when a selector names `#id` (anywhere, `:not()` and `:has()` included).
    pub fn has_id_selector(&self, id: &str) -> bool {
        self.features().has_id(id)
    }

    /// True when a selector names the attribute `lower_name` (lowercase), anywhere.
    pub fn has_attr_selector(&self, lower_name: &str) -> bool {
        self.features().has_attr(lower_name)
    }

    /// The attribute names (lowercase) the selectors name.
    pub fn selector_attr_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.features().attrs.iter().map(|a| &**a)
    }

    /// True when a declaration calls `attr()`, reading the element's attributes.
    pub fn has_attr_fn(&self) -> bool {
        self.features().flags & F_ATTR_FN != 0
    }

    /// True when a declaration calls `sibling-index()`, `sibling-count()`, `random()` or `random-item()`.
    pub fn has_sibling_fn(&self) -> bool {
        self.features().flags & F_SIBLING_FN != 0
    }

    /// True when some rule's match needs [`StyleEngine::revalidation_matches`].
    pub fn has_revalidation_rules(&self) -> bool {
        self.features().any_reval
    }
}

/// One revalidation match: `source << 40 | pseudo slot << 32 | rule index`, and the scope proximity.
pub type RevalMatch = (u64, u32);

impl StyleEngine {
    /// True when the engine's selectors (rules, presentational hints, `@scope` preludes) name `#id`.
    pub fn has_id_selector(&self, id: &str) -> bool {
        self.rules.has_id_selector(id) || self.pres_hints.has_id_selector(id) || self.share_extra.has_id(id)
    }

    /// True when the engine's selectors name the attribute `lower_name` (lowercase).
    pub fn has_attr_selector(&self, lower_name: &str) -> bool {
        self.rules.has_attr_selector(lower_name)
            || self.pres_hints.has_attr_selector(lower_name)
            || self.share_extra.has_attr(lower_name)
    }

    /// True when a declaration or a registered initial value of the engine calls `attr()`.
    /// Declared custom values are substituted on the element that declares them, so a
    /// parent's custom properties carry an unresolved `attr()` only from a registered initial
    /// value, and a pass's engines share the document's registrations (shadow trees adopt
    /// them): this also covers what a parent's map can hand its children.
    pub fn has_attr_fn(&self) -> bool {
        self.rules.has_attr_fn() || self.pres_hints.has_attr_fn() || self.registry.has_attr_fn()
    }

    /// True when a declaration, a registered initial value or a `@container` condition reads
    /// the element's sibling position (`sibling-index()`, `sibling-count()`) or its identity
    /// (`random()`).
    pub fn has_sibling_fn(&self) -> bool {
        self.rules.has_sibling_fn() || self.pres_hints.has_sibling_fn() || self.registry.has_sibling_fn()
            || self.has_dynamic_container_queries()
    }

    /// True when a selector uses `:target`.
    pub fn has_target_pseudo(&self) -> bool {
        (self.rules.features().flags | self.pres_hints.features().flags | self.share_extra.flags) & F_TARGET != 0
    }

    /// True when the engine has `@scope` rules.
    pub fn has_scopes(&self) -> bool {
        self.share_extra.flags & F_SCOPE != 0
    }

    /// True when a `@container` rule queries `style()`, which reads the parent element.
    pub fn has_style_queries(&self) -> bool {
        self.share_extra.flags & F_STYLE_QUERY != 0
    }

    pub(crate) fn compares_parent_values(&self) -> bool {
        self.share_extra.flags & F_QUERY_PARENT_CUSTOM != 0
    }

    /// True while the selector profiler counts matching work per rule.
    pub fn is_selector_profiling(&self) -> bool {
        self.selector_profile.is_some()
    }

    /// True when some rule of the engine or of `hints` needs [`Self::revalidation_matches`].
    pub fn has_revalidation_rules(&self, hints: Option<&RuleSet>) -> bool {
        self.rules.has_revalidation_rules()
            || self.pres_hints.has_revalidation_rules()
            || hints.is_some_and(RuleSet::has_revalidation_rules)
    }

    /// Lists in `out`, sorted, the revalidation rules that match `el` or its `::marker`,
    /// `::before`, `::after`, `::first-letter`, `::first-line` and control parts (with their scope proximity),
    /// tested exactly as the cascade tests them (media, container conditions, `style()`
    /// queries answered for `el` and its `parent` style, the ancestor filter, `@scope`). Two
    /// elements that pass a sharing cache's other checks have the same matched rules when
    /// their lists are equal. (The `::marker`, `::before` and `::after` cascades answer their
    /// `style()` queries from the element's own style, which equal inputs share.)
    #[allow(clippy::too_many_arguments)]
    pub fn revalidation_matches<E: SelectorElement>(
        &self, el: E, parent: Option<&ComputedStyle>, hints: Option<&RuleSet>, vp: ViewportCtx,
        containers: ContainerScope<'_>, bloom: Option<&AncestorBloom>, scratch: &mut StyleScratch,
        out: &mut Vec<RevalMatch>,
    ) {
        out.clear();
        let queries = containers.queries(vp, parent, el.parent_element().or_else(|| el.shadow_host_above()));
        let sources = [Some(&self.rules), Some(&self.pres_hints), hints];
        let control: &[Option<PseudoElement>] = match el.local_name() {
            "input" => &[Some(PseudoElement::Checkmark)],
            "meter" | "progress" => &[Some(PseudoElement::SliderTrack), Some(PseudoElement::SliderFill)],
            _ => &[],
        };
        for (source, set) in sources.into_iter().enumerate() {
            let Some(set) = set.filter(|s| s.has_revalidation_rules()) else { continue };
            let features = set.features();
            for (slot, pseudo) in REVAL_PSEUDOS.into_iter().chain(control.iter().copied()).enumerate() {
                // Hints cascade for the element alone.
                if source != 0 && pseudo.is_some() {
                    break;
                }
                set.candidates(el, pseudo, scratch);
                let bits = self.media.bits(vp, &mut scratch.media);
                for &i in &scratch.candidates {
                    if !features.needs_reval(i) {
                        continue;
                    }
                    let (r, h) = (&set.rules[i as usize], set.rules_hot[i as usize]);
                    if (h.has_conditions() || pseudo.is_some())
                        && !(matches_media(bits, r.media) && self.container_matches(r.container, queries)
                            && (pseudo.is_none() || r.selector.matches_post_pseudo_state(scratch.pseudo_state)))
                    {
                        continue;
                    }
                    if h.has_hashes() && bloom.is_some_and(|b| !b.might_contain_hashes(h.hashes)) {
                        continue;
                    }
                    let proximity = if source == 0 {
                        self.match_rule_scope(r, el, Some(&mut scratch.nth_cache))
                    } else {
                        r.selector.matches_in_scope_cached(el, None, Some(&mut scratch.nth_cache)).then_some(u32::MAX)
                    };
                    if let Some(p) = proximity {
                        out.push(((source as u64) << 40 | (slot as u64) << 32 | u64::from(i), p));
                    }
                }
            }
        }
        out.sort_unstable();
    }
}

#[cfg(test)]
mod tests {
    use crate::{parse_stylesheet, StyleEngine};

    #[test]
    fn scope_prelude_names_are_sorted_once_per_sheet_and_searchable() {
        let sheet = |ids: std::ops::Range<usize>| {
            ids.map(|i| format!("@scope (#s{i}) to ([data-end{i}]) {{ p {{ color: red }} }}")).collect::<String>()
        };
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(&sheet(0..40)));
        let named = |e: &StyleEngine, i: usize| e.has_id_selector(&format!("s{i}")) && e.has_attr_selector(&format!("data-end{i}"));
        assert!(engine.has_scopes() && !engine.share_extra.unsorted && (0..40).all(|i| named(&engine, i)));
        assert!(!engine.has_id_selector("s40"));
        // A later sheet repeats a name and adds others: the lists stay sorted and duplicate-free.
        engine.add_author_stylesheet(parse_stylesheet(&sheet(39..80)));
        assert!((0..80).all(|i| named(&engine, i)));
        assert_eq!((engine.share_extra.ids.len(), engine.share_extra.attrs.len()), (80, 80));
    }
}
