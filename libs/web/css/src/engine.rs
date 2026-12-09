#![forbid(unsafe_code)]
//! The style engine: rule sets indexed by bucket, cascade layers and the
//! entry points that compute an element's style.


use crate::bloom::AncestorBloom;
use crate::devtools_rules::{RuleOriginKind, SelectorProfile};
use crate::container::{ContainerQuery, ContainerScope};
use crate::parser::{
    parse_stylesheet, CssRule, Declaration, FontFaceRule, KeyframesRule,
    Stylesheet,
};
use crate::scoping::ShadowStyleCtx;
use crate::selector::{
    parse_selector_str, ComplexSelector, CssError, PseudoClass, PseudoElement, SelectorElement, SimpleSelector,
};
use crate::shorthand::*;
use crate::style::*;
use crate::ua::UA_STYLESHEET;
use crate::fast_hash::FastMap;
use crate::font_face::AhemFaceSpec;
use crate::media_cache::MediaEvalCache;
use crate::scratch::StyleScratch;
use std::borrow::Cow;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Origin {
    UserAgent,
    PresentationalHint,
    Author,
}

pub(crate) struct ScopeEntry {
    pub(crate) parent: u32,
    pub(crate) start: Option<crate::selector::SelectorList>,
    pub(crate) end: Option<crate::selector::SelectorList>,
}

#[derive(Clone)]
pub(crate) struct Rule {
    pub(crate) selector: ComplexSelector,
    pub(crate) origin: Origin,
    pub(crate) order: u32,
    pub(crate) block: Arc<Block>,
    /// 0, or one more than the index of the rule's media query chain.
    pub(crate) media: u32,
    /// Zero, or the one-based index of the nearest enclosing container query.
    pub(crate) container: u32,
    /// The rule's node in `StyleEngine::layers`; 0 is unlayered.
    pub(crate) layer: u32,
    /// Zero, or the one-based index of the nearest enclosing `@scope` rule.
    pub(crate) scope: u32,
    /// The rule's sheet in `StyleEngine::sheet_sources`; 0 is the user-agent sheet.
    pub(crate) sheet_source_idx: u32,
}

impl Rule {
    #[allow(clippy::too_many_arguments)]
    fn new(
        selector: ComplexSelector,
        origin: Origin,
        order: u32,
        block: Arc<Block>,
        media: u32,
        container: u32,
        layer: u32,
        scope: u32,
    ) -> Self {
        Self { selector, origin, order, block, media, container, layer, scope, sheet_source_idx: 0 }
    }
}

pub(crate) const HOT_BUCKET_MATCH: u32 = 1 << 2;
pub(crate) const HOT_MEDIA: u32 = 1 << 3;
pub(crate) const HOT_CONTAINER: u32 = 1 << 4;
pub(crate) const HOT_SCOPE: u32 = 1 << 5;

/// What candidate matching reads of a rule, kept beside `RuleSet::rules` (index for index) so
/// rejecting or bucket-matching a candidate touches 16 bytes, four rules to a cache line.
/// `order` stays on the cold `Rule`, read only to sort the matched rules.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RuleHot {
    /// Up to 4 packed 24-bit hashes of strict-ancestor requirements (`0` = empty slot).
    pub(crate) hashes: [u32; 3],
    /// Bits 0..2 `Origin`; `HOT_BUCKET_MATCH`, `HOT_MEDIA`, `HOT_CONTAINER`, `HOT_SCOPE`.
    pub(crate) meta: u32,
}

const _: () = assert!(std::mem::size_of::<RuleHot>() == 16);

impl RuleHot {
    pub(crate) fn of(rule: &Rule, in_host_rules: bool) -> Self {
        let s = &rule.selector;
        // The `ElementBuckets` key proves the whole selector: one unscoped compound that is
        // exactly a type (any namespace), an ID or a class, with no pseudo-element. Each bucket
        // is looked up by that exact name (`local_name` lowercased, `id()`, the `class` tokens),
        // as the matcher compares it. Host, slotted and part rules never take this path: the
        // featureless host they match has no type, ID or class of its own.
        let bucket_is_match = !in_host_rules && rule.scope == 0 && s.pseudo_element.is_none() && s.part.is_none()
            && s.slotted.is_none() && s.compounds.len() == 1 && !s.has_post_pseudo()
            && matches!(s.compounds[0].simples.as_slice(),
                [SimpleSelector::Type(crate::selector::NsPrefix::Any, _)] | [SimpleSelector::Id(_)] | [SimpleSelector::Class(_)]);
        let mut meta = rule.origin as u32;
        if bucket_is_match { meta |= HOT_BUCKET_MATCH; }
        if rule.media != 0 { meta |= HOT_MEDIA; }
        if rule.container != 0 { meta |= HOT_CONTAINER; }
        if rule.scope != 0 { meta |= HOT_SCOPE; }
        Self { hashes: AncestorBloom::pack_selector_hashes(s), meta }
    }

    /// The selector requires some tag, ID or class on a strict ancestor.
    #[inline(always)]
    pub(crate) fn has_hashes(self) -> bool { self.hashes != [0; 3] }

    /// The bucket that found the rule proves its selector (unscoped, no pseudo-element).
    #[inline(always)]
    pub(crate) fn bucket_is_match(self) -> bool { self.meta & HOT_BUCKET_MATCH != 0 }

    /// A media or container condition to test on the cold rule.
    #[inline(always)]
    pub(crate) fn has_conditions(self) -> bool { self.meta & (HOT_MEDIA | HOT_CONTAINER) != 0 }
}

/// A sheet rule's prepared block. Rules live as long as their sheet, so its storage is
/// exact-fit; transient inline blocks skip the reallocation.
fn sheet_block(decls: &[Declaration]) -> Arc<Block> {
    let mut block = prepare_block(decls);
    block.normal.shrink_to_fit();
    block.important.shrink_to_fit();
    Arc::new(block)
}

/// A bucket's rule indices. Most class and ID buckets hold one rule, kept without a heap block.
#[derive(Clone, Debug)]
enum RuleList {
    Inline(u32),
    Many(Vec<u32>),
}

impl RuleList {
    fn add(map: &mut FastMap<String, RuleList>, key: String, index: u32) {
        map.entry(key).and_modify(|list| match list {
            Self::Inline(first) => *list = Self::Many(vec![*first, index]),
            Self::Many(v) => v.push(index),
        }).or_insert(Self::Inline(index));
    }

    fn shrink_to_fit(&mut self) {
        if let Self::Many(v) = self { v.shrink_to_fit(); }
    }

    #[inline]
    fn as_slice(&self) -> &[u32] {
        match self {
            Self::Inline(index) => std::slice::from_ref(index),
            Self::Many(v) => v,
        }
    }
}

/// A static subject key extracted from a compound selector for bucketed lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubjectKey {
    Id(String),
    Class(String),
    /// `(lowercase_attr_name, optional_lowercase_tag)`
    Attr(String, Option<String>),
    Tag(String),
    Root,
}

fn plain_subject_key(simples: &[SimpleSelector]) -> Option<SubjectKey> {
    let mut id: Option<&String> = None;
    let mut class: Option<&String> = None;
    let mut attr: Option<&String> = None;
    let mut tag: Option<&String> = None;
    let mut is_root = false;
    for s in simples {
        match s {
            SimpleSelector::Id(v) if id.is_none() => id = Some(v),
            SimpleSelector::Class(v) if class.is_none() => class = Some(v),
            SimpleSelector::Attr { name, .. } if attr.is_none() => attr = Some(name),
            SimpleSelector::Type(_, v) if tag.is_none() => tag = Some(v),
            SimpleSelector::Pseudo(PseudoClass::Root) => is_root = true,
            _ => {}
        }
    }
    if let Some(id) = id {
        Some(SubjectKey::Id(id.clone()))
    } else if let Some(class) = class {
        Some(SubjectKey::Class(class.clone()))
    } else if let Some(attr) = attr {
        Some(SubjectKey::Attr(attr.to_ascii_lowercase(), tag.map(|t| t.to_ascii_lowercase())))
    } else if let Some(tag) = tag {
        Some(SubjectKey::Tag(tag.to_ascii_lowercase()))
    } else if is_root {
        Some(SubjectKey::Root)
    } else {
        None
    }
}

/// Extracts static bucket keys for `subject`, unwrapping non-negated `:is()`/`:where()`
/// functional selectors when every matchable branch yields a key. Returns `false` if the
/// selector must be placed in the universal bucket.
pub fn extract_subject_keys(subject: &[SimpleSelector], out: &mut Vec<SubjectKey>) -> bool {
    if let Some(k) = plain_subject_key(subject) {
        out.push(k);
        return true;
    }
    for s in subject {
        let SimpleSelector::Pseudo(PseudoClass::Is(list) | PseudoClass::Where(list)) = s else { continue };
        let mut keys = Vec::new();
        let mut any_branch = false;
        let mut all_keyed = true;
        for branch in &list.selectors {
            // A pseudo-element inside `:is()`/`:where()` never matches (selector_match.rs:90).
            if branch.pseudo_element.is_some() {
                continue;
            }
            any_branch = true;
            if !branch.compounds.first().is_some_and(|c| extract_subject_keys(&c.simples, &mut keys)) {
                all_keyed = false;
                break;
            }
        }
        if any_branch && all_keyed {
            out.extend(keys);
            return true;
        }
    }
    false
}

/// Rules keyed by the most selective subject simple selector (id > class > attr > tag > root > universal).
#[derive(Clone, Default)]
struct ElementBuckets {
    by_id: FastMap<String, RuleList>,
    by_class: FastMap<String, RuleList>,
    by_tag: FastMap<String, RuleList>,
    by_attr_tag: FastMap<String, Vec<(String, usize)>>,
    by_attr_any: Vec<(String, usize)>,
    by_attr_any_map: FastMap<String, RuleList>,
    root: Vec<u32>,
    universal: Vec<u32>,
}

impl ElementBuckets {
    fn insert(&mut self, subject: &[SimpleSelector], index: u32) {
        let mut keys = Vec::new();
        if !extract_subject_keys(subject, &mut keys) {
            self.universal.push(index);
            return;
        }
        for key in keys {
            match key {
                SubjectKey::Id(id) => RuleList::add(&mut self.by_id, id, index),
                SubjectKey::Class(class) => RuleList::add(&mut self.by_class, class, index),
                SubjectKey::Attr(attr, Some(tag)) => {
                    self.by_attr_tag.entry(tag).or_default().push((attr, index as usize));
                }
                SubjectKey::Attr(attr, None) => {
                    self.by_attr_any.push((attr.clone(), index as usize));
                    RuleList::add(&mut self.by_attr_any_map, attr, index);
                }
                SubjectKey::Tag(tag) => RuleList::add(&mut self.by_tag, tag, index),
                SubjectKey::Root => self.root.push(index),
            }
        }
    }

    fn shrink_to_fit(&mut self) {
        for map in [&mut self.by_id, &mut self.by_class, &mut self.by_tag, &mut self.by_attr_any_map] {
            map.shrink_to_fit();
            map.values_mut().for_each(RuleList::shrink_to_fit);
        }
        self.by_attr_tag.shrink_to_fit();
        self.by_attr_tag.values_mut().for_each(Vec::shrink_to_fit);
        self.by_attr_any.shrink_to_fit();
        self.root.shrink_to_fit();
        self.universal.shrink_to_fit();
    }

    fn candidates<E: SelectorElement>(&self, el: E, out: &mut StyleScratch) {
        if !self.by_id.is_empty() {
            if let Some(indices) = el.id().and_then(|id| self.by_id.get(id)) { out.add_candidates(indices.as_slice()); }
        }
        if !self.by_class.is_empty() {
            for class in el.attr("class").unwrap_or("").split_ascii_whitespace() {
                if let Some(indices) = self.by_class.get(class) {
                    out.add_candidates(indices.as_slice());
                }
            }
        }
        let name = el.local_name();
        let tag = if name.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(name.to_ascii_lowercase())
        } else {
            Cow::Borrowed(name)
        };
        if let Some(indices) = self.by_tag.get(tag.as_ref()) {
            out.add_candidates(indices.as_slice());
        }
        if let Some(tagged) = self.by_attr_tag.get(tag.as_ref()) {
            for group in tagged.chunk_by(|a, b| a.0 == b.0) {
                if el.attr_any_ns(&group[0].0).is_some() {
                    for (_, index) in group { out.add_candidate(*index as u32); }
                }
            }
        }
        if !self.by_attr_any_map.is_empty() {
            let map = &self.by_attr_any_map;
            let used_fast = el.each_attr_name(|raw| {
                let key = if raw.bytes().any(|b| b.is_ascii_uppercase()) {
                    Cow::Owned(raw.to_ascii_lowercase())
                } else {
                    Cow::Borrowed(raw)
                };
                if let Some(indices) = map.get(key.as_ref()) {
                    out.add_candidates(indices.as_slice());
                }
            });
            if !used_fast {
                for group in self.by_attr_any.chunk_by(|a, b| a.0 == b.0) {
                    // A wildcard namespace can match even when the ordinary lookup misses.
                    // Full matching checks the selector's actual namespace and value.
                    if el.attr_any_ns(&group[0].0).is_some() {
                        for (_, index) in group { out.add_candidate(*index as u32); }
                    }
                }
            }
        }
        if !self.root.is_empty() && el.is_root() {
            out.add_candidates(&self.root);
        }
        out.add_candidates(&self.universal);
    }

}

/// Style rules indexed by the id, class, tag, or attribute their subject compound names,
/// with pseudo-element rules partitioned into dedicated buckets so element matching
/// never scans pseudo-element rules (and vice versa).
/// `:host` and `::slotted()` rules sit in buckets of their own, which only
/// the scoped cascade of a shadow tree's host or slottables reads.
/// A clone shares every rule's declaration block (`Arc<Block>`).
#[derive(Clone, Default)]
pub struct RuleSet {
    pub(crate) rules: Vec<Rule>,
    /// `RuleHot` of each rule in `rules`, index for index; `insert` is the one writer of both.
    pub(crate) rules_hot: Vec<RuleHot>,
    normal: ElementBuckets,
    pseudo: [Option<Box<ElementBuckets>>; PseudoElement::Other as usize + 1],
    pub(crate) host_rules: Vec<u32>,
    pub(crate) slotted_rules: Vec<u32>,
    pub(crate) part_rules: Vec<u32>,
    pub(crate) pseudo_mask: u32,
    pub(crate) has_other_pseudo: bool,
    pub(crate) ahem_font_faces: Vec<AhemFaceSpec>,
    pub(crate) other_font_faces: Vec<AhemFaceSpec>,
}

impl RuleSet {
    /// Index the style rules representing HTML presentational hints. They
    /// cascade between UA declarations and the first author rule.
    pub fn from_presentational_hints(sheet: Stylesheet) -> Self {
        let mut set = Self::default();
        for rule in sheet.rules {
            let CssRule::Style(style) = rule else { continue };
            let block = sheet_block(&style.declarations);
            for selector in style.selectors.selectors {
                let order = set.rules.len() as u32;
                set.insert(Rule::new(selector, Origin::Author, order, block.clone(), 0, 0, 0, 0), false);
            }
        }
        set.shrink_to_fit();
        set
    }

    /// Exact-fit storage for an index that takes no more rules.
    fn shrink_to_fit(&mut self) {
        self.rules.shrink_to_fit();
        self.rules_hot.shrink_to_fit();
        self.normal.shrink_to_fit();
        self.pseudo.iter_mut().flatten().for_each(|b| b.shrink_to_fit());
        for list in [&mut self.host_rules, &mut self.slotted_rules, &mut self.part_rules] { list.shrink_to_fit(); }
        self.ahem_font_faces.shrink_to_fit();
        self.other_font_faces.shrink_to_fit();
    }

    /// Number of (selector, declaration block) pairs.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    fn insert(&mut self, mut rule: Rule, host_scope: bool) {
        let index = self.rules.len() as u32;
        // Rules live as long as their sheet: keep their selector storage exact-fit.
        rule.selector.compounds.shrink_to_fit();
        for compound in rule.selector.compounds.iter_mut().chain(rule.selector.slotted.as_mut()) {
            compound.simples.shrink_to_fit();
        }
        if let Some(pseudo) = rule.selector.pseudo_element {
            self.pseudo_mask |= pseudo.mask();
            self.has_other_pseudo |= pseudo == PseudoElement::Other;
        }
        let subject = &rule.selector.compounds[0].simples;
        let host = subject.iter().any(|s| matches!(s, SimpleSelector::Pseudo(PseudoClass::Host(_))));
        let mut in_host_rules = false;
        if rule.selector.part.is_some() {
            self.part_rules.push(index);
        } else if rule.selector.slotted.is_some() {
            self.slotted_rules.push(index);
        } else {
            // A functional selector can match the host through one arm and ordinary elements through another.
            in_host_rules = host || rule.selector.may_match_shadow_host(host_scope);
            if in_host_rules { self.host_rules.push(index); }
            if !host {
                if let Some(pe) = rule.selector.pseudo_element {
                    self.pseudo[pe as usize].get_or_insert_with(Default::default).insert(subject, index);
                } else {
                    self.normal.insert(subject, index);
                }
            }
        }
        self.rules_hot.push(RuleHot::of(&rule, in_host_rules));
        self.rules.push(rule);
    }

    /// The rules that can match `el` (for normal elements when `pseudo` is `None`,
    /// or for the specific pseudo-element `pe` when `Some(pe)`).
    pub(crate) fn candidates<E: SelectorElement>(&self, el: E, pseudo: Option<PseudoElement>, out: &mut StyleScratch) {
        out.start_candidates(self.len());
        match pseudo {
            None => self.normal.candidates(el, out),
            Some(pe) => {
                if let Some(buckets) = &self.pseudo[pe as usize] {
                    buckets.candidates(el, out);
                }
                // `::scroll-button(*)` and the forms naming the same button cascade together.
                let aliases = crate::carousel_props::alias_mask(pe, out.pseudo_alias_mask) & self.pseudo_mask;
                if aliases != 0 {
                    for (i, buckets) in self.pseudo.iter().enumerate() {
                        if aliases & (1 << i) != 0 {
                            if let Some(buckets) = buckets { buckets.candidates(el, out); }
                        }
                    }
                }
            }
        }
    }
}

/// Computes styles: the UA sheet plus the author sheets, bucketed for lookup.
pub struct StyleEngine {
    pub(crate) rules: RuleSet,
    /// Dynamic HTML/SVG presentational hints (`width`, `height`, `frameborder`, `wrap`),
    /// stored separately so updating them never rebuilds author sheets, layers, media or caches.
    pub(crate) pres_hints: RuleSet,
    pub(crate) media: MediaEvalCache,
    containers: Vec<ContainerQuery>,
    dynamic_containers: bool,
    scopes: Vec<ScopeEntry>,
    pub(crate) initial: ComputedStyle,
    pub(crate) font_units: crate::font_units::FontUnitIndex,
    font_faces: Vec<FontFaceRule>,
    keyframes: Vec<(KeyframesRule, u32)>,
    property_rules: Vec<(crate::registered::PropertyRule, u32)>,
    layers: crate::scoping::LayerTree,
    /// Cascade order of each layer node (`LayerTree::compute_ranks`).
    pub(crate) layer_ranks: Vec<u32>,
    /// The registered custom properties: `@property` rules and script registrations.
    pub(crate) registry: crate::registered::Registry,
    /// Where each added sheet came from, in the order added; entry 0 is the user-agent sheet.
    pub(crate) sheet_sources: Vec<RuleOriginKind>,
    /// The text of each media chain (`Rule::media - 1`) and the dotted name of each layer node.
    pub(crate) media_texts: Vec<String>,
    pub(crate) layer_names: Vec<String>,
    /// Per-rule matching counters, present only while the selector profiler is armed.
    pub(crate) selector_profile: Option<Mutex<SelectorProfile>>,
}

impl Default for StyleEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl StyleEngine {
    /// An engine holding only the built-in HTML user-agent sheet. The sheet is parsed and
    /// indexed once per process (`crate::ua::ua_rules`); each engine clones that index, sharing
    /// every declaration block with the other engines.
    pub fn new() -> Self {
        let mut engine = Self::without_ua();
        engine.rules = crate::ua::ua_rules().clone();
        engine
    }

    /// An engine with no rules at all, not even the user-agent sheet.
    fn without_ua() -> Self {
        Self {
            rules: RuleSet::default(),
            pres_hints: RuleSet::default(),
            media: MediaEvalCache::default(),
            containers: Vec::new(),
            dynamic_containers: false,
            scopes: Vec::new(),
            initial: ComputedStyle::default(),
            font_units: Default::default(),
            font_faces: Vec::new(),
            keyframes: Vec::new(),
            property_rules: Vec::new(),
            layers: crate::scoping::LayerTree::new(),
            layer_ranks: vec![0],
            registry: Default::default(),
            sheet_sources: vec![RuleOriginKind::UserAgent],
            media_texts: Vec::new(),
            layer_names: Vec::new(),
            selector_profile: None,
        }
    }

    /// The user-agent sheet's rule index, built from `UA_STYLESHEET` by the ordinary path. The
    /// sheet holds style rules only, so the index is the engine's whole state.
    pub(crate) fn index_ua_sheet() -> RuleSet {
        let mut engine = Self::without_ua();
        engine.add_rules(parse_stylesheet(UA_STYLESHEET).rules, Origin::UserAgent, 0, 0, 0, 0);
        assert!(engine.media_texts.is_empty() && engine.containers.is_empty() && engine.scopes.is_empty()
            && engine.font_faces.is_empty() && engine.keyframes.is_empty() && engine.property_rules.is_empty()
            && engine.layer_names.is_empty() && engine.layers.compute_ranks().len() == 1
            && engine.registry.is_empty() && !engine.dynamic_containers,
            "UA_STYLESHEET must hold style rules only: StyleEngine::new shares just its rule index");
        let mut rules = engine.rules;
        rules.shrink_to_fit();
        rules
    }

    /// Adds an author sheet after those already added. Its `@import` rules
    /// are the caller's to fetch and add first. Its DevTools source is
    /// `InlineStyleTag(n)`, `n` counting the author sheets from zero, until
    /// `set_sheet_source` names a better one.
    pub fn add_author_stylesheet(&mut self, sheet: Stylesheet) {
        let ordinal = self.sheet_sources.len() - 1;
        self.add_author_stylesheet_with_source(sheet, RuleOriginKind::InlineStyleTag(ordinal));
    }

    /// `add_author_stylesheet`, naming where the sheet came from for DevTools.
    pub fn add_author_stylesheet_with_source(&mut self, sheet: Stylesheet, source: RuleOriginKind) {
        let origin = if source == RuleOriginKind::PresentationalHint { Origin::PresentationalHint } else { Origin::Author };
        self.sheet_sources.push(source);
        self.add_rules(sheet.rules, origin, 0, 0, 0, 0);
        self.layer_ranks = self.layers.compute_ranks();
        self.rebuild_registry_for_layers();
    }

    fn rebuild_registry_for_layers(&mut self) {
        if self.property_rules.is_empty() {
            return;
        }
        self.registry.clear_sheet_rules();
        let mut order: Vec<usize> = (0..self.property_rules.len()).collect();
        order.sort_by_key(|&i| {
            let layer = self.property_rules[i].1 as usize;
            (self.layer_ranks.get(layer).copied().unwrap_or(0), i)
        });
        for i in order {
            self.registry.add_rule(self.property_rules[i].0.clone());
        }
    }

    /// Replaces the engine's dynamic presentational-hint rules (`width`, `height`, `frameborder`, `wrap`)
    /// in place without rebuilding author sheets, cascade layers, media tables or registries.
    pub fn set_presentational_hints(&mut self, sheet: Stylesheet) {
        self.pres_hints = RuleSet::from_presentational_hints(sheet);
    }

    /// Drops every author sheet.
    pub fn clear_author_stylesheets(&mut self) {
        self.clear_author_sheets();
    }

    /// Resets the author rule indexes and their derived data together, retaining the UA sheet.
    pub fn clear_author_sheets(&mut self) {
        let profiling = self.selector_profile.is_some();
        *self = Self::new();
        self.set_selector_profiling(profiling);
    }

    /// Registers a custom property from script (`CSS.registerProperty`). It outlives the
    /// engine's sheets only if the caller carries `registry()` over to the next engine.
    pub fn register_property(&mut self, rule: crate::registered::PropertyRule) -> Result<(), crate::registered::RegisterError> {
        self.registry.register(rule)
    }

    pub fn registry(&self) -> &crate::registered::Registry {
        &self.registry
    }

    /// Takes the registrations of another engine: a document's, for the engine of a shadow tree
    /// (whose own `@property` rules do not apply), or the script registrations of the engine
    /// this one replaces (`script_only`), under which this engine's own rules stay.
    pub fn adopt_registry(&mut self, from: &crate::registered::Registry, script_only: bool) {
        if script_only {
            self.registry.adopt_script(from);
        } else {
            self.registry = from.clone();
        }
    }

    /// Replaces the document's loaded font metrics and reports whether computed lengths can change.
    pub fn set_font_unit_table(&mut self, table: crate::FontUnitTable) -> bool {
        self.font_units.replace(table)
    }

    /// True when loaded web-font unit metrics are installed on this engine.
    pub fn has_font_units(&self) -> bool {
        !self.font_units.is_empty()
    }

    /// True when any `@container` size query references dynamic tree-counting functions.
    pub fn has_dynamic_container_queries(&self) -> bool {
        self.dynamic_containers
    }

    pub fn rule_set(&self) -> &RuleSet {
        &self.rules
    }

    /// True if any author-origin rule selector or `@scope` prelude selector in this engine matches `f`.
    pub fn any_author_selector(&self, mut f: impl FnMut(&ComplexSelector) -> bool) -> bool {
        self.rules.rules.iter().any(|r| r.origin == Origin::Author && f(&r.selector))
            || self.scopes.iter().any(|sc| {
                sc.start.as_ref().is_some_and(|l| l.selectors.iter().any(&mut f))
                    || sc.end.as_ref().is_some_and(|l| l.selectors.iter().any(&mut f))
            })
    }

    /// The `@font-face` rules of the author sheets.
    pub fn font_faces(&self) -> &[FontFaceRule] {
        &self.font_faces
    }

    pub fn compute_keyframe_style(&self,base: &ComputedStyle,parent: Option<&ComputedStyle>,
        decls: &[Declaration],vp: ViewportCtx) -> (ComputedStyle,Vec<PropId>) {
        crate::anim::compute_keyframe_style(&self.initial,base,parent,decls,vp,&self.registry,&self.font_units)
    }

    /// The winning `@keyframes` rule with this name, ordered by cascade layer then source order.
    pub fn keyframes(&self, name: &str) -> Option<&KeyframesRule> {
        self.keyframes
            .iter()
            .enumerate()
            .filter(|(_, (k, _))| k.name == name)
            .max_by_key(|&(i, (_, layer))| (self.layer_ranks.get(*layer as usize).copied().unwrap_or(0), i))
            .map(|(_, (k, _))| k)
    }

    /// Adds `rules` inside the media, container, layer and scope chains.
    fn add_rules(&mut self, rules: Vec<CssRule>, origin: Origin, media: u32, container: u32, layer: u32, scope: u32) {
        for rule in rules {
            match rule {
                CssRule::Style(style) => {
                    let block = sheet_block(&style.declarations);
                    for selector in style.selectors.selectors {
                        let order = self.rules.rules.len() as u32;
                        let mut rule = Rule::new(selector, origin, order, block.clone(), media, container, layer, scope);
                        rule.sheet_source_idx = self.sheet_sources.len() as u32 - 1;
                        let host_scope = scope != 0 && rule.selector.has_scope() && {
                            let mut root = &self.scopes[scope as usize - 1];
                            while root.parent != 0 { root = &self.scopes[root.parent as usize - 1]; }
                            root.start.as_ref().is_none_or(|l| l.selectors.iter().any(|s| s.may_match_shadow_host(false)))
                        };
                        self.rules.insert(rule, host_scope);
                    }
                }
                CssRule::LayerStatement(l) => {
                    for name in &l.names {
                        self.layers.intern(layer, name);
                    }
                }
                CssRule::LayerBlock(l) => {
                    let sub = self.layers.intern(layer, &l.name);
                    self.note_layer(layer, sub, &l.name);
                    self.add_rules(l.rules, origin, media, container, sub, scope);
                }
                CssRule::Scope(sc) => {
                    self.scopes.push(ScopeEntry { parent: scope, start: sc.start, end: sc.end });
                    let inner = self.scopes.len() as u32;
                    self.add_rules(sc.rules, origin, media, container, layer, inner);
                }
                CssRule::Media(m) => {
                    let text = crate::devtools_rules::media_text(&m.query);
                    let inner = self.media.intern(media, m.query);
                    self.note_media(media, inner, text);
                    self.add_rules(m.rules, origin, inner, container, layer, scope);
                }
                CssRule::Container(c) => {
                    self.dynamic_containers |= crate::container::has_dynamic_condition(&c.condition);
                    self.containers.push(ContainerQuery::new(container, c.name, c.condition, c.style));
                    self.add_rules(c.rules, origin, media, self.containers.len() as u32, layer, scope);
                }
                CssRule::Supports(s) => {
                    if s.supported {
                        self.add_rules(s.rules, origin, media, container, layer, scope);
                    }
                }
                CssRule::FontFace(f) => {
                    self.rules.add_font_face(&f, self.font_faces.len());
                    self.font_faces.push(f);
                }
                CssRule::Keyframes(k) => self.keyframes.push((k, layer)),
                CssRule::Property(p) => {
                    self.property_rules.push((p.clone(), layer));
                    self.registry.add_rule(p);
                }
                CssRule::Import(_) => {}
            }
        }
    }

    /// Evaluates a rule's selector and enclosing `@scope` chain against `el`.
    /// Returns `Some(proximity)` (number of ancestor hops to the nearest matching scope root,
    /// or `u32::MAX` for unscoped rules) when the rule matches.
    pub(crate) fn match_rule_scope<E: SelectorElement>(&self, r: &Rule, el: E,
        mut nth: Option<&mut crate::nth_cache::NthIndexCache>) -> Option<u32> {
        if r.scope == 0 {
            return r.selector.matches_in_scope_cached(el, None, nth).then_some(u32::MAX);
        }
        self.scoped_proximity(r, el, |root| r.selector.matches_in_scope_cached(el, root, nth.as_deref_mut()))
    }

    pub(crate) fn scoped_proximity<E: SelectorElement>(&self, r: &Rule, el: E,
        mut matches: impl FnMut(Option<&crate::selector_match::ElementPath>) -> bool) -> Option<u32> {
        // Fast reject: if the rule selector does not reference `:scope` and fails to match `el`,
        // no scope root can make it match.
        let sel_uses_scope = r.selector.has_scope();
        if !sel_uses_scope && !matches(None) {
            return None;
        }
        // Collect enclosing `@scope` chain from outermost to innermost.
        let mut scope_chain = Vec::new();
        let mut sid = r.scope;
        while sid != 0 {
            scope_chain.push(sid);
            sid = self.scopes[sid as usize - 1].parent;
        }
        scope_chain.reverse();

        // Collect ancestor chain from document root (`chain[0]`) down to `el` (`chain[n - 1]`).
        let mut chain = Vec::new();
        let mut cur = Some(el);
        while let Some(e) = cur {
            chain.push(e);
            if e.shadow_host_argument().is_some() { break; }
            cur = e.parent_element();
        }
        if let Some(host) = chain.last().and_then(|e| e.shadow_host_above()) { chain.push(host); }
        chain.reverse();
        let implicit_root = usize::from(chain[0].shadow_host_argument().is_some());
        let n = chain.len();
        let mut paths: Vec<Option<crate::selector_match::ElementPath>> = vec![None; n + 1];
        paths[0] = Some(crate::selector_match::ElementPath::VIRTUAL);
        fn path_at<'a, E: SelectorElement>(
            paths: &'a mut [Option<crate::selector_match::ElementPath>],
            chain: &[E],
            idx: usize,
        ) -> &'a crate::selector_match::ElementPath {
            paths[idx].get_or_insert_with(|| crate::selector_match::ElementPath::of(chain[idx - 1]))
        }

        // Compute valid scope roots level by level in O(S * D^2) worst-case (O(S * D) typical).
        let mut cur_roots: Vec<usize> = Vec::new();
        for (level, &scope_id) in scope_chain.iter().enumerate() {
            let entry = &self.scopes[scope_id as usize - 1];
            let mut next_roots = Vec::new();
            if level == 0 {
                match &entry.start {
                    Some(start) => {
                        for i in 0..n {
                            if start.matches(chain[i]) {
                                next_roots.push(i + 1);
                            }
                        }
                    }
                    None => next_roots.push(implicit_root),
                }
            } else {
                let prev = &self.scopes[scope_chain[level - 1] as usize - 1];
                // For each active parent root `p`, find the first descendant `j > p` matching `prev.end`.
                let mut limits: Vec<(usize, usize)> = Vec::with_capacity(cur_roots.len());
                for &p in &cur_roots {
                    let lim = if let Some(end) = &prev.end {
                        let p_path = path_at(&mut paths, &chain, p);
                        (p.saturating_sub(1)..n).find(|&j| end.matches_in_scope(chain[j], Some(p_path))).unwrap_or(n)
                    } else {
                        n
                    };
                    limits.push((p, lim));
                }
                match &entry.start {
                    None => {
                        next_roots.extend(limits.iter().filter_map(|&(p, lim)| (p == 0 || p - 1 < lim).then_some(p)));
                    }
                    Some(start) => {
                        let start_uses_scope = start.has_scope();
                        for i in 0..n {
                            if !start_uses_scope {
                                if limits.iter().any(|&(p, lim)| p <= i + 1 && i < lim) && start.matches(chain[i]) {
                                    next_roots.push(i + 1);
                                }
                            } else {
                                let ok = limits.iter().any(|&(p, lim)| {
                                    p <= i + 1 && i < lim && start.matches_in_scope(chain[i], Some(path_at(&mut paths, &chain, p)))
                                });
                                if ok {
                                    next_roots.push(i + 1);
                                }
                            }
                        }
                    }
                }
            }
            if next_roots.is_empty() {
                return None;
            }
            cur_roots = next_roots;
        }

        // Check innermost scope's limit and rule selector, nearest root first (minimum proximity).
        let inner = &self.scopes[r.scope as usize - 1];
        for &p in cur_roots.iter().rev() {
            let blocked = if let Some(end) = &inner.end {
                let p_path = path_at(&mut paths, &chain, p);
                (p.saturating_sub(1)..n).any(|j| end.matches_in_scope(chain[j], Some(p_path)))
            } else {
                false
            };
            if blocked {
                continue;
            }
            // CSS Cascade 6 §2.5.4: a selector without `:scope` is implicitly `:scope <sel>`,
            // so it matches strict descendants. The virtual document root has index zero.
            let matched = if sel_uses_scope {
                matches(Some(path_at(&mut paths, &chain, p)))
            } else {
                p < n
            };
            if matched {
                return Some((n - p) as u32);
            }
        }
        None
    }

    /// Answers this engine's `style()` container queries for `el` while its rules match.
    pub(crate) fn style_queries<E: SelectorElement>(&self, el: E, parent: Option<&ComputedStyle>, vp: ViewportCtx) -> Option<crate::container::StyleQueryGuard> {
        if !self.containers.iter().any(|q| q.style.is_some()) {
            return None;
        }
        let (container, style) = (el.parent_element(), parent);
        let results = self.containers.iter().map(|q| match (&q.style, container, style) {
            (Some(query), Some(c), Some(s)) => crate::container::eval_style_query(query, c, s, &self.registry, vp),
            _ => false,
        }).collect();
        Some(crate::container::StyleQueryGuard::push(results))
    }

    pub(crate) fn container_matches(&self, mut index: u32, scope: ContainerScope<'_>) -> bool {
        while index != 0 {
            let query = &self.containers[index as usize - 1];
            let matched = if query.style.is_some() { crate::container::style_result(index) } else { query.matches(scope) };
            if !matched { return false }
            index = query.parent;
        }
        true
    }

    /// Computes the style of `el`. `parent` is its parent element's computed
    /// style (`None` for the root); `inline` its `style` attribute.
    pub fn compute_style<E: SelectorElement>(
        &self,
        el: E,
        parent: Option<&ComputedStyle>,
        inline: &[Declaration],
        vp: ViewportCtx,
    ) -> ComputedStyle {
        self.compute_style_scoped(el, parent, inline, vp, None, ShadowStyleCtx::default())
    }

    /// Computes the style of `el` using a caller-supplied 1,024-bit [`AncestorBloom`]
    /// representing `el`'s strict ancestors, avoiding repeated ancestor traversals
    /// during top-down DOM walks.
    pub fn compute_style_with_bloom<E: SelectorElement>(
        &self,
        el: E,
        parent: Option<&ComputedStyle>,
        inline: &[Declaration],
        vp: ViewportCtx,
        ancestor_bloom: AncestorBloom,
    ) -> ComputedStyle {
        self.compute_style_scoped_cq_bloom(
            el,
            parent,
            inline,
            vp,
            None,
            ShadowStyleCtx::default(),
            ContainerScope::EMPTY,
            Some(ancestor_bloom),
        )
    }

    /// Like `compute_style`, with freshly matched document hints at zero specificity.
    pub fn compute_style_with_hints<E: SelectorElement>(
        &self, el: E, parent: Option<&ComputedStyle>, inline: &[Declaration], vp: ViewportCtx, hints: &RuleSet,
    ) -> ComputedStyle {
        self.compute_style_scoped(el, parent, inline, vp, Some(hints), ShadowStyleCtx::default())
    }

    /// Computes the style of a pseudo-element of `el` (`::before`, `::after`,
    /// ...), or `None` when no rule gives it one. `element_style` is the
    /// computed style of `el` itself.
    pub fn compute_pseudo_style<E: SelectorElement>(
        &self,
        el: E,
        pseudo: PseudoElement,
        element_style: &ComputedStyle,
        vp: ViewportCtx,
    ) -> Option<ComputedStyle> {
        self.compute_pseudo_style_scoped(el, pseudo, element_style, vp, ShadowStyleCtx::default())
    }

    /// True when `el` matches any selector of the list in `selector_str`.
    pub fn matches_selector_list<E: SelectorElement>(
        selector_str: &str,
        el: E,
    ) -> Result<bool, CssError> {
        Ok(parse_selector_str(selector_str)?.matches(el))
    }
}
