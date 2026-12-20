#![forbid(unsafe_code)]
//! The cascade, with CSS Scoping Level 1's shadow tree contexts.
//!
//! An element's own tree (the document, or the shadow tree it is in) gives
//! the engine its rules are matched in. Two more contexts can add rules: the
//! shadow tree the element hosts (`:host` rules) and the shadow tree whose
//! slot it is assigned to (`::slotted()` rules). Their normal declarations
//! lose to the element's own tree; their important ones win over it.
//!
//! Declarations apply in ascending order, the last one winning:
//! UA, hints, `:host`, `::slotted()`, author, inline (normal), then author,
//! inline, `::slotted()`, `:host`, UA (important).
//!
//! Author rules order by cascade layer first (Cascade 5 §6.4): normal
//! declarations of earlier layers lose to later layers and to unlayered
//! ones; important declarations reverse that. `revert` and `revert-layer`
//! drop the earlier declarations of their origin or layer.
//!
//! Cost per element: the bucketed rules of its own engine, plus every
//! `:host` rule of the hosted tree and every `::slotted()` rule of the
//! assigning tree when those contexts are given.

use crate::engine::{RuleSet, StyleEngine};
use crate::matched_props::CascadeReads;
use crate::scratch::{with_scratch, Sources, StyleScratch, Value};
use crate::{AncestorBloom, PseudoElemState};
use crate::container::ContainerScope;
use crate::parser::Declaration;
use crate::selector::{PseudoElement, SelectorElement};
use crate::shorthand::*;
use crate::style::*;
use crate::tokenizer::Token;
use std::sync::Arc;

/// CSS Pseudo 4 §§2–3. Filter expanded longhands so a shorthand, a
/// substituted declaration and an explicit longhand have the same scope.
fn applies_to_line(id: PropId, letter: bool) -> bool {
    use PropId as P;
    let name = id.name();
    matches!(id, P::Color | P::Opacity | P::LineHeight | P::VerticalAlign | P::BaselineShift
        | P::BaselineSource | P::AlignmentBaseline | P::LetterSpacing | P::WordSpacing
        | P::TextTransform | P::TextShadow | P::TextJustify | P::TextRendering | P::RubyPosition)
        || ["font-", "background-", "text-decoration-", "text-underline-", "text-emphasis-",
            "-webkit-text-", "animation-"].iter().any(|prefix| name.starts_with(prefix))
        || letter && (matches!(id, P::Float | P::InitialLetter | P::InitialLetterAlign | P::InitialLetterWrap
            | P::ShapeOutside | P::ShapeMargin | P::ShapeImageThreshold)
            || ["margin-", "padding-", "border-", "corner-", "box-shadow"].iter().any(|prefix| name.starts_with(prefix)))
}

/// CSS Pseudo 4 §4.2. The originating list item controls marker generation and placement.
fn applies_to_marker(id: PropId) -> bool {
    use PropId as P;
    matches!(id, P::Color | P::Content | P::Quotes | P::Cursor | P::LineHeight | P::UnicodeBidi
        | P::TextIndent | P::Hyphens | P::LetterSpacing | P::LineBreak | P::OverflowWrap | P::TabSize | P::WordBreak
        | P::WordSpacing | P::TextCombineUpright | P::TextShadow | P::TextTransform | P::TextDecorationSkipInk)
        || ["font-", "white-space", "text-wrap", "text-emphasis-", "animation-", "transition-"]
            .iter().any(|prefix| id.name().starts_with(prefix))
}

/// CSS Pseudo 4 §3.1. Highlight-relative lengths use the originating element's font.
fn applies_to_highlight(id: PropId) -> bool {
    use PropId as P;
    matches!(id, P::Color | P::BackgroundColor | P::TextShadow | P::Fill | P::Stroke
        | P::StrokeWidth | P::TextUnderlineOffset | P::Opacity)
        || ["text-decoration-", "-webkit-text-fill-", "-webkit-text-stroke-", "animation-", "transition-"]
            .iter().any(|prefix| id.name().starts_with(prefix))
}

struct LayerNode {
    name: String,
    children: Vec<u32>,
}

/// The cascade layers of a style engine; node 0 is the implicit outer
/// layer that holds the unlayered rules.
pub(crate) struct LayerTree {
    nodes: Vec<LayerNode>,
}

impl LayerTree {
    pub(crate) fn new() -> Self {
        Self { nodes: vec![LayerNode { name: String::new(), children: Vec::new() }] }
    }

    /// The node of `path` under `parent`, made in first-seen order; an empty
    /// path is a new anonymous layer.
    pub(crate) fn intern(&mut self, parent: u32, path: &[String]) -> u32 {
        let push = |nodes: &mut Vec<LayerNode>, at: u32, name: String| {
            nodes.push(LayerNode { name, children: Vec::new() });
            let id = nodes.len() as u32 - 1;
            nodes[at as usize].children.push(id);
            id
        };
        if path.is_empty() {
            return push(&mut self.nodes, parent, String::new());
        }
        let mut at = parent;
        for seg in path {
            let found = self.nodes[at as usize].children.iter().copied().find(|&c| self.nodes[c as usize].name == *seg);
            at = match found {
                Some(c) => c,
                None => push(&mut self.nodes, at, seg.clone()),
            };
        }
        at
    }

    /// Cascade order per node, by a post-order walk: a layer's sub-layers
    /// precede it, earlier siblings precede later ones, and the unlayered
    /// node comes last. O(layers).
    pub(crate) fn compute_ranks(&self) -> Vec<u32> {
        let mut ranks = vec![0; self.nodes.len()];
        let mut next = 0;
        let mut stack = vec![(0u32, 0usize)];
        while let Some((node, child)) = stack.pop() {
            match self.nodes[node as usize].children.get(child) {
                Some(&c) => {
                    stack.push((node, child + 1));
                    stack.push((c, 0));
                }
                None => {
                    ranks[node as usize] = next;
                    next += 1;
                }
            }
        }
        ranks
    }
}

/// The properties whose author-level value takes the native look off a button, text field or
/// select (CSS UI 4 §7.2).
const FACE_BITS: [u32; PropId::COUNT] = {
    use PropId as P;
    let properties = [
        P::BackgroundColor, P::BackgroundImage, P::BackgroundAttachment, P::BackgroundClip, P::BackgroundOrigin,
        P::BackgroundPositionX, P::BackgroundPositionY, P::BackgroundSize,
        P::BorderTopWidth, P::BorderRightWidth, P::BorderBottomWidth, P::BorderLeftWidth,
        P::BorderTopStyle, P::BorderRightStyle, P::BorderBottomStyle, P::BorderLeftStyle,
        P::BorderTopColor, P::BorderRightColor, P::BorderBottomColor, P::BorderLeftColor,
        P::BorderTopLeftRadius, P::BorderTopRightRadius, P::BorderBottomRightRadius, P::BorderBottomLeftRadius,
        P::BorderImageSource, P::BorderImageOutset, P::BorderImageRepeat, P::BorderImageSlice, P::BorderImageWidth,
    ];
    let mut bits = [0; PropId::COUNT];
    let mut i = 0;
    while i < properties.len() {
        bits[properties[i] as usize] = 1 << i;
        i += 1;
    }
    bits
};

pub(crate) use crate::cascade_revert::{RevertKind, Stage};

/// A part as exposed in the tree containing this host, or (`slotted`) a further slot the
/// element reaches through the one it is assigned to.
pub struct PartLevel<'a, E: SelectorElement> {
    pub engine: &'a StyleEngine,
    /// The part's host in that tree, or the further slot.
    pub host: E,
    pub names: Vec<String>,
    /// The level answers `::slotted()` rules, nearest slot first after `slotted_engine`.
    pub slotted: bool,
    /// The host of the tree `engine` styles, as its `:host::part()` rules see it, with the
    /// names it exposes the part by.
    pub own: Option<(E, Vec<String>)>,
}

/// The shadow tree contexts of one element, beyond its own tree.
pub struct ShadowStyleCtx<'a, E: SelectorElement> {
    pub parts: &'a [PartLevel<'a, E>],
    /// The engine of the shadow tree the element hosts, and the element as
    /// that tree's `:host` rules see it.
    pub host_engine: Option<(&'a StyleEngine, E)>,
    /// The engine of the shadow tree the element is slotted into, and the
    /// slot it is assigned to.
    pub slotted_engine: Option<(&'a StyleEngine, E)>,
}

impl<E: SelectorElement> Default for ShadowStyleCtx<'_, E> {
    fn default() -> Self {
        ShadowStyleCtx { host_engine: None, slotted_engine: None, parts: &[] }
    }
}

impl<'a, E: SelectorElement> ShadowStyleCtx<'a, E> {
    /// Tree-scoped names are looked up where a declaration was written.
    pub(crate) fn registry(&self, context: usize, own: &'a crate::Registry) -> &'a crate::Registry {
        let engine = match context {
            2 => self.host_engine.map(|(engine, _)| engine),
            3 => self.slotted_engine.map(|(engine, _)| engine),
            crate::cascade_match::PART_CONTEXT.. => Some(self.parts[context - crate::cascade_match::PART_CONTEXT].engine),
            _ => None,
        };
        engine.map_or(own, StyleEngine::registry)
    }
}

impl StyleEngine {
    /// Computes the style of `el`, as `compute_style` does, with the
    /// presentational `hints` of its document and its shadow contexts.
    pub fn compute_style_scoped<E: SelectorElement>(
        &self,
        el: E,
        parent: Option<&ComputedStyle>,
        inline: &[Declaration],
        vp: ViewportCtx,
        hints: Option<&RuleSet>,
        shadow: ShadowStyleCtx<'_, E>,
    ) -> ComputedStyle {
        self.compute_style_scoped_cq(el, parent, inline, vp, hints, shadow, ContainerScope::EMPTY)
    }

    /// Computes a scoped style with container queries. Pass the query containers
    /// among `el`'s ancestors, outermost first, excluding `el`. Each entry
    /// carries its names, type and previous layout pass's content-box size.
    pub fn compute_style_scoped_cq<E: SelectorElement>(
        &self, el: E, parent: Option<&ComputedStyle>, inline: &[Declaration], vp: ViewportCtx,
        hints: Option<&RuleSet>, shadow: ShadowStyleCtx<'_, E>, containers: ContainerScope<'_>,
    ) -> ComputedStyle {
        self.compute_style_scoped_cq_bloom(el, parent, inline, vp, hints, shadow, containers, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compute_style_scoped_cq_bloom<E: SelectorElement>(
        &self,
        el: E,
        parent: Option<&ComputedStyle>,
        inline: &[Declaration],
        vp: ViewportCtx,
        hints: Option<&RuleSet>,
        shadow: ShadowStyleCtx<'_, E>,
        containers: ContainerScope<'_>,
        ancestor_bloom: Option<crate::bloom::AncestorBloom>,
    ) -> ComputedStyle {
        with_scratch(|scratch| self.compute_style_scoped_cq_bloom_with_scratch(
            el, parent, inline, vp, hints, shadow, containers, ancestor_bloom.as_ref(), scratch,
        ))
    }

    /// `compute_style`, with the custom properties in `extra_tainted` (values an animation or a
    /// transition derived from `attr()`) kept `attr()`-tainted where their declaration wins, so
    /// their dependents fail the URL check like the originals (CSS Values 5 §7.7).
    pub fn compute_style_with_custom_taint<E: SelectorElement>(
        &self, el: E, parent: Option<&ComputedStyle>, inline: &[Declaration], vp: ViewportCtx, extra_tainted: &[String],
    ) -> ComputedStyle {
        let _taint = crate::attr::ExtraTaintGuard::push(extra_tainted);
        self.compute_style(el, parent, inline, vp)
    }

    /// Computes a scoped style with a worker's reusable buffers and optional strict-ancestor bloom.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_style_scoped_cq_bloom_with_scratch<E: SelectorElement>(
        &self, el: E, parent: Option<&ComputedStyle>, inline: &[Declaration], vp: ViewportCtx,
        hints: Option<&RuleSet>, shadow: ShadowStyleCtx<'_, E>, containers: ContainerScope<'_>,
        bloom: Option<&AncestorBloom>, scratch: &mut StyleScratch,
    ) -> ComputedStyle {
        let inline = (!inline.is_empty()).then(|| prepare_block(inline));
        self.compute_style_scoped_cq_bloom_with_prepared_inline_scratch(
            el, parent, inline.as_ref(), vp, hints, shadow, containers, bloom, scratch,
        )
    }

    /// Parses and prepares a `style` attribute's declarations once, for a caller that keeps the
    /// block (keyed by the attribute's text) across passes and hands it to
    /// [`Self::compute_style_scoped_cq_bloom_with_prepared_inline_scratch`]. `None` when the
    /// attribute declares nothing, as `parse_inline_style` returning no declaration.
    pub fn prepare_inline_block(css: &str) -> Option<Arc<Block>> {
        let decls = crate::parse_inline_style(css);
        if decls.is_empty() {
            return None;
        }
        let mut block = prepare_block(&decls);
        block.normal.shrink_to_fit();
        block.important.shrink_to_fit();
        Some(Arc::new(block))
    }

    /// [`Self::compute_style_scoped_cq_bloom_with_scratch`] with the `style` attribute already
    /// prepared ([`Self::prepare_inline_block`]): no parse and no preparation per pass.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_style_scoped_cq_bloom_with_prepared_inline_scratch<E: SelectorElement>(
        &self, el: E, parent: Option<&ComputedStyle>, inline: Option<&Block>, vp: ViewportCtx,
        hints: Option<&RuleSet>, shadow: ShadowStyleCtx<'_, E>, containers: ContainerScope<'_>,
        bloom: Option<&AncestorBloom>, scratch: &mut StyleScratch,
    ) -> ComputedStyle {
        let queries = containers.queries(vp, parent, shadow.slotted_engine.map(|(_, slot)| slot)
            .or_else(|| el.parent_element()).or_else(|| el.shadow_host_above()));
        let flags = self.collect_cascade(el, None, queries, inline, hints, &shadow, bloom, scratch)
            .expect("an ordinary element always has a computed style");
        let mut style = self.compute(el, None, parent, inline, vp, hints, &shadow, containers, flags, scratch);
        if style.box_style.paint.appearance_none {
            if let Some(parts) = crate::ua::control_parts(el, &style, |pe, parent| {
                self.matched_pseudo(el, pe, parent, vp, &shadow, containers, bloom, scratch)
            }) {
                style.box_style.ext.get_or_insert_with(Default::default).control_parts = Some(Arc::new(parts));
            }
        }
        if self.has_scoped_pseudo(PseudoElement::FirstLine, &shadow) {
            if let Some(line) = self.matched_pseudo(el, PseudoElement::FirstLine, &style, vp, &shadow, containers, bloom, scratch) {
                style.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(line));
            }
        }
        // Only a box in the top layer has a backdrop, and few are: no rule index check is needed.
        if el.is_modal() || el.is_popover_open() || el.is_fullscreen() {
            if let Some(backdrop) = self.matched_pseudo(el, PseudoElement::Backdrop, &style, vp, &shadow, containers, bloom, scratch) {
                style.box_style.ext.get_or_insert_with(Default::default).backdrop = Some(Arc::new(backdrop));
            }
        }
        if self.has_scoped_pseudo(PseudoElement::FirstLetter, &shadow) {
            let letter = self.matched_pseudo(el, PseudoElement::FirstLetter, &style, vp, &shadow, containers, bloom, scratch);
            style.box_style.first_letter = letter.map(|mut letter| {
                let (ahem, _) = self.rules.primary_font(&style.inherited);
                crate::initial_letter::apply(&mut letter, &style, &self.font_units, ahem);
                Arc::new(letter)
            });
        }
        style
    }

    /// Computes a pseudo-element's style, as `compute_pseudo_style` does,
    /// with `:host::before` and `::slotted(...)::before` rules too.
    pub fn compute_pseudo_style_scoped<E: SelectorElement>(
        &self,
        el: E,
        pseudo: PseudoElement,
        element_style: &ComputedStyle,
        vp: ViewportCtx,
        shadow: ShadowStyleCtx<'_, E>,
    ) -> Option<ComputedStyle> {
        self.compute_pseudo_style_scoped_cq(el, pseudo, element_style, vp, shadow, ContainerScope::EMPTY)
    }

    /// Computes a scoped pseudo-element style. Pass the originating element's
    /// ancestor query containers, outermost first, excluding `el`, with their
    /// names, types and previous layout pass's content-box sizes.
    pub fn compute_pseudo_style_scoped_cq<E: SelectorElement>(
        &self, el: E, pseudo: PseudoElement, element_style: &ComputedStyle, vp: ViewportCtx,
        shadow: ShadowStyleCtx<'_, E>, containers: ContainerScope<'_>,
    ) -> Option<ComputedStyle> {
        with_scratch(|scratch| self.compute_pseudo_style_scoped_cq_bloom_with_scratch(
            el, pseudo, element_style, vp, shadow, containers, None, scratch,
        ))
    }

    /// Whether this engine contains rules for the pseudo in any of its selector buckets.
    pub fn has_pseudo_rules(&self, pseudo: PseudoElement) -> bool {
        if pseudo == PseudoElement::Other { self.rules.has_other_pseudo }
        else { self.rules.pseudo_mask & (pseudo.mask() | crate::carousel_props::alias_mask(pseudo, u64::MAX)) != 0 }
    }

    fn has_scoped_pseudo<E: SelectorElement>(&self, pseudo: PseudoElement, shadow: &ShadowStyleCtx<'_, E>) -> bool {
        self.has_pseudo_rules(pseudo)
            || shadow.parts.iter().any(|level| level.engine.has_pseudo_rules(pseudo))
            || shadow.host_engine.is_some_and(|(engine, _)| engine.has_pseudo_rules(pseudo))
            || shadow.slotted_engine.is_some_and(|(engine, _)| engine.has_pseudo_rules(pseudo))
    }

    /// Computes a pseudo style using an optional strict-ancestor bloom and reusable worker buffers.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_pseudo_style_scoped_cq_bloom_with_scratch<E: SelectorElement>(
        &self, el: E, pseudo: PseudoElement, element_style: &ComputedStyle, vp: ViewportCtx,
        shadow: ShadowStyleCtx<'_, E>, containers: ContainerScope<'_>,
        bloom: Option<&AncestorBloom>, scratch: &mut StyleScratch,
    ) -> Option<ComputedStyle> {
        if !self.has_scoped_pseudo(pseudo, &shadow) { return None; }
        self.matched_pseudo(el, pseudo, element_style, vp, &shadow, containers, bloom, scratch)
    }

    /// Compute `::highlight(name)` for a range of the named highlight. Names are decoded
    /// identifiers, as in the document registry. The range index is one-based.
    pub fn compute_highlight_style<E: SelectorElement>(
        &self, el: E, name: &str, range_index: u32, element_style: &ComputedStyle, vp: ViewportCtx,
    ) -> Option<ComputedStyle> {
        if !self.has_pseudo_rules(PseudoElement::Highlight) { return None; }
        with_scratch(|scratch| {
            scratch.highlight_name.push_str(name);
            scratch.range_index = range_index;
            let style = self.matched_pseudo(el, PseudoElement::Highlight, element_style, vp,
                &ShadowStyleCtx::default(), ContainerScope::EMPTY, None, scratch);
            scratch.highlight_name.clear();
            scratch.range_index = 0;
            style
        })
    }

    /// The `::marker` style of a list item no page rule styles: the UA's defaults over
    /// what the marker inherits.
    pub fn compute_list_marker_style<E: SelectorElement>(
        &self, el: E, element_style: &ComputedStyle, vp: ViewportCtx,
    ) -> Option<ComputedStyle> {
        with_scratch(|scratch| self.matched_pseudo(el, PseudoElement::Marker, element_style, vp,
            &ShadowStyleCtx::default(), ContainerScope::EMPTY, None, scratch))
    }

    fn matched_pseudo<E: SelectorElement>(
        &self, el: E, pseudo: PseudoElement, element_style: &ComputedStyle, vp: ViewportCtx,
        shadow: &ShadowStyleCtx<'_, E>, containers: ContainerScope<'_>,
        bloom: Option<&AncestorBloom>, scratch: &mut StyleScratch,
    ) -> Option<ComputedStyle> {
        let queries = containers.queries(vp, Some(element_style), Some(el));
        scratch.pseudo_alias_mask = pseudo.scroll_button_aliases(&element_style.inherited).iter().fold(0, |m, p| m | p.mask());
        let flags = self.collect_cascade(el, Some(pseudo), queries, None, None, shadow, bloom, scratch);
        // A first letter inherits through the first line. Style queries still see the originating element.
        let parent = if pseudo == PseudoElement::FirstLetter {
            element_style.box_style.ext.as_ref().and_then(|e| e.first_line.as_deref()).unwrap_or(element_style)
        } else {
            element_style
        };
        let mut style = flags.map(|flags| self.compute(el, Some(pseudo), Some(parent), None, vp, None, shadow, containers, flags, scratch));
        scratch.pseudo_alias_mask = 0;
        // Only a list item generates a marker. Its display is not part of the inherited-style cache key.
        if pseudo == PseudoElement::Marker && element_style.box_style.display == Display::ListItem {
            if let Some(marker) = style.as_mut() {
                let inside = element_style.inherited.ext.as_ref().and_then(|e| e.extra(PropId::ListStylePosition)) == Some("inside");
                marker.box_style.display = if inside { Display::Inline } else { Display::InlineBlock };
                marker.box_style.ext.get_or_insert_with(Default::default).is_marker = true;
            }
        }
        style
    }

    /// `compute_pseudo_style`, with the pseudo-classes written after the
    /// pseudo-element (`::scroll-marker:target-current`,
    /// `::scroll-button(up):disabled`, `::before:hover`) tested against `state`.
    pub fn compute_pseudo_style_with_state<E: SelectorElement>(
        &self, el: E, pseudo: PseudoElement, element_style: &ComputedStyle, vp: ViewportCtx, state: PseudoElemState,
        containers: ContainerScope<'_>,
    ) -> Option<ComputedStyle> {
        with_scratch(|scratch| self.compute_pseudo_style_scoped_cq_bloom_with_state_and_scratch(
            el, pseudo, element_style, vp, ShadowStyleCtx::default(), containers, None, state, scratch,
        ))
    }

    /// `compute_pseudo_style_scoped_cq_bloom_with_scratch` with the pseudo-element's `state`.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_pseudo_style_scoped_cq_bloom_with_state_and_scratch<E: SelectorElement>(
        &self, el: E, pseudo: PseudoElement, element_style: &ComputedStyle, vp: ViewportCtx,
        shadow: ShadowStyleCtx<'_, E>, containers: ContainerScope<'_>,
        bloom: Option<&AncestorBloom>, state: PseudoElemState, scratch: &mut StyleScratch,
    ) -> Option<ComputedStyle> {
        scratch.pseudo_state = state;
        let style = self.compute_pseudo_style_scoped_cq_bloom_with_scratch(el, pseudo, element_style, vp, shadow, containers, bloom, scratch);
        scratch.pseudo_state = PseudoElemState::default();
        style
    }

    /// The style of `el` or its `pseudo` from the declarations `collect_cascade` left in
    /// `scratch`, from the matched-properties cache when an equal cascade ran before.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compute<E: SelectorElement>(
        &self,
        el: E,
        pseudo: Option<PseudoElement>,
        parent: Option<&ComputedStyle>,
        inline: Option<&Block>,
        vp: ViewportCtx,
        hints: Option<&RuleSet>,
        shadow: &ShadowStyleCtx<'_, E>,
        containers: ContainerScope<'_>,
        flags: u8,
        scratch: &mut StyleScratch,
    ) -> ComputedStyle {
        // A nested call can read a sibling index or an element-scoped draw.
        // Keep ordinary function calls eligible for matched-style sharing.
        let mut flags = flags;
        if flags & BLOCK_CALLS_FUNCTION != 0 && (self.registry.functions.reads_tree()
            || shadow.host_engine.is_some_and(|(engine, _)| engine.registry.functions.reads_tree())
            || shadow.slotted_engine.is_some_and(|(engine, _)| engine.registry.functions.reads_tree())
            || shadow.parts.iter().any(|part| part.engine.registry.functions.reads_tree())) {
            flags |= BLOCK_HAS_SIBLING_FN;
        }
        let probe = self.matched_props_key(el, pseudo, parent, inline, vp, hints, shadow, containers, flags, scratch);
        if let Some((hash, parent)) = probe {
            if let Some(style) = scratch.matched_props.lookup(hash, parent) {
                return style;
            }
        }
        let (style, reads) = self.cascade_values(el, pseudo, parent, inline, vp, hints, shadow, containers, flags, scratch);
        if let Some((hash, parent)) = probe {
            let mut hint_blocks: Vec<Arc<Block>> = Vec::new();
            if let Some(hints) = hints {
                for &(_, st) in scratch.seq.iter().filter(|(_, st)| st.context == 1) {
                    let block = &hints.rules[st.rule_id as usize].block;
                    if hint_blocks.last().is_none_or(|last| !Arc::ptr_eq(last, block)) {
                        hint_blocks.push(Arc::clone(block));
                    }
                }
            }
            scratch.matched_props.insert(hash, parent, &style, reads, hint_blocks);
        }
        style
    }

    /// Fills `scratch.matched_props.key` with what this cascade's result depends on besides its
    /// parent, and returns its hash with the parent; `None` when the cache cannot answer it: a
    /// root, an inline style, a shadow context, tree counts, an attribute-tainted animation or an
    /// element with a language of its own (`content_language`; no declaration sets one, so the
    /// parent's is the one the cascade reads).
    #[allow(clippy::too_many_arguments)]
    fn matched_props_key<'p, E: SelectorElement>(
        &self, el: E, pseudo: Option<PseudoElement>, parent: Option<&'p ComputedStyle>, inline: Option<&Block>,
        vp: ViewportCtx, hints: Option<&RuleSet>, shadow: &ShadowStyleCtx<'_, E>, containers: ContainerScope<'_>,
        flags: u8, scratch: &mut StyleScratch,
    ) -> Option<(u64, &'p ComputedStyle)> {
        if !scratch.matched_props.enabled() || pseudo == Some(PseudoElement::Highlight) {
            return None;
        }
        let cacheable = |parent: &&ComputedStyle| inline.is_none() && shadow.host_engine.is_none()
            && shadow.slotted_engine.is_none() && shadow.parts.is_empty() && flags & BLOCK_HAS_SIBLING_FN == 0
            && !el.is_root() && !crate::attr::extra_taint_active()
            && (pseudo.is_some() || content_language(&el, parent.inherited.lang()).is_none());
        let Some(parent) = parent.filter(cacheable) else {
            scratch.matched_props.stats.uncacheable += 1;
            return None;
        };
        let (cq_width, cq_height) = containers.sizes();
        let size = |s: Option<f32>| s.map_or(u64::MAX, |v| u64::from(v.to_bits()));
        let key = &mut scratch.matched_props.key;
        key.clear();
        key.extend([
            self.epoch,
            u64::from(vp.width.to_bits()) | u64::from(vp.height.to_bits()) << 32,
            u64::from(vp.dpi.to_bits()) | u64::from(vp.dark_mode) << 32 | pseudo.map_or(0, |p| p as u64 + 1) << 40
                | u64::from(flags) << 56,
            size(cq_width),
            size(cq_height),
        ]);
        // One word per declaration block, whose entries follow in order. Under one epoch a rule of
        // the engine names its block, origin and layer; a hint set's rule is named by its block's
        // address too, which the entry keeps alive (the context says which words follow).
        let mut last = None;
        for &(_, st) in &scratch.seq {
            if last == Some(st) {
                continue;
            }
            last = Some(st);
            key.push(u64::from(st.rule_id) | (st.context as u64) << 32 | u64::from(st.important) << 40
                | u64::from(st.origin) << 41);
            if st.context == 1 {
                let block: *const Block = &*hints?.rules[st.rule_id as usize].block;
                key.push(block as usize as u64);
            }
        }
        Some((scratch.matched_props.hash(parent), parent))
    }

    /// The cascade itself: the style and what it read besides the declarations and the parent's
    /// inherited values, custom properties, blockification and grid context.
    #[allow(clippy::too_many_arguments)]
    fn cascade_values<E: SelectorElement>(
        &self,
        el: E,
        pseudo: Option<PseudoElement>,
        parent: Option<&ComputedStyle>,
        inline: Option<&Block>,
        vp: ViewportCtx,
        hints: Option<&RuleSet>,
        shadow: &ShadowStyleCtx<'_, E>,
        containers: ContainerScope<'_>,
        flags: u8,
        scratch: &mut StyleScratch,
    ) -> (ComputedStyle, CascadeReads) {
        let sources = Sources {
            doc: &self.rules, pres_hints: &self.pres_hints, hints, inline, parts: shadow.parts,
            host: shadow.host_engine.map(|(e, _)| &e.rules),
            slot: shadow.slotted_engine.map(|(e, _)| &e.rules),
        };
        let seq = || scratch.seq.iter().map(|&entry| (sources.declaration(entry), entry.1));
        let parent_style = parent.unwrap_or(&self.initial);

        let is_root = parent.is_none() || el.is_root();
        let is_doc_root = el.is_root() && pseudo.is_none();
        let (cq_width, cq_height) = containers.sizes();
        let needs_sibling = flags & BLOCK_HAS_SIBLING_FN != 0
            || (flags & (BLOCK_HAS_VAR_REF | BLOCK_HAS_CUSTOM_PROP) != 0
                && parent_style.custom_properties.has_sibling_fn_value());
        // Reads of the element itself, which make the result its own.
        let mut element_read = needs_sibling;
        // A registered property can turn an inherited token stream into
        // a length where it is declared. Ordinary custom properties keep
        // their tokens until a consumer substitutes them below.
        let mut reads_viewport = flags & BLOCK_VIEWPORT != 0
            || flags & BLOCK_HAS_CUSTOM_PROP != 0 && !self.registry.is_empty();
        let attr_read = std::cell::Cell::new(false);
        let counts = needs_sibling.then(|| crate::TreeCountCtx::for_element(el));
        let sibling_index = counts.map(|c| c.sibling_index);
        let sibling_count = counts.map(|c| c.sibling_count);
        let mut extras = crate::values::UnitExtras {
            accent: parent_style.inherited.accent_color,
            ahem: self.rules.primary_font(&parent_style.inherited).0,
            root_ahem: if is_root { false } else { parent_style.inherited.root_font_ahem },
            root_line_height: if is_root { None } else { Some(parent_style.inherited.root_line_height) },
            cq_width,
            cq_height,
            sibling_index,
            sibling_count,
            range_index: scratch.range_index,
            random_element: needs_sibling.then(|| crate::random_fn::element_key(el)),
            font_ratios: None,
            vertical: parent_style.inherited.writing_mode().is_vertical(),
        };
        let _extras_guard = crate::values::UnitExtrasGuard::push(extras);
        let parent_taint: &[String] = parent_style.inherited.ext.as_deref()
            .map_or(&[], |e| e.custom_taint.as_slice());
        let matches_container = |query: &crate::parser::ContainerRule| {
            attr_read.set(true);
            let parent = if pseudo.is_some() { Some(el) } else {
                shadow.slotted_engine.map(|(_, slot)| slot).or_else(|| el.parent_element()).or_else(|| el.shadow_host_above())
            };
            query.matches_call(containers, parent, parent_style, &self.registry, vp)
        };
        let mut builder = Builder::new(parent_style, &self.initial, vp);
        builder.markers = Some(&self.markers);
        let mut if_env = crate::if_fn::IfEnv {
            viewport: vp,
            container: Some(&matches_container),
            function_scope: None,
            color: crate::ColorCtx { current: parent_style.inherited.color, dark_mode: parent_style.inherited.color_scheme.is_dark(vp.dark_mode) },
            registry: &self.registry,
            parent_custom: &parent_style.custom_properties,
            parent_taint,
            length_ctx: crate::values::LengthCtx { line_height: None, ..builder.ctx },
        };

        // Pass 1: custom properties inherit, a registered one by its registration; the declared
        // ones are substituted with unified `var()`, `env()`, `attr()`, and `if()` resolution,
        // with CSS-wide keywords (`initial`, `inherit`, `unset`, `revert`, `revert-layer`, `revert-rule`).
        let rule_element = |st: Stage| {
            attr_read.set(true);
            st.context.checked_sub(crate::cascade_match::PART_CONTEXT)
                .map_or(el, |k| if shadow.parts[k].slotted { el } else { shadow.parts[k].host })
        };
        let get_attr = |st, name: &str| rule_element(st).attr(name).map(str::to_owned);
        let rule_registry = |st: Stage| shadow.registry(st.context, &self.registry);
        let resolve = |if_env: crate::if_fn::IfEnv<'_>, early: Option<&crate::attr::RegisteredReads>| {
            let (custom, mut taint_map, reads) = if flags & BLOCK_HAS_CUSTOM_PROP != 0 {
                crate::attr::resolve_custom_properties(seq(), &parent_style.custom_properties, &rule_registry, if_env, &get_attr, is_root, early)
            } else {
                (self.registry.base(&parent_style.custom_properties, &if_env.length_ctx), crate::attr::TaintMap::new(), Default::default())
            };
            // Inherit `attr()` taint for custom properties inherited from parent without redeclaration.
            for name in parent_taint {
                if !taint_map.contains_key(name) {
                    if let Some(toks) = custom.get(name) {
                        if parent_style.custom_properties.get(name).is_some_and(|pt| Arc::ptr_eq(pt, toks)) {
                            taint_map.insert(name.clone(), Arc::new(vec![true; toks.len()]));
                        }
                    }
                }
            }
            (custom, taint_map, reads)
        };
        let (mut custom, mut taint_map, mut reads) = resolve(if_env, None);
        // Track animation-tainted custom properties (inherited or derived via var()/ident() from tainted ones).
        let mut anim_taint: Vec<String> = parent_style.inherited.ext.as_deref()
            .map_or_else(Vec::new, |e| e.anim_taint.clone());
        if !anim_taint.is_empty() {
            // Keep inherited taint only for names not overwritten by untainted declarations, and propagate to dependents.
            let mut declared_raw: std::collections::HashMap<&str, &[Token]> = std::collections::HashMap::new();
            for (p, _) in seq() {
                if let Prepared::Custom(c) = p {
                    declared_raw.insert(c.name.as_str(), c.canonical.as_slice());
                }
            }
            anim_taint.retain(|n| !declared_raw.contains_key(n.as_str()));
            let mut changed = true;
            while changed {
                changed = false;
                for (&n, &toks) in &declared_raw {
                    if !anim_taint.iter().any(|x| x == n)
                        && toks.iter().any(|t| matches!(t, Token::Ident(id) if anim_taint.iter().any(|x| x == id)))
                    {
                        anim_taint.push(n.to_owned());
                        changed = true;
                    }
                }
            }
        }
        // Pass 1b: resolve `direction` early so inline-axis logical properties
        // map to the right physical side before `revert` and value computation.
        let mark_imp = |b: &mut Builder<'_>, id: PropId, st: Stage| {
            if st.important {
                b.bx.ext.get_or_insert_with(Default::default).set_important(id);
            }
        };
        // `writing-mode` likewise selects the physical side of every flow-relative property.
        let dir_entries = &mut scratch.dir_decls;
        let direction_props = [PropId::Direction, PropId::WritingMode];
        let line = matches!(pseudo, Some(PseudoElement::FirstLine | PseudoElement::FirstLetter));
        let marker = pseudo == Some(PseudoElement::Marker);
        let highlight = matches!(pseudo, Some(PseudoElement::Highlight | PseudoElement::Selection | PseudoElement::TargetText
            | PseudoElement::SearchText | PseudoElement::GrammarError | PseudoElement::SpellingError));
        for &early_id in if !line && !highlight && flags & BLOCK_HAS_DIR_WM != 0 { &direction_props[..] } else { &[] } {
            if marker && early_id == PropId::WritingMode { continue; }
            dir_entries.clear();
            for &entry in &scratch.seq {
                let (p, st) = (sources.declaration(entry), entry.1);
                match p {
                    Prepared::Longhand(id, _) if *id == early_id => {
                        dir_entries.push((Value::Specified(entry.0), st));
                    }
                    Prepared::CssWide(id, kw) if *id == early_id => dir_entries.push((Value::CssWide(*kw), st)),
                    Prepared::WithVar(v) if canonical_property(&v.name) == early_id.name() => {
                        let (name, tokens) = (&v.name, &v.tokens[..]);
                        let _counts = st.part_tree_counts();
                        let get_attr = |name: &str| rule_element(st).attr(name).map(str::to_owned);
                        let _scope = crate::random_fn::scope_for(name, tokens);
                        let env = if_env.for_rule(st.context, rule_registry(st));
                        let sub = crate::attr::substitute_property_tokens(tokens, &custom, &taint_map, env, &get_attr);
                        match sub {
                            Some(t) if !trim(&t).is_empty() && Builder::for_validation().apply_checked(early_id, trim(&t)) => {
                                dir_entries.push((Value::Substituted(t), st));
                            }
                            _ => dir_entries.push((Value::Unset, st)),
                        }
                    }
                    _ => {}
                }
            }
            if flags & BLOCK_MAY_REVERT != 0 && dir_entries.iter().any(|(v, st)| v.revert_kind(&sources, *st).is_some()) {
                let mut kept: Vec<(Value, Stage)> = Vec::with_capacity(dir_entries.len());
                for (v, st) in dir_entries.drain(..) {
                    if let Some(kind) = v.revert_kind(&sources, st) {
                        kept.retain(|(_, s)| !st.reverts(*s, kind));
                        if kept.is_empty() {
                            kept.push((Value::Unset, st));
                        }
                    } else {
                        kept.push((v, st));
                    }
                }
                *dir_entries = kept;
            }
            for (v, st) in dir_entries.iter() {
                let applied = match v {
                    Value::CssWide(kw) => Prepared::apply_css_wide(&mut builder, early_id, *kw),
                    _ => builder.apply_checked(early_id, trim(v.tokens(&sources, *st))),
                };
                if applied {
                    mark_imp(&mut builder, early_id, *st);
                }
            }
        }
        let rtl = builder.inherited.used_writing_space();
        builder.initial_justify_items();

        // Pass 2: substitute `var()`/`env()`/`attr()`/`if()` in properties, then compute values. A
        // substitution that fails, or gives a longhand an invalid value,
        // makes the declaration invalid at computed-value time: its
        // longhands are `unset` (Variables 1 §3.1).
        let longhands = &mut scratch.longhands;
        let expanded = &mut scratch.expanded;
        // Rebuild in cascade order when a registered value changes. Appending just
        // the substituted declarations would override later literal declarations.
        let mut expand = |longhands: &mut Vec<(PropId, Value, Stage)>, custom: &Arc<CustomProperties>,
            taint_map: &crate::attr::TaintMap, reads: &crate::attr::RegisteredReads, if_env: crate::if_fn::IfEnv<'_>| {
            longhands.clear();
            let custom_no_anim_taint: Option<Arc<CustomProperties>> = (!anim_taint.is_empty()).then(|| {
                let hidden = anim_taint.iter().map(|n| (Arc::from(n.as_str()), None)).collect();
                CustomProperties::with_delta(Arc::clone(custom), hidden)
            });
            for &entry in &scratch.seq {
                let (p, st) = (sources.declaration(entry), entry.1);
                match p {
                    Prepared::Longhand(PropId::Direction | PropId::WritingMode, _)
                    | Prepared::CssWide(PropId::Direction | PropId::WritingMode, _) => {}
                    Prepared::Color(id, colors, _) => longhands.push((*id, Value::Color(*colors), st)),
                    Prepared::CssWide(id, kw) => longhands.push((*id, Value::CssWide(*kw), st)),
                    Prepared::Fast(id, value) => longhands.push((*id, Value::Fast(*value), st)),
                    Prepared::Longhand(id, _) => longhands.push((*id, Value::Specified(entry.0), st)),
                    Prepared::Logical(lp, _) => longhands.push((lp.resolve(rtl), Value::Specified(entry.0), st)),
                    Prepared::WithVar(v) if matches!(canonical_property(&v.name), "direction" | "writing-mode") => {}
                    Prepared::WithVar(v) => {
                        let (name, tokens) = (&v.name, &v.tokens[..]);
                        expanded.clear();
                        let _counts = st.part_tree_counts();
                        let get_attr = |name: &str| rule_element(st).attr(name).map(str::to_owned);
                        let _scope = crate::random_fn::scope_for(name, tokens);
                        let cycle = match canonical_property(name) {
                            "font-size" => reads.font_cycle,
                            "line-height" => reads.line_cycle,
                            "font" => reads.font_cycle || reads.line_cycle,
                            _ => false,
                        };
                        let sub_custom = if matches!(canonical_property(name), "animation" | "animation-name") {
                            custom_no_anim_taint.as_ref().unwrap_or(custom)
                        } else {
                            custom
                        };
                        let env = if_env.for_rule(st.context, rule_registry(st));
                        let valid = !cycle && crate::attr::substitute_property_tokens(tokens, sub_custom, taint_map, env, &get_attr)
                            .is_some_and(|mut t| {
                                use crate::values::RelativeUnit;
                                reads_viewport |= t.iter().any(|token| matches!(RelativeUnit::of_token(token),
                                    Some(RelativeUnit::Viewport | RelativeUnit::Container)));
                                crate::random_fn::canonicalize_random(name, &mut t);
                                let t = trim(&t);
                                if t.is_empty() || !crate::logical::expand_for_direction(name, t, rtl, expanded) {
                                    return false;
                                }
                                let mut check = Builder::for_validation();
                                expanded.iter().all(|(id, v)| check.apply_checked(*id, trim(v)))
                            });
                        if valid {
                            longhands.extend(expanded.drain(..).map(|(id, v)| (id, Value::Substituted(v), st)));
                        } else {
                            let ids = crate::logical::prop_ids_for_direction(name, rtl);
                            longhands.extend(ids.into_iter().map(|id| (id, Value::Unset, st)));
                        }
                    }
                    Prepared::Custom(..) => {}
                }
            }
            if line {
                longhands.retain(|(id, ..)| applies_to_line(*id, pseudo == Some(PseudoElement::FirstLetter)));
            } else if highlight {
                longhands.retain(|(id, ..)| applies_to_highlight(*id));
            } else if marker {
                longhands.retain(|(id, ..)| applies_to_marker(*id));
            }
            if flags & BLOCK_MAY_REVERT != 0 && longhands.iter().any(|(_, v, st)| v.revert_kind(&sources, *st).is_some()) {
                // Only with `revert`/`revert-layer`/`revert-rule` in play: O(n) per such entry.
                let mut kept: Vec<(PropId, Value, Stage)> = Vec::with_capacity(longhands.len());
                let mut last_norm_rev_layer: crate::FastMap<PropId, Stage> = Default::default();
                for (id, v, st) in longhands.drain(..) {
                    let Some(kind) = v.revert_kind(&sources, st) else {
                        if !st.important {
                            last_norm_rev_layer.remove(&id);
                        }
                        kept.push((id, v, st));
                        continue;
                    };
                    if kind == RevertKind::Layer && !st.important {
                        last_norm_rev_layer.insert(id, st);
                    } else if kind == RevertKind::Rule && st.important {
                        // CSS Cascade 5 (w3c/csswg-drafts#13916): `revert-rule !important` in an earlier
                        // layer falling back to normal `revert-layer` in a higher layer forms a cycle -> `unset`.
                        let has_imp_below = kept.iter().any(|(i, _, s)| *i == id && s.important && !st.reverts(*s, kind));
                        if !has_imp_below
                            && last_norm_rev_layer
                                .get(&id)
                                .is_some_and(|ns| ns.origin == st.origin && ns.context == st.context && ns.layer_rank > st.layer_rank)
                        {
                            kept.retain(|(i, ..)| *i != id);
                            kept.push((id, Value::Reverted, st));
                            continue;
                        }
                    }
                    // With no earlier declaration, the builder already supplies
                    // the default. A synthetic unset would overwrite components
                    // contributed by a surviving compact vertical-align value.
                    kept.retain(|(i, _, s)| !(*i == id && st.reverts(*s, kind)));
                }
                *longhands = kept;
            }
        };
        expand(longhands, &custom, &taint_map, &reads, if_env);

        // `light-dark()` in a colour reads the scheme; `em` and `currentcolor` in every other
        // property read the font size and the colour.
        let mut appearance = false;
        for (id, v, st) in longhands.iter().filter(|(id, ..)| matches!(*id, PropId::ColorScheme | PropId::Appearance)) {
            if v.apply(&mut builder, *id, &sources, *st) {
                mark_imp(&mut builder, *id, *st);
                appearance |= *id == PropId::Appearance;
            }
        }
        let base_appearance = appearance && builder.bx.ext.as_ref().and_then(|e| e.extra(PropId::Appearance)).is_some_and(|s|
            s == "base" || s == "base-select" && el.local_name() == "select");
        if builder.dark_mode != if_env.color.dark_mode && !self.registry.is_empty() {
            if_env.color.dark_mode = builder.dark_mode;
            if seq().any(|(p, _)| matches!(p, Prepared::Custom(c) if self.registry.get(&c.name).is_some())) {
                (custom, taint_map, reads) = resolve(if_env, None);
                expand(longhands, &custom, &taint_map, &reads, if_env);
            }
        }
        if base_appearance {
            element_read = true;
            crate::ua::base_appearance(el, pseudo, longhands);
        }
        // CSS Values 4 §6.1.2. Unconditional root bars reduce the basis of
        // viewport units, while media queries keep the full viewport.
        let root_scrollbar = |id| is_doc_root && matches!(id, PropId::OverflowX | PropId::OverflowY
            | PropId::ScrollbarWidth | PropId::ScrollbarGutter | PropId::ScrollbarColor);
        if is_doc_root {
            for (id, v, st) in longhands.iter().filter(|(id, ..)| root_scrollbar(*id)) {
                if v.apply(&mut builder, *id, &sources, *st) { mark_imp(&mut builder, *id, *st); }
            }
            let b = &builder.bx;
            let (x, y) = b.fixed_scrollbars(&builder.inherited, b.overflow_x, b.overflow_y);
            let g = b.scrollbar_edges(&builder.inherited, x, y);
            let (dx, dy) = (g.horizontal(), g.vertical());
            if dx > 0. || dy > 0. {
                let inherited = Arc::make_mut(&mut builder.inherited);
                Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).viewport_gutters = (dx, dy);
                builder.ctx.viewport_width = (vp.width - dx).max(0.);
                builder.ctx.viewport_height = (vp.height - dy).max(0.);
            }
        }
        // Resolve accent keywords in accent-color against the parent. When
        // currentcolor wins, use the parent colour to break a mutual cycle
        // with color, then resolve against this element's own foreground.
        for (id, v, st) in longhands.iter().filter(|(id, ..)| *id == PropId::AccentColor) {
            if v.apply(&mut builder, *id, &sources, *st) {
                mark_imp(&mut builder, *id, *st);
            }
        }
        extras.accent = builder.inherited.accent_color;
        let mut font_changed = false;
        for (id, v, st) in longhands.iter().filter(|(id, ..)| *id == PropId::MathDepth) {
            if v.apply(&mut builder, *id, &sources, *st) { mark_imp(&mut builder, *id, *st); }
        }
        builder.compute_math_depth();
        for (id, v, st) in longhands.iter().filter(|(id, ..)| matches!(*id, PropId::FontFamily | PropId::FontWeight | PropId::FontStyle | PropId::TextOrientation)) {
            if v.apply(&mut builder, *id, &sources, *st) {
                font_changed = true;
                mark_imp(&mut builder, *id, *st);
            }
        }
        let has_font_units = !self.font_units.is_empty();
        // CSS Values §6.1.1. Resolve the whole font against the parent's metrics before
        // applying the element's own face and size adjustment to the remaining lengths.
        let font_metric_property = |id| matches!(id, PropId::FontSize | PropId::FontSizeAdjust
            | PropId::FontWidth | PropId::FontFeatureSettings | PropId::FontVariationSettings
            | PropId::FontPalette | PropId::FontVariantAlternates);
        let vertical = builder.inherited.writing_mode().is_vertical();
        let same_font = !font_changed && vertical == parent_style.inherited.writing_mode().is_vertical();
        let parent_ratios = if has_font_units && (same_font || longhands.iter().any(|(id, ..)| font_metric_property(*id))) {
            crate::font_units::for_style(&self.font_units, &parent_style.inherited)
        } else { None };
        extras.vertical = vertical;
        extras.font_ratios = parent_ratios;
        crate::values::set_unit_extras(extras);
        let early = |id: PropId| font_metric_property(id) || root_scrollbar(id) || matches!(id, PropId::Direction | PropId::MathDepth
            | PropId::AccentColor | PropId::Color | PropId::ColorScheme | PropId::Appearance
            | PropId::FontFamily | PropId::FontWeight | PropId::FontStyle | PropId::TextOrientation | PropId::LineHeight);
        for (id, v, st) in longhands.iter().filter(|(id, ..)| font_metric_property(*id) || *id == PropId::Color) {
            if v.apply(&mut builder, *id, &sources, *st) { mark_imp(&mut builder, *id, *st); }
        }
        if builder.inherited.ext.as_ref().is_some_and(|e| e.accent_color_current) {
            let color = builder.inherited.color;
            set_inh!(builder, accent_color, Some(color));
            extras.accent = Some(color);
        }
        let (ahem, font_metrics) = self.rules.primary_font(&builder.inherited);
        extras.ahem = ahem;
        extras.font_ratios = if !has_font_units {
            None
        } else if same_font {
            parent_ratios
        } else {
            crate::font_units::for_style(&self.font_units, &builder.inherited)
        };
        let adjust = builder.inherited.ext.as_ref().and_then(|e| e.extra(PropId::FontSizeAdjust));
        let adjusted = adjust.and_then(|value| crate::font_units::size_adjust(value, extras.font_ratios, extras.ahem));
        let scale = adjusted.as_ref().map(|a| a.0).or_else(|| font_metrics.and_then(|m| m.size_adjust))
            .filter(|s| *s != 1.0);
        let from_font = adjust.is_some_and(|value| value.ends_with("from-font"));
        if from_font || builder.inherited.ext.as_ref().and_then(|e| e.size_scale) != scale
            || builder.inherited.ext.as_ref().and_then(|e| e.font_metrics.as_ref()) != font_metrics {
            let mut e = builder.inherited.ext.as_deref().cloned().unwrap_or_default();
            e.size_scale = scale;
            e.font_metrics = font_metrics.cloned();
            if let Some((_, computed, _)) = adjusted.as_ref().filter(|_| from_font) {
                e.set_extra(PropId::FontSizeAdjust, Some(computed.clone()));
            }
            Arc::make_mut(&mut builder.inherited).ext = Some(Arc::new(e));
        }
        if let Some((_, _, units)) = adjusted {
            extras.font_ratios = Some(units);
        }
        crate::values::set_unit_extras(extras);
        builder.ctx.font_size = builder.inherited.font_size;
        if is_root {
            builder.ctx.root_font_size = builder.inherited.font_size;
            extras.root_ahem = extras.ahem;
            // CSS Values 4 §6.1.1: `rlh` on the root element's `line-height` uses the
            // initial root line height (from initial `font-size` and `line-height`), not
            // the root element's newly computed `font-size`.
            extras.root_line_height = Some(self.initial.inherited.line_height_px(self.initial.inherited.font_size * 1.2));
            crate::values::set_unit_extras(extras);
        }
        // A registered em length can itself supply line-height. Resolve that
        // substitution after font-size, and defer lh lengths until line-height.
        let calls = flags & BLOCK_CALLS_FUNCTION != 0;
        let before_line = (reads.font_relative && reads.line_substitution || calls && builder.ctx.font_size != if_env.length_ctx.font_size
            && longhands.iter().any(|(id, ..)| *id == PropId::LineHeight)) && !reads.line_cycle;
        let after_line = reads.line_relative || calls || !before_line && (reads.font_relative
            || reads.current_color && if_env.color.current != builder.inherited.color);
        let foreground = builder.inherited.color;
        let mut refresh = |longhands: &mut Vec<(PropId, Value, Stage)>, ctx| {
            if_env.length_ctx = ctx;
            if_env.color.current = foreground;
            let late;
            (custom, taint_map, late) = resolve(if_env, Some(&reads));
            if flags & BLOCK_HAS_VAR_REF != 0 {
                expand(longhands, &custom, &taint_map, &late, if_env);
                if base_appearance { crate::ua::base_appearance(el, pseudo, longhands); }
            }
        };
        if before_line { refresh(longhands, builder.ctx); }
        // `lh` in every other property reads the line height.
        for (id, v, st) in longhands.iter().filter(|(id, ..)| *id == PropId::LineHeight) {
            if v.apply(&mut builder, *id, &sources, *st) { mark_imp(&mut builder, *id, *st); }
        }
        let lh_px = builder.inherited.line_height_px(builder.inherited.font_size * 1.2);
        builder.ctx.line_height = Some(lh_px);
        if is_root {
            extras.root_line_height = Some(lh_px);
            crate::values::set_unit_extras(extras);
            set_inh!(builder, root_line_height, lh_px);
            set_inh!(builder, root_font_ahem, extras.ahem);
        }
        if after_line { refresh(longhands, builder.ctx); }
        // The origin of the declaration that wins each property a native control's look depends on.
        let mut author = 0u32;
        let mut anchor_tree: Option<(usize, crate::AnchorTree)> = None;
        let mut marker_rules = None;
        let mut content_rules = None;
        let mut highlight_opacity_auto = highlight;
        for (id, v, st) in longhands.iter().filter(|(id, ..)| !early(*id)) {
            let rule_color = matches!(id, PropId::ColumnRuleColor | PropId::RowRuleColor);
            if rule_color && st.context == 4 {
                use crate::selector::{SimpleSelector, PseudoClass};
                let sel = &sources.doc.rules[st.rule_id as usize].selector;
                if sel.compounds.iter().any(|c| c.simples.iter().any(|s| matches!(s, SimpleSelector::Pseudo(PseudoClass::Visited)))) {
                    // A visited declaration can change RGB only. A list falls
                    // back to currentcolor to avoid leaking history via its shape.
                    let old = builder.bx.ext.as_ref().and_then(|e| e.extra(*id)).map(str::to_owned);
                    if v.apply(&mut builder, *id, &sources, *st) {
                        let current = builder.inherited.color;
                        let ext = builder.bx.ext.get_or_insert_with(Default::default);
                        let rgb = ext.extra(*id).and_then(|s| crate::multicol_props::parse_color_with_current(s, current));
                        ext.visited_rule_colors[usize::from(*id == PropId::RowRuleColor)] = Some(rgb.unwrap_or(current));
                        ext.set_extra(*id, old);
                    }
                    continue;
                }
            }
            if v.apply(&mut builder, *id, &sources, *st) {
                if *id == PropId::ListStyleType { marker_rules = rule_registry(*st).counter_styles.as_deref(); }
                if *id == PropId::Content { content_rules = rule_registry(*st).counter_styles.as_deref(); }
                if highlight && *id == PropId::Opacity {
                    highlight_opacity_auto = v.is_ident_ci(&sources, *st, "auto") || v.is_ident_ci(&sources, *st, "initial");
                }
                if rule_color {
                    if let Some(ext) = &mut builder.bx.ext {
                        ext.visited_rule_colors[usize::from(*id == PropId::RowRuleColor)] = None;
                    }
                }
                mark_imp(&mut builder, *id, *st);
                if matches!(id, PropId::AnchorName | PropId::AnchorScope | PropId::PositionAnchor | PropId::PositionTryFallbacks)
                    || crate::anchor_fn::place(*id).is_some()
                        && builder.bx.ext.as_ref().and_then(|e| e.anchor.as_ref()?.values.last()).is_some_and(|a| a.id == *id)
                {
                    element_read = true;
                    let tree = if matches!(id, PropId::AnchorName | PropId::AnchorScope | PropId::PositionAnchor)
                        && v.is_ident_ci(&sources, *st, "inherit")
                    {
                        parent_style.box_style.ext.as_ref().and_then(|e| e.anchor.as_ref()).map(|a| match id {
                            PropId::AnchorName => a.name_tree.clone(),
                            PropId::AnchorScope => a.scope_tree.clone(),
                            _ => a.position_tree.clone(),
                        }).unwrap_or_default()
                    } else {
                        match &anchor_tree {
                            Some((context, tree)) if *context == st.context => tree.clone(),
                            _ => {
                                let tree = crate::AnchorTree::for_declaration(el, st.context, shadow);
                                anchor_tree = Some((st.context, tree.clone()));
                                tree
                            }
                        }
                    };
                    if *id == PropId::PositionTryFallbacks {
                        builder.try_rules = rule_registry(*st).try_rules.as_deref().map(|rules| (rules, tree));
                    } else {
                        builder.scope_anchor(*id, tree);
                    }
                }
                // HTML §15.3.7. The start hint precedes the first implicit step.
                // For a reversed list that step subtracts one instead of adding it.
                if *id == PropId::CounterReset && st.context == 1 && el.local_name() == "ol" {
                    element_read = true;
                    if el.attr("reversed").is_some() {
                        for (name, value) in &mut builder.bx.misc_mut().counter_reset.entries {
                            if name == "list-item" {
                                *name = "reversed(list-item)".into();
                                *value = value.saturating_add(2);
                            }
                        }
                    }
                }
                let bit = FACE_BITS[*id as usize];
                if st.origin == 1 && !matches!(v, Value::Reverted) {
                    author |= bit;
                } else {
                    author &= !bit;
                }
                // CSS Position 4 §4.2: only the UA's top-layer rules set `overlay`; an author's
                // value computes to `none`.
                if *id == PropId::Overlay && st.origin == 0 {
                    let auto = v.is_ident_ci(&sources, *st, "auto");
                    builder.bx.ext.get_or_insert_with(Default::default).set_extra(PropId::Overlay, auto.then(|| "auto".to_owned()));
                }
            }
        }
        if builder.inherited.ext.as_ref().is_some_and(|e| e.caret_color_current) {
            let color = builder.inherited.color;
            set_inh!(builder, caret_color, Some(color));
        }
        if highlight_opacity_auto {
            builder.bx.ext.get_or_insert_with(Default::default).set_extra(PropId::Opacity, Some("auto".into()));
        }
        if builder.bx.fx.container_type != ContainerType::Normal {
            builder.bx.fx_mut().container_font = crate::font_units::ContainerFontMetrics {
                ratios: extras.font_ratios, ahem: extras.ahem,
            };
        }
        if builder.bx.paint.author_face != (author != 0) {
            builder.bx.paint_mut().author_face = author != 0;
        }
        // A list box remains a replaced control even without its native
        // face. Only a drop-down has a single label as its inline content.
        if appearance && pseudo.is_none() && el.local_name() == "select" {
            element_read = true;
            if el.attr("multiple").is_some()
                || el.attr("size").and_then(|s| s.trim().parse::<u32>().ok()).is_some_and(|n| n > 1)
            {
                builder.bx.ext.get_or_insert_with(Default::default).select_listbox = true;
            }
        }
        if self.compares_parent_values() && !Arc::ptr_eq(&custom, &parent_style.custom_properties) {
            builder.bx.ext.get_or_insert_with(Default::default).query_parent_custom = Some(parent_style.custom_properties.clone());
        }
        // Persist attr()-tainted custom property names onto InheritedExt for descendants' `inherit()`.
        let tainted_names: Vec<String> = taint_map
            .iter()
            .filter(|(_, v)| v.iter().any(|&b| b))
            .map(|(k, _)| k.clone())
            .collect();
        if !tainted_names.is_empty() || !anim_taint.is_empty()
            || builder.inherited.ext.as_ref().is_some_and(|e| !e.custom_taint.is_empty() || !e.anim_taint.is_empty())
        {
            let mut e = builder.inherited.ext.as_deref().cloned().unwrap_or_default();
            e.custom_taint = tainted_names;
            e.anim_taint = anim_taint;
            Arc::make_mut(&mut builder.inherited).ext = Some(Arc::new(e));
        }
        // Script keyframes can be attached after style resolution. Descendants
        // share these bases until the nearest container for either axis changes.
        if builder.inherited.container_sizes() != (cq_width, cq_height) {
            let ext = Arc::make_mut(&mut builder.inherited).ext.get_or_insert_with(Default::default);
            Arc::make_mut(ext).container_sizes = (cq_width, cq_height);
        }
        // Preserve 1-based sibling info when element has animations so `@keyframes` can resolve `sibling-index()`.
        let has_anim = builder.bx.anim.as_ref().is_some_and(|a| !a.animation_name.is_empty());
        if sibling_index.is_some() || has_anim {
            element_read = true;
            let counts = counts.unwrap_or_else(|| crate::TreeCountCtx::for_element(el));
            builder.bx.ext.get_or_insert_with(Default::default).sibling_info = Some((counts.sibling_index, counts.sibling_count));
        }
        // CSS Display 3 / MathML Core: `display: math` / `block math` on non-MathML elements
        // or pseudo-elements computes to `inline` / `block`.
        if let Some(dcss) = builder.bx.ext.as_ref().and_then(|e| e.display_css) {
            if matches!(dcss, "math" | "block math") {
                element_read = true;
                let is_mathml = pseudo.is_none()
                    && (el.namespace_uri() == Some("http://www.w3.org/1998/Math/MathML")
                        || matches!(
                            el.local_name().to_ascii_lowercase().as_str(),
                            "math" | "mrow" | "mi" | "mn" | "mo" | "ms" | "mtext" | "mspace" | "mfrac"
                            | "msqrt" | "mroot" | "mstyle" | "merror" | "mpadded" | "mphantom" | "msub"
                            | "msup" | "msubsup" | "munder" | "mover" | "munderover" | "mmultiscripts"
                            | "mprescripts" | "mtable" | "mtr" | "mtd" | "semantics" | "annotation"
                            | "annotation-xml"
                        ));
                if !is_mathml {
                    builder.bx.display = if dcss == "block math" { Display::Block } else { Display::Inline };
                    if let Some(ext) = builder.bx.ext.as_mut() {
                        ext.display_css = None;
                    }
                }
            }
        }
        // HTML §3.2.6.2: the content language, the element's own or inherited, else the document's.
        if pseudo.is_none() {
            if let Some(lang) = content_language(&el, builder.inherited.lang()) {
                element_read = true;
                let mut e = builder.inherited.ext.as_deref().cloned().unwrap_or_default();
                e.lang = Some(Arc::from(lang));
                Arc::make_mut(&mut builder.inherited).ext = Some(Arc::new(e));
            }
        }
        let edge = builder.inherited.ext.as_ref().and_then(|e| e.extra(PropId::TextBoxEdge));
        if edge.is_some_and(|v| v.starts_with("cap") || v.starts_with("ex")) {
            let ratios = crate::font_units::for_style(&self.font_units, &builder.inherited);
            let (ahem, _) = self.rules.primary_font(&builder.inherited);
            let (ex, cap) = if ahem { (0.8, 0.8) } else { (0.5, 0.7) };
            let ratios = (ratios.and_then(|r| r.ex).unwrap_or(ex), ratios.and_then(|r| r.cap).unwrap_or(cap));
            if builder.inherited.ext.as_ref().is_some_and(|e| e.edge_ratios != Some(ratios)) {
                let mut e = builder.inherited.ext.as_deref().cloned().unwrap_or_default();
                e.edge_ratios = Some(ratios);
                Arc::make_mut(&mut builder.inherited).ext = Some(Arc::new(e));
            }
        }
        let (mut style, reads_parent_box) = builder.finish_element_reads(custom, is_root, is_doc_root);
        style.box_style.reads_viewport = reads_viewport;
        if !self.inline_layout_children.is_empty() && style.box_style.ext.as_ref().and_then(|e| e.layout_name.as_deref())
            .is_some_and(|name| self.inline_layout_children.contains(name)) {
            style.box_style.blockify_children = false;
        }
        if pseudo.is_none() && style.box_style.fx.scroll_state_container && !self.scroll_states.is_empty() {
            element_read = true;
            if let Some(state) = self.scroll_states.get(&crate::scroll_state_key(el)) {
                style.box_style.fx_mut().scroll_state = *state;
            }
        }
        if let Some(anim) = style.box_style.anim.as_mut().and_then(Arc::get_mut) {
            for easing in anim.animation_timing.iter_mut().chain(&mut anim.transition_timing) {
                self.curves.retain(easing);
            }
        }
        if marker_rules.is_some() || style.box_style.display == Display::ListItem
            || matches!(&style.box_style.misc.content, Content::Items(_))
        {
            crate::counters::resolve_styles(&mut style, &self.markers, marker_rules, content_rules, &vp);
        }
        crate::counters::resolve_content(&mut style, parent_style.inherited.lang(), |name| {
            attr_read.set(true);
            el.attr(name).map(str::to_string)
        });
        (style, CascadeReads { element: element_read || attr_read.get(), parent_box: reads_parent_box })
    }
}

/// The content language `el` sets on a style that inherits `inherited` (HTML §3.2.6.2): its
/// own, else the document's when it inherits none; `None` when it keeps the inherited one.
fn content_language<'e, E: SelectorElement>(el: &'e E, inherited: Option<&str>) -> Option<&'e str> {
    let own = el.lang().or_else(|| el.attr("xml:lang")).or_else(|| el.attr("lang"));
    own.or_else(|| inherited.is_none().then(|| el.document_language()).flatten()).filter(|l| inherited != Some(*l))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_stylesheet, ContainerEntry, ContainerType};
    use crate::selector::tests::TestElement;

    #[test]
    fn carousel_pseudo_state_style_sees_container_scope() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("#s{scroll-marker-group:before}
            @container (width = 400px){#s::scroll-marker-group{--t:pass}}"));
        let el = TestElement::default();
        let vp = ViewportCtx::default();
        let element = engine.compute_style(el, None, &[], vp);
        let value = |entries: &[ContainerEntry]| {
            engine.compute_pseudo_style_with_state(el, PseudoElement::ScrollMarkerGroup, &element, vp,
                Default::default(), ContainerScope { ancestors: entries })
                .and_then(|s| s.custom_properties.get("--t").map(|v| crate::tokenizer::serialize(v)))
        };
        let entry = |width| {
            let mut style = element.clone();
            style.box_style.fx_mut().container_type = ContainerType::InlineSize;
            ContainerEntry::new(&style, Some(makepad_web_types::Size::new(width, 100.)), None)
        };
        assert_eq!(value(&[entry(400.)]).as_deref(), Some("pass"));
        assert_eq!(value(ContainerScope::EMPTY.ancestors), None);
        assert_eq!(value(&[entry(300.)]), None);
    }
}
