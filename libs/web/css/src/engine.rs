//! The style engine: rule sets indexed by bucket, cascade layers and the
//! entry points that compute an element's style.

#![forbid(unsafe_code)]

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
    Author,
}

pub(crate) struct ScopeEntry {
    pub(crate) parent: u32,
    pub(crate) start: Option<crate::selector::SelectorList>,
    pub(crate) end: Option<crate::selector::SelectorList>,
}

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
    /// 64-bit Bloom filter of tags, IDs, and classes required on strict ancestors.
    pub(crate) ancestor_bloom: AncestorBloom,
    /// The tag or ID bucket itself proves the entire selector.
    bucket_is_match: bool,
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
        let ancestor_bloom = AncestorBloom::for_selector(&selector);
        let bucket_is_match = selector.slotted.is_none() && selector.compounds.len() == 1 && !selector.has_post_pseudo()
            && matches!(selector.compounds[0].simples.as_slice(),
                [SimpleSelector::Type(crate::selector::NsPrefix::Any, _)] | [SimpleSelector::Id(_)]);
        Self { selector, origin, order, block, media, container, layer, scope, ancestor_bloom, bucket_is_match, sheet_source_idx: 0 }
    }
}

/// Rules keyed by the most selective subject simple selector (id > class > tag > attr > universal).
#[derive(Default)]
struct ElementBuckets {
    by_id: FastMap<String, Vec<u32>>,
    by_class: FastMap<String, Vec<u32>>,
    by_tag: FastMap<String, Vec<u32>>,
    by_attr_tag: FastMap<String, Vec<(String, usize)>>,
    by_attr_any: Vec<(String, usize)>,
    universal: Vec<u32>,
}

impl ElementBuckets {
    fn insert(&mut self, subject: &[SimpleSelector], index: u32) {
        let find = |want: fn(&SimpleSelector) -> Option<&String>| subject.iter().find_map(want);
        let id = find(|s| match s {
            SimpleSelector::Id(v) => Some(v),
            _ => None,
        });
        let class = find(|s| match s {
            SimpleSelector::Class(v) => Some(v),
            _ => None,
        });
        let tag = find(|s| match s {
            SimpleSelector::Type(_, v) => Some(v),
            _ => None,
        });
        let attr = subject.iter().find_map(|s| match s {
            SimpleSelector::Attr { name, .. } => Some(name),
            _ => None,
        });
        if let Some(id) = id {
            self.by_id.entry(id.clone()).or_default().push(index);
        } else if let Some(class) = class {
            self.by_class.entry(class.clone()).or_default().push(index);
        } else if let Some(attr) = attr {
            let bucket = match tag {
                Some(tag) => self.by_attr_tag.entry(tag.to_ascii_lowercase()).or_default(),
                None => &mut self.by_attr_any,
            };
            bucket.push((attr.clone(), index as usize));
        } else if let Some(tag) = tag {
            self.by_tag.entry(tag.to_ascii_lowercase()).or_default().push(index);
        } else {
            self.universal.push(index);
        }
    }

    fn candidates<E: SelectorElement>(&self, el: E, out: &mut StyleScratch) {
        if !self.by_id.is_empty() {
            if let Some(indices) = el.id().and_then(|id| self.by_id.get(id)) { out.add_candidates(indices); }
        }
        if !self.by_class.is_empty() {
            for class in el.attr("class").unwrap_or("").split_ascii_whitespace() {
                if let Some(indices) = self.by_class.get(class) {
                    out.add_candidates(indices);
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
            out.add_candidates(indices);
        }
        let tagged = self.by_attr_tag.get(tag.as_ref()).map_or(&[][..], Vec::as_slice);
        for entries in [tagged, self.by_attr_any.as_slice()] {
            for group in entries.chunk_by(|a, b| a.0 == b.0) {
                // A wildcard namespace can match even when the ordinary lookup misses.
                // Full matching checks the selector's actual namespace and value.
                if el.attr_any_ns(&group[0].0).is_some() {
                    for (_, index) in group { out.add_candidate(*index as u32); }
                }
            }
        }
        out.add_candidates(&self.universal);
    }

}

/// Style rules indexed by the id, class, tag, or attribute their subject compound names,
/// with pseudo-element rules partitioned into dedicated buckets so element matching
/// never scans pseudo-element rules (and vice versa).
/// `:host` and `::slotted()` rules sit in buckets of their own, which only
/// the scoped cascade of a shadow tree's host or slottables reads.
#[derive(Default)]
pub struct RuleSet {
    pub(crate) rules: Vec<Rule>,
    normal: ElementBuckets,
    pseudo: [Option<Box<ElementBuckets>>; PseudoElement::Other as usize + 1],
    pub(crate) host_rules: Vec<u32>,
    pub(crate) slotted_rules: Vec<u32>,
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
            let block = Arc::new(prepare_block(&style.declarations));
            for selector in style.selectors.selectors {
                let order = set.rules.len() as u32;
                set.insert(Rule::new(selector, Origin::Author, order, block.clone(), 0, 0, 0, 0));
            }
        }
        set
    }

    /// Number of (selector, declaration block) pairs.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    fn insert(&mut self, rule: Rule) {
        let index = self.rules.len() as u32;
        if let Some(pseudo) = rule.selector.pseudo_element {
            self.pseudo_mask |= pseudo.mask();
            self.has_other_pseudo |= pseudo == PseudoElement::Other;
        }
        let subject = &rule.selector.compounds[0].simples;
        let host = subject.iter().any(|s| matches!(s, SimpleSelector::Pseudo(PseudoClass::Host(_))));
        if rule.selector.slotted.is_some() {
            self.slotted_rules.push(index);
        } else if host {
            self.host_rules.push(index);
        } else if let Some(pe) = rule.selector.pseudo_element {
            self.pseudo[pe as usize].get_or_insert_with(Default::default).insert(subject, index);
        } else {
            self.normal.insert(subject, index);
        }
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
    pub(crate) media: MediaEvalCache,
    containers: Vec<ContainerQuery>,
    scopes: Vec<ScopeEntry>,
    pub(crate) initial: ComputedStyle,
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
    /// An engine holding only the built-in HTML user-agent sheet.
    pub fn new() -> Self {
        let mut engine = Self {
            rules: RuleSet::default(),
            media: MediaEvalCache::default(),
            containers: Vec::new(),
            scopes: Vec::new(),
            initial: ComputedStyle::default(),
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
        };
        engine.add_rules(parse_stylesheet(UA_STYLESHEET).rules, Origin::UserAgent, 0, 0, 0, 0);
        engine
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
        self.sheet_sources.push(source);
        self.add_rules(sheet.rules, Origin::Author, 0, 0, 0, 0);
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

    pub fn rule_set(&self) -> &RuleSet {
        &self.rules
    }

    /// The `@font-face` rules of the author sheets.
    pub fn font_faces(&self) -> &[FontFaceRule] {
        &self.font_faces
    }

    pub fn compute_keyframe_style(&self,base: &ComputedStyle,parent: Option<&ComputedStyle>,
        decls: &[Declaration],vp: ViewportCtx) -> (ComputedStyle,Vec<PropId>) {
        crate::anim::compute_keyframe_style(&self.initial,base,parent,decls,vp,&self.registry)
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
                    let block = Arc::new(prepare_block(&style.declarations));
                    for selector in style.selectors.selectors {
                        let order = self.rules.rules.len() as u32;
                        let mut rule = Rule::new(selector, origin, order, block.clone(), media, container, layer, scope);
                        rule.sheet_source_idx = self.sheet_sources.len() as u32 - 1;
                        self.rules.insert(rule);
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
    pub(crate) fn match_rule_scope<E: SelectorElement>(&self, r: &Rule, el: E) -> Option<u32> {
        if r.scope == 0 {
            return (r.bucket_is_match || r.selector.matches(el)).then_some(u32::MAX);
        }
        // Fast reject: if the rule selector does not reference `:scope` and fails to match `el`,
        // no scope root can make it match.
        let sel_uses_scope = r.selector.has_scope();
        if !sel_uses_scope && !r.selector.matches(el) {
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
            cur = e.parent_element();
        }
        chain.reverse();
        let n = chain.len();
        let mut paths: Vec<Option<crate::selector_match::ElementPath>> = vec![None; n];
        fn path_at<'a, E: SelectorElement>(
            paths: &'a mut [Option<crate::selector_match::ElementPath>],
            chain: &[E],
            idx: usize,
        ) -> &'a crate::selector_match::ElementPath {
            paths[idx].get_or_insert_with(|| crate::selector_match::ElementPath::of(chain[idx]))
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
                                next_roots.push(i);
                            }
                        }
                    }
                    None => next_roots.push(0),
                }
            } else {
                let prev = &self.scopes[scope_chain[level - 1] as usize - 1];
                // For each active parent root `p`, find the first descendant `j > p` matching `prev.end`.
                let mut limits: Vec<(usize, usize)> = Vec::with_capacity(cur_roots.len());
                for &p in &cur_roots {
                    let lim = if let Some(end) = &prev.end {
                        let p_path = path_at(&mut paths, &chain, p);
                        (p..n).find(|&j| end.matches_in_scope(chain[j], Some(p_path))).unwrap_or(n)
                    } else {
                        n
                    };
                    limits.push((p, lim));
                }
                match &entry.start {
                    None => {
                        // Implicit nested scope root: root element if in parent scope.
                        if limits.iter().any(|&(p, lim)| p == 0 && 0 < lim) {
                            next_roots.push(0);
                        }
                    }
                    Some(start) => {
                        let start_uses_scope = start.has_scope();
                        for i in 0..n {
                            if !start_uses_scope {
                                if limits.iter().any(|&(p, lim)| p <= i && i < lim) && start.matches(chain[i]) {
                                    next_roots.push(i);
                                }
                            } else {
                                let ok = limits.iter().any(|&(p, lim)| {
                                    p <= i && i < lim && start.matches_in_scope(chain[i], Some(path_at(&mut paths, &chain, p)))
                                });
                                if ok {
                                    next_roots.push(i);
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
                (p..n).any(|j| end.matches_in_scope(chain[j], Some(p_path)))
            } else {
                false
            };
            if blocked {
                continue;
            }
            // CSS Cascade 6 §2.5.4: a selector without `:scope` is implicitly `:scope <sel>`,
            // so it matches only strict descendants of an explicit scoping root (`p < n - 1`).
            // For an implicit `@scope` (`inner.start.is_none()`), `p == 0` represents the
            // enclosing document/shadow root, so top-level shadow children (`n == 1`) match.
            let matched = if sel_uses_scope {
                r.selector.matches_in_scope(el, Some(path_at(&mut paths, &chain, p)))
            } else {
                inner.start.is_none() || p < n - 1
            };
            if matched {
                return Some((n - 1 - p) as u32);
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

    /// Computes the style of `el` using a caller-supplied 64-bit [`AncestorBloom`]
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
