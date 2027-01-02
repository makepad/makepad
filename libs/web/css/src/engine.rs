#![forbid(unsafe_code)]
//! The style engine: rule sets indexed by bucket, cascade layers and the
//! entry points that compute an element's style.


use crate::bloom::AncestorBloom;
use crate::devtools_rules::{RuleOriginKind, SelectorProfile};
use crate::container::{ContainerQuery, ContainerScope};
use crate::parser::{
    parse_stylesheet, CssRule, Declaration, FontFaceRule, KeyframesRule, MediaQueryList,
    Stylesheet,
};
use crate::anchor_style::PositionTryRule;
use crate::scoping::ShadowStyleCtx;
use crate::selector::{
    parse_selector_str, ComplexSelector, CssError, PseudoClass, PseudoElement, SelectorElement, SimpleSelector,
};
use crate::shorthand::*;
pub use crate::subject_keys::{extract_subject_keys, SubjectKey};
use crate::style::*;
use crate::ua::UA_STYLESHEET;
use crate::fast_hash::FastMap;
use crate::font_face::MetricFace;
use crate::media_cache::MediaEvalCache;
use crate::scratch::StyleScratch;
use makepad_compact_str::CompactStr;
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
    /// Definition order in the sheet, then order within a deferred mixin application.
    pub(crate) order: (u32, u32),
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
        Self { selector, origin, order: (order, 0), block, media, container, layer, scope, sheet_source_idx: 0 }
    }
}

pub(crate) const HOT_BUCKET_MATCH: u32 = 1 << 2;
pub(crate) const HOT_MEDIA: u32 = 1 << 3;
pub(crate) const HOT_CONTAINER: u32 = 1 << 4;
pub(crate) const HOT_SCOPE: u32 = 1 << 5;
const HOT_VIEWPORT_PSEUDO: u32 = 1 << 6;

/// What candidate matching reads of a rule, kept beside `RuleSet::rules` (index for index) so
/// rejecting or bucket-matching a candidate touches 16 bytes, four rules to a cache line.
/// `order` stays on the cold `Rule`, read only to sort the matched rules.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RuleHot {
    /// Up to 4 packed 24-bit hashes of strict-ancestor requirements (`0` = empty slot).
    pub(crate) hashes: [u32; 3],
    /// Bits 0..2 `Origin`; `HOT_BUCKET_MATCH`, `HOT_MEDIA`, `HOT_CONTAINER`, `HOT_SCOPE`, `HOT_VIEWPORT_PSEUDO`.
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
        // Generated content may have had no style at all on the last pass.
        if s.pseudo_element.is_some() && rule.block.flags & (crate::shorthand::BLOCK_VIEWPORT | crate::shorthand::BLOCK_HAS_VAR_REF) != 0 {
            meta |= HOT_VIEWPORT_PSEUDO;
        }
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
fn sheet_block(rule: &crate::parser::StyleRule) -> Arc<Block> {
    let mut block = prepare_block(&rule.declarations);
    if let Some(urls) = &rule.custom_urls {
        for p in block.normal.iter_mut().chain(&mut block.important) {
            if let Prepared::Custom(c) = p { c.urls = Some(urls.clone()); }
        }
    }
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
    fn add(map: &mut FastMap<CompactStr, RuleList>, key: CompactStr, index: u32) {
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

/// Rules keyed by the most selective subject simple selector (id > class > attr > tag > root > universal).
#[derive(Clone, Default)]
struct ElementBuckets {
    by_id: FastMap<CompactStr, RuleList>,
    by_class: FastMap<CompactStr, RuleList>,
    by_tag: FastMap<CompactStr, RuleList>,
    by_attr_tag: FastMap<CompactStr, Vec<(CompactStr, usize)>>,
    by_attr_any: Vec<(CompactStr, usize)>,
    by_attr_any_map: FastMap<CompactStr, RuleList>,
    root: Vec<u32>,
    universal: Vec<u32>,
}

/// Whether `el` has an attribute that a selector naming `lower` could match, in any namespace
/// and, as an XML document keeps it, any case.
fn has_attr_ignoring_case<E: SelectorElement>(el: E, lower: &str) -> bool {
    if el.attr_any_ns(lower).is_some() {
        return true;
    }
    let mut found = false;
    el.each_attr_name(|name| {
        found |= name.eq_ignore_ascii_case(lower)
            || name.split_once(':').is_some_and(|(_, local)| local.eq_ignore_ascii_case(lower));
    });
    found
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
                if has_attr_ignoring_case(el, &group[0].0) {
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
                // A qualified name can also satisfy an attribute selector keyed by local name.
                if let Some(indices) = key.split_once(':').and_then(|(_, local)| map.get(local)) {
                    out.add_candidates(indices.as_slice());
                }
            });
            if !used_fast {
                for group in self.by_attr_any.chunk_by(|a, b| a.0 == b.0) {
                    // A wildcard namespace can match even when the ordinary lookup misses.
                    // Full matching checks the selector's actual namespace and value.
                    if has_attr_ignoring_case(el, &group[0].0) {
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

/// Subjects whose cascade may change at a new viewport. The index is
/// temporary and shared by all trees taking part in this resize.
#[derive(Default)]
pub struct ViewportInvalidation {
    subjects: ElementBuckets,
}

impl ViewportInvalidation {
    pub fn include(&mut self, engine: &StyleEngine, before: ViewportCtx, after: ViewportCtx) {
        use crate::media_cache::{matches_media, WorkerMedia};
        if engine.registry.viewport_initial() || engine.is_selector_profiling() {
            self.subjects.universal.push(0);
            return;
        }
        let (mut prev, mut next) = (WorkerMedia::default(), WorkerMedia::default());
        let old = engine.media.bits(before, &mut prev);
        let new = engine.media.bits(after, &mut next);
        // Leave the selectors and declarations of unconditional rules cold.
        // Most viewport steps don't change any media conditions either.
        let mask = HOT_CONTAINER | HOT_VIEWPORT_PSEUDO | if new == old { 0 } else { HOT_MEDIA };
        for (r, hot) in [&engine.rules, &engine.pres_hints].into_iter()
            .flat_map(|set| set.rules.iter().zip(&set.rules_hot)) {
            if hot.meta & mask == 0 { continue; }
            // Unimplemented pseudo-elements are kept for CSSOM. They
            // never participate in a rendered element's cascade.
            if r.selector.pseudo_element == Some(PseudoElement::Other) { continue; }
            let active = matches_media(new, r.media);
            if active == matches_media(old, r.media) && !(active && hot.meta & (HOT_CONTAINER | HOT_VIEWPORT_PSEUDO) != 0) {
                continue;
            }
            // A part selector names its host. The styled element is in
            // another tree and need not have any of the host's keys.
            if r.selector.part.is_some() {
                self.subjects.universal.push(0);
            } else {
                let target = r.selector.slotted.as_ref().unwrap_or(&r.selector.compounds[0]);
                self.subjects.insert(&target.simples, 0);
            }
        }
    }

    pub fn affects<E: SelectorElement>(&self, el: E, scratch: &mut StyleScratch) -> bool {
        scratch.start_candidates(1);
        self.subjects.candidates(el, scratch);
        !scratch.candidates.is_empty()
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
    pseudo: Vec<Option<Box<ElementBuckets>>>,
    pub(crate) host_rules: Vec<u32>,
    pub(crate) slotted_rules: Vec<u32>,
    pub(crate) part_rules: Vec<u32>,
    pub(crate) pseudo_mask: u64,
    pub(crate) has_other_pseudo: bool,
    pub(crate) metric_faces: FastMap<String, Vec<MetricFace>>,
    /// What style sharing reads of the rules, built on first use; `insert` drops it.
    pub(crate) features: std::sync::OnceLock<Arc<crate::share_meta::RuleFeatures>>,
    /// Which elements a DOM change restyles, built on first use; `insert` drops it.
    pub(crate) invalidation: std::sync::OnceLock<Arc<crate::invalidation::InvalidationIndex>>,
}

impl RuleSet {
    /// Index the style rules representing HTML presentational hints. They
    /// cascade between UA declarations and the first author rule.
    pub fn from_presentational_hints(sheet: Stylesheet) -> Self {
        let mut set = Self::default();
        for rule in sheet.rules {
            let CssRule::Style(style) = rule else { continue };
            let block = sheet_block(&style);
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
        self.metric_faces.shrink_to_fit();
        for faces in self.metric_faces.values_mut() { faces.shrink_to_fit(); }
    }

    /// Number of (selector, declaration block) pairs.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    fn insert(&mut self, mut rule: Rule, host_scope: bool) {
        self.features.take();
        self.invalidation.take();
        let index = self.rules.len() as u32;
        // Rules live as long as their sheet: keep their selector storage exact-fit.
        rule.selector.compounds.shrink_to_fit();
        for compound in rule.selector.compounds.iter_mut().chain(rule.selector.slotted.as_mut()) {
            compound.simples.shrink_to_fit();
        }
        // The UA's marker defaults alone give no element a `::marker` style: the mask, which
        // the pseudo early-out reads, marks that pseudo only for page rules.
        if let Some(pseudo) = rule.selector.pseudo_element
            .filter(|&p| p != PseudoElement::Marker || rule.origin != Origin::UserAgent)
        {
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
                    if self.pseudo.len() <= pe as usize { self.pseudo.resize_with(pe as usize + 1, || None); }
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
                if let Some(Some(buckets)) = self.pseudo.get(pe as usize) {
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

/// A pending mixin call. Its place in the cascade belongs
/// to the applying rule, even when the definition is in a later sheet.
struct PendingMixin {
    name: String,
    parent: Vec<crate::Token>,
    application: Vec<crate::Token>,
    captures: Vec<crate::Declaration>,
    order: u32,
    source: u32,
    origin: Origin,
    media: u32,
    container: u32,
    layer: u32,
    scope: u32,
}

/// Computes styles: the UA sheet plus the author sheets, bucketed for lookup.
pub struct StyleEngine {
    pub(crate) markers: Arc<crate::counters::MarkerArena>,
    pub(crate) curves: Arc<crate::anim::linear::Curves>,
    pub(crate) rules: RuleSet,
    /// Dynamic HTML/SVG presentational hints (`width`, `height`, `frameborder`, `wrap`),
    /// stored separately so updating them never rebuilds author sheets, layers, media or caches.
    pub(crate) pres_hints: RuleSet,
    pub(crate) media: MediaEvalCache,
    pub(crate) locations: crate::navigation::Locations,
    /// Layout definitions that opt out of the default child blockification.
    pub(crate) inline_layout_children: std::collections::HashSet<String>,
    containers: Vec<ContainerQuery>,
    dynamic_containers: bool,
    name_only_containers: bool,
    starting_styles: bool,
    scopes: Vec<ScopeEntry>,
    pub(crate) initial: ComputedStyle,
    pub(crate) font_units: crate::font_units::FontUnitIndex,
    font_faces: Vec<FontFaceRule>,
    keyframes: Vec<(KeyframesRule, u32)>,
    property_rules: Vec<(crate::registered::PropertyRule, u32)>,
    /// `@function` rules with their media chains and layer nodes.
    function_rules: Vec<(Arc<crate::function::Function>, Vec<MediaQueryList>, u32)>,
    mixin_rules: Vec<(String, Arc<crate::mixin::Export>, u32)>,
    pending_mixins: Vec<PendingMixin>,
    mixin_slots: u32,
    /// `@position-try` rules with their media chains and layer nodes.
    try_rules: Vec<(PositionTryRule, Vec<MediaQueryList>, u32)>,
    /// The media queries enclosing the rules being added.
    media_chain: Vec<MediaQueryList>,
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
    /// What style sharing reads of the `@scope` preludes and `style()` container queries.
    pub(crate) share_extra: crate::share_meta::RuleFeatures,
    /// What the `@scope` preludes and `@container` conditions add to the rules' invalidation.
    pub(crate) inval_extra: crate::invalidation::InvalidationIndex,
    /// Per-engine cache of prepared `style="..."` attribute blocks (never shared across sites).
    pub(crate) inline_cache: Arc<Mutex<crate::inline_cache::InlineStyleCache>>,
    /// The scroll state of each scroll-state container that is in one, by `scroll_state_key`.
    pub(crate) scroll_states: Arc<std::collections::HashMap<u64, crate::ScrollState>>,
    /// Names this engine's current state among every engine's: a new engine and each change
    /// take a fresh value, so a matched-properties cache entry never outlives what it read.
    pub(crate) epoch: u64,
}

/// The next engine epoch; never reused within a process.
fn next_epoch() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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
    pub fn without_ua() -> Self {
        Self {
            markers: Default::default(),
            curves: Default::default(),
            rules: RuleSet::default(),
            pres_hints: RuleSet::default(),
            media: MediaEvalCache::default(),
            locations: Default::default(),
            inline_layout_children: Default::default(),
            containers: Vec::new(),
            dynamic_containers: false,
            name_only_containers: false,
            starting_styles: false,
            scopes: Vec::new(),
            initial: ComputedStyle::default(),
            font_units: Default::default(),
            font_faces: Vec::new(),
            keyframes: Vec::new(),
            property_rules: Vec::new(),
            function_rules: Vec::new(),
            mixin_rules: Vec::new(),
            pending_mixins: Vec::new(),
            mixin_slots: 0,
            try_rules: Vec::new(),
            media_chain: Vec::new(),
            layers: crate::scoping::LayerTree::new(),
            layer_ranks: vec![0],
            registry: Default::default(),
            sheet_sources: vec![RuleOriginKind::UserAgent],
            media_texts: Vec::new(),
            layer_names: Vec::new(),
            selector_profile: None,
            share_extra: Default::default(),
            inval_extra: Default::default(),
            inline_cache: Arc::new(Mutex::new(crate::inline_cache::InlineStyleCache::default())),
            scroll_states: Default::default(),
            epoch: next_epoch(),
        }
    }

    /// The worklet registry is append-only for the life of this document.
    pub fn allow_inline_layout_children(&mut self, name: &str) {
        if !self.inline_layout_children.contains(name) {
            self.inline_layout_children.insert(name.to_owned());
            self.touch();
        }
    }

    /// Marks a change of state: styles cached under the old epoch are never answered again.
    pub(crate) fn touch(&mut self) {
        self.epoch = next_epoch();
    }

    /// Returns this engine's per-document inline-style cache.
    pub fn inline_cache(&self) -> &Arc<Mutex<crate::inline_cache::InlineStyleCache>> {
        &self.inline_cache
    }

    /// Carries over the same document's inline-style cache when rebuilding its `StyleEngine`.
    /// The states the next cascade gives its scroll-state containers.
    pub fn set_scroll_states(&mut self, states: Arc<std::collections::HashMap<u64, crate::ScrollState>>) {
        self.scroll_states = states;
        self.touch();
    }

    pub fn adopt_inline_cache(&mut self, prev: &StyleEngine) {
        self.inline_cache = Arc::clone(&prev.inline_cache);
        self.markers = Arc::clone(&prev.markers);
        self.curves = Arc::clone(&prev.curves);
        self.touch();
    }

    /// The user-agent sheet's rule index, built from `UA_STYLESHEET` by the ordinary path. The
    /// sheet holds style rules only, so the index is the engine's whole state.
    pub(crate) fn index_ua_sheet() -> RuleSet {
        let mut engine = Self::without_ua();
        engine.add_rules(parse_stylesheet(UA_STYLESHEET).rules, Origin::UserAgent, 0, 0, 0, 0);
        assert!(engine.media_texts.is_empty() && engine.containers.is_empty() && engine.scopes.is_empty()
            && engine.font_faces.is_empty() && engine.keyframes.is_empty() && engine.property_rules.is_empty()
            && engine.registry.counter_styles.is_none() && engine.function_rules.is_empty() && engine.layer_names.is_empty() && engine.layers.compute_ranks().len() == 1
            && engine.registry.is_empty() && !engine.dynamic_containers,
            "UA_STYLESHEET must hold style rules only: StyleEngine::new shares just its rule index");
        let mut rules = engine.rules;
        rules.shrink_to_fit();
        // Every engine starts from a clone: build the shared dependencies once.
        rules.invalidation_index();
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
        self.resolve_mixins();
        self.share_extra.sort_notes();
        self.layer_ranks = self.layers.compute_ranks();
        self.rebuild_registry_for_layers();
        if let Some(styles) = self.registry.counter_styles.as_mut() {
            Arc::make_mut(styles).sort_layers(&self.layer_ranks);
        }
        self.touch();
    }

    fn resolve_mixins(&mut self) {
        if !self.mixin_rules.is_empty() {
            let ranks = self.layers.compute_ranks();
            self.mixin_rules.sort_by_key(|(_, _, layer)| ranks[*layer as usize]);
            for (name, def, _) in &self.mixin_rules {
                self.registry.mixins.insert(name.clone(), def.clone());
            }
        }
        if self.pending_mixins.is_empty() || self.registry.mixins.is_empty() { return }
        let exports = std::mem::take(&mut self.registry.mixins);
        for call in std::mem::take(&mut self.pending_mixins) {
            if !exports.contains_key(&call.name) {
                self.pending_mixins.push(call);
                continue;
            }
            let mut rules = Vec::new();
            let _namespaces = crate::selector::NamespaceScope::enter();
            for d in &call.captures {
                if d.name == "@namespace" { crate::selector::declare_namespace(&d.value); }
            }
            let context = crate::mixin::Context::Expand(&exports, &call.captures);
            crate::nesting::parse_style_rule(&call.parent, &call.application, &mut rules, None, context);
            let first = self.rules.rules.len();
            self.add_rules(rules, call.origin, call.media, call.container, call.layer, call.scope);
            for (index, rule) in self.rules.rules[first..].iter_mut().enumerate() {
                rule.sheet_source_idx = call.source;
                rule.order = (call.order, index as u32);
            }
        }
        self.registry.mixins = exports;
    }

    /// Rebuild the sheet registries in cascade layer order. The sort is
    /// stable so equal ranks keep source order, even after adding a layer.
    fn rebuild_registry_for_layers(&mut self) {
        fn ordered<'a, T>(rules: &'a [T], ranks: &[u32], layer: impl Fn(&T) -> u32) -> Vec<&'a T> {
            let mut out: Vec<_> = rules.iter().collect();
            out.sort_by_key(|r| ranks.get(layer(r) as usize).copied().unwrap_or(0));
            out
        }

        let ranks = &self.layer_ranks;
        if !self.property_rules.is_empty() {
            self.registry.clear_sheet_rules();
            for (rule, _) in ordered(&self.property_rules, ranks, |r| r.1) {
                self.registry.add_rule(rule.clone());
            }
        }
        if !self.function_rules.is_empty() {
            self.registry.functions.clear_own();
            for (function, media, _) in ordered(&self.function_rules, ranks, |r| r.2) {
                self.registry.functions.push(function.clone(), media.clone());
            }
        }
        if !self.try_rules.is_empty() {
            let rules = ordered(&self.try_rules, ranks, |r| r.2).into_iter()
                .map(|(rule, media, _)| (rule.clone(), media.clone())).collect();
            Arc::make_mut(self.registry.try_rules.get_or_insert_with(Default::default)).own = rules;
        }
    }

    /// Replaces the engine's dynamic presentational-hint rules (`width`, `height`, `frameborder`, `wrap`)
    /// in place without rebuilding author sheets, cascade layers, media tables or registries.
    pub fn set_presentational_hints(&mut self, sheet: Stylesheet) {
        self.pres_hints = RuleSet::from_presentational_hints(sheet);
        self.touch();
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
        self.touch();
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
            let mut own = std::mem::replace(&mut self.registry, from.clone());
            self.registry.parameters = own.parameters;
            if !self.pending_mixins.is_empty() || !self.mixin_rules.is_empty() {
                self.resolve_mixins();
                self.share_extra.sort_notes();
                self.layer_ranks = self.layers.compute_ranks();
            }
            own.functions.set_outer(&from.functions);
            self.registry.functions = own.functions;
            if from.counter_styles.is_some() || own.counter_styles.is_some() {
                Arc::make_mut(own.counter_styles.get_or_insert_with(Default::default)).outer = from.counter_styles.clone();
                self.registry.counter_styles = own.counter_styles;
            }
            if from.try_rules.is_some() || own.try_rules.is_some() {
                Arc::make_mut(own.try_rules.get_or_insert_with(Default::default)).outer = from.try_rules.clone();
                self.registry.try_rules = own.try_rules;
            }
        }
        self.touch();
    }

    /// Replaces the document's loaded font metrics and reports whether computed lengths can change.
    pub fn set_font_unit_table(&mut self, table: crate::FontUnitTable) -> bool {
        self.touch();
        self.font_units.replace(table)
    }

    /// True when loaded web-font unit metrics are installed on this engine.
    pub fn has_font_units(&self) -> bool {
        !self.font_units.is_empty()
    }

    /// True once a sheet holds `@starting-style` rules, which apply under a
    /// [`crate::StartingStyleGuard`].
    pub fn has_starting_styles(&self) -> bool {
        self.starting_styles
    }

    /// True once a sheet holds an `@container <name>` query without a condition, which
    /// any element with that `container-name` answers.
    pub fn has_name_only_container_queries(&self) -> bool {
        self.name_only_containers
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
        crate::anim::compute_keyframe_style(&self.initial,base,parent,decls,vp,&self.registry,&self.font_units,&self.markers)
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

    fn note_container(&mut self, c: &crate::parser::ContainerRule) {
        self.dynamic_containers |= c.has_dynamic_condition();
        self.name_only_containers |= c.has_name_only_condition();
        self.share_extra.note_container(c.reads_parent_style(), c.compares_parent_values());
        self.inval_extra.note_container(&c.conditions);
    }

    /// Adds `rules` inside the media, container, layer and scope chains.
    fn add_rules(&mut self, rules: Vec<CssRule>, origin: Origin, media: u32, container: u32, layer: u32, scope: u32) {
        for rule in rules {
            match rule {
                CssRule::Style(style) if style.selectors.selectors.is_empty() => {
                    if let [head, body, rest @ ..] = style.declarations.as_slice() {
                        if head.name == "@location" {
                            if let [crate::Token::Ident(name)] = head.value.as_slice() {
                                self.locations.define(name, &body.value);
                            }
                            continue;
                        }
                        if head.name == "@custom-media" {
                            if let [crate::Token::Ident(name)] = head.value.as_slice() {
                                self.media.define(name, &body.value);
                            }
                            continue;
                        }
                        if head.name == "@mixin" && media == 0 && container == 0 && scope == 0 {
                            if let Some((name, def)) = crate::mixin::export(&head.value, &body.value) {
                                self.mixin_rules.push((name, def, layer));
                            }
                            continue;
                        }
                        if head.name == "@apply" && matches!(body.value.first(), Some(crate::Token::AtKeyword(_))) {
                            if let [crate::Token::Ident(name) | crate::Token::Function(name), ..] =
                                crate::parser::trim_ws(&body.value[1..]) {
                                self.pending_mixins.push(PendingMixin {
                                    name: name.to_string(), parent: head.value.clone(), application: body.value.clone(),
                                    captures: rest.to_vec(),
                                    order: self.rules.rules.len() as u32 + self.mixin_slots,
                                    source: self.sheet_sources.len() as u32 - 1, origin, media, container, layer, scope,
                                });
                                self.mixin_slots += 1;
                            }
                            continue;
                        }
                    }
                    if let Some((mark, declarations)) = style.declarations.split_first().filter(|(d, _)| d.name == "@counter-style") {
                        if let [crate::Token::Ident(name)] = mark.value.as_slice() {
                            let styles = self.registry.counter_styles.get_or_insert_with(Default::default);
                            Arc::make_mut(styles).add(name, declarations, &self.media_chain, layer);
                        }
                    } else if let Some((name, declarations)) = style.position_try() {
                        let rule = PositionTryRule { name: name.to_owned(), declarations: declarations.to_vec() };
                        self.try_rules.push((rule, self.media_chain.clone(), layer));
                    } else if let Some(function) = style.function() {
                        for query in function.containers() { self.note_container(query); }
                        self.function_rules.push((Arc::new(function), self.media_chain.clone(), layer));
                    }
                }
                CssRule::Style(style) => {
                    let block = sheet_block(&style);
                    for selector in style.selectors.selectors {
                        let order = self.rules.rules.len() as u32 + self.mixin_slots;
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
                    self.share_extra.note_selectors(sc.start.iter().chain(&sc.end).flat_map(|l| &l.selectors));
                    self.inval_extra.note_scope(sc.start.as_ref(), sc.end.as_ref());
                    self.scopes.push(ScopeEntry { parent: scope, start: sc.start, end: sc.end });
                    let inner = self.scopes.len() as u32;
                    self.add_rules(sc.rules, origin, media, container, layer, inner);
                }
                CssRule::Media(m) => {
                    let text = crate::devtools_rules::media_text(&m.query);
                    self.media_chain.push(m.query.clone());
                    let inner = self.media.intern(media, m.query);
                    self.note_media(media, inner, text);
                    self.add_rules(m.rules, origin, inner, container, layer, scope);
                    self.media_chain.pop();
                }
                CssRule::Container(c) if c.starting => {
                    self.starting_styles = true;
                    self.containers.push(ContainerQuery::starting_style(container));
                    self.add_rules(c.rules, origin, media, self.containers.len() as u32, layer, scope);
                }
                CssRule::Container(c) => {
                    self.note_container(&c);
                    self.containers.push(ContainerQuery::new(container, c.conditions));
                    self.add_rules(c.rules, origin, media, self.containers.len() as u32, layer, scope);
                }
                CssRule::Supports(s) => {
                    if s.supported {
                        self.add_rules(s.rules, origin, media, container, layer, scope);
                    }
                }
                CssRule::FontFace(f) => {
                    self.rules.add_font_face(&f);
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
            return r.selector.matches_cx(el, crate::selector_match::Cx {
                scope: None, nth, locations: Some(&self.locations),
            }).then_some(u32::MAX);
        }
        self.scoped_proximity(r, el, |scope| r.selector.matches_cx(el, crate::selector_match::Cx {
            scope, nth: nth.as_deref_mut(), locations: Some(&self.locations),
        }))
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

    pub(crate) fn container_matches<E: SelectorElement>(&self, mut index: u32, queries: crate::container::QueryContext<'_, E>) -> bool {
        while index != 0 {
            let query = &self.containers[index as usize - 1];
            if !query.matches(queries, &self.registry) { return false }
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
