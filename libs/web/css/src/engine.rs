//! The style engine: rule sets indexed by bucket, cascade layers and the
//! entry points that compute an element's style.

use crate::container::{ContainerQuery, ContainerScope};
use crate::parser::{
    parse_stylesheet, CssRule, Declaration, FontFaceRule, KeyframesRule, MediaQueryList,
    Stylesheet,
};
use crate::scoping::ShadowStyleCtx;
use crate::selector::{
    parse_selector_str, ComplexSelector, CssError, PseudoClass, PseudoElement, SelectorElement, SimpleSelector,
};
use crate::shorthand::*;
use crate::style::*;
use crate::ua::UA_STYLESHEET;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Origin {
    UserAgent,
    Author,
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
}

/// Style rules indexed by the id, class or tag their subject compound names.
/// `:host` and `::slotted()` rules sit in buckets of their own, which only
/// the scoped cascade of a shadow tree's host or slottables reads.
#[derive(Default)]
pub struct RuleSet {
    pub(crate) rules: Vec<Rule>,
    by_id: HashMap<String, Vec<u32>>,
    by_class: HashMap<String, Vec<u32>>,
    by_tag: HashMap<String, Vec<u32>>,
    universal: Vec<u32>,
    pub(crate) host_rules: Vec<u32>,
    pub(crate) slotted_rules: Vec<u32>,
    /// Some rule styles `::first-letter`, so elements ask for that style.
    pub(crate) has_first_letter: bool,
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
                set.insert(Rule { selector, origin: Origin::Author, order, block: block.clone(), media: 0, container: 0, layer: 0 });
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
        self.has_first_letter |= rule.selector.pseudo_element == Some(PseudoElement::FirstLetter);
        let subject = &rule.selector.compounds[0].simples;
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
            SimpleSelector::Type(v) => Some(v),
            _ => None,
        });
        let host = subject.iter().any(|s| matches!(s, SimpleSelector::Pseudo(PseudoClass::Host(_))));
        let bucket = if rule.selector.slotted.is_some() {
            &mut self.slotted_rules
        } else if host {
            &mut self.host_rules
        } else if let Some(id) = id {
            self.by_id.entry(id.clone()).or_default()
        } else if let Some(class) = class {
            self.by_class.entry(class.clone()).or_default()
        } else if let Some(tag) = tag {
            self.by_tag.entry(tag.clone()).or_default()
        } else {
            &mut self.universal
        };
        bucket.push(index);
        self.rules.push(rule);
    }

    /// The rules that can match `el`: those in the buckets of its id, its
    /// classes and its tag, and the universal bucket.
    pub(crate) fn candidates<E: SelectorElement>(&self, el: E, out: &mut Vec<u32>) {
        if let Some(v) = el.id().and_then(|id| self.by_id.get(id)) {
            out.extend_from_slice(v);
        }
        if let Some(classes) = el.attr("class") {
            for class in classes.split_ascii_whitespace() {
                if let Some(v) = self.by_class.get(class) {
                    out.extend_from_slice(v);
                }
            }
        }
        let name = el.local_name();
        let by_tag = if name.bytes().any(|b| b.is_ascii_uppercase()) {
            self.by_tag.get(&name.to_ascii_lowercase())
        } else {
            self.by_tag.get(name)
        };
        if let Some(v) = by_tag {
            out.extend_from_slice(v);
        }
        out.extend_from_slice(&self.universal);
    }
}

/// Computes styles: the UA sheet plus the author sheets, bucketed for lookup.
pub struct StyleEngine {
    pub(crate) rules: RuleSet,
    media: Vec<Vec<MediaQueryList>>,
    containers: Vec<ContainerQuery>,
    pub(crate) initial: ComputedStyle,
    font_faces: Vec<FontFaceRule>,
    keyframes: Vec<KeyframesRule>,
    layers: crate::scoping::LayerTree,
    /// Cascade order of each layer node (`LayerTree::compute_ranks`).
    pub(crate) layer_ranks: Vec<u32>,
    /// The registered custom properties: `@property` rules and script registrations.
    pub(crate) registry: crate::registered::Registry,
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
            media: Vec::new(),
            containers: Vec::new(),
            initial: ComputedStyle::default(),
            font_faces: Vec::new(),
            keyframes: Vec::new(),
            layers: crate::scoping::LayerTree::new(),
            layer_ranks: vec![0],
            registry: Default::default(),
        };
        engine.add_rules(parse_stylesheet(UA_STYLESHEET).rules, Origin::UserAgent, 0, 0, 0);
        engine
    }

    /// Adds an author sheet after those already added. Its `@import` rules
    /// are the caller's to fetch and add first.
    pub fn add_author_stylesheet(&mut self, sheet: Stylesheet) {
        self.add_rules(sheet.rules, Origin::Author, 0, 0, 0);
        self.layer_ranks = self.layers.compute_ranks();
    }

    /// Drops every author sheet.
    pub fn clear_author_stylesheets(&mut self) {
        *self = Self::new();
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
        crate::anim::compute_keyframe_style(&self.initial,base,parent,decls,vp)
    }

    /// The last `@keyframes` rule with this name.
    pub fn keyframes(&self, name: &str) -> Option<&KeyframesRule> {
        self.keyframes.iter().rev().find(|k| k.name == name)
    }

    /// Adds `rules` inside the media and container chains and layer node. Cost:
    /// one interning per `@layer` name, O(depth) each.
    fn add_rules(&mut self, rules: Vec<CssRule>, origin: Origin, media: u32, container: u32, layer: u32) {
        for rule in rules {
            match rule {
                CssRule::Style(style) => {
                    let block = Arc::new(prepare_block(&style.declarations));
                    for selector in style.selectors.selectors {
                        let order = self.rules.rules.len() as u32;
                        self.rules.insert(Rule { selector, origin, order, block: block.clone(), media, container, layer });
                    }
                }
                CssRule::LayerStatement(l) => {
                    for name in &l.names {
                        self.layers.intern(layer, name);
                    }
                }
                CssRule::LayerBlock(l) => {
                    let sub = self.layers.intern(layer, &l.name);
                    self.add_rules(l.rules, origin, media, container, sub);
                }
                CssRule::Media(m) => {
                    let mut chain = match media {
                        0 => Vec::new(),
                        n => self.media[n as usize - 1].clone(),
                    };
                    chain.push(m.query);
                    self.media.push(chain);
                    let inner = self.media.len() as u32;
                    self.add_rules(m.rules, origin, inner, container, layer);
                }
                CssRule::Container(c) => {
                    self.containers.push(ContainerQuery::new(container, c.name, c.condition));
                    self.add_rules(c.rules, origin, media, self.containers.len() as u32, layer);
                }
                CssRule::Supports(s) => {
                    if s.supported {
                        self.add_rules(s.rules, origin, media, container, layer);
                    }
                }
                CssRule::FontFace(f) => self.font_faces.push(f),
                CssRule::Keyframes(k) => self.keyframes.push(k),
                CssRule::Property(p) => self.registry.add_rule(p),
                CssRule::Import(_) => {}
            }
        }
    }

    pub(crate) fn media_matches(&self, media: u32, vp: &ViewportCtx) -> bool {
        media == 0 || self.media[media as usize - 1].iter().all(|q| q.matches(vp))
    }

    pub(crate) fn container_matches(&self, mut index: u32, scope: ContainerScope<'_>) -> bool {
        while index != 0 {
            let query = &self.containers[index as usize - 1];
            if !query.matches(scope) { return false }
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
