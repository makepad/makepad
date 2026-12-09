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
use crate::scratch::{with_scratch, Sources, StyleScratch, Value};
use crate::{AncestorBloom, PseudoElemState};
use crate::container::ContainerScope;
use crate::parser::Declaration;
use crate::selector::{PseudoElement, SelectorElement};
use crate::shorthand::*;
use crate::style::*;
use crate::tokenizer::Token;
use std::sync::Arc;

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
const FACE_PROPERTIES: [PropId; 14] = [
    PropId::BackgroundColor, PropId::BackgroundImage,
    PropId::BorderTopWidth, PropId::BorderRightWidth, PropId::BorderBottomWidth, PropId::BorderLeftWidth,
    PropId::BorderTopStyle, PropId::BorderRightStyle, PropId::BorderBottomStyle, PropId::BorderLeftStyle,
    PropId::BorderTopColor, PropId::BorderRightColor, PropId::BorderBottomColor, PropId::BorderLeftColor,
];

pub(crate) use crate::cascade_revert::{RevertKind, Stage};

/// A part as exposed in the tree containing this host.
pub struct PartLevel<'a, E: SelectorElement> {
    pub engine: &'a StyleEngine,
    pub host: E,
    pub names: Vec<String>,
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
        let _style_queries = self.style_queries(el, parent, vp);
        let flags = self.collect_cascade(el, None, vp, inline.as_ref(), hints, &shadow, containers, bloom, scratch)
            .expect("an ordinary element always has a computed style");
        let mut style = self.compute(el, None, parent, inline.as_ref(), vp, hints, &shadow, containers, flags, scratch);
        if self.has_scoped_pseudo(PseudoElement::FirstLetter, &shadow) {
            let letter = self.matched_pseudo(el, PseudoElement::FirstLetter, &style, vp, &shadow, containers, bloom, scratch);
            style.box_style.first_letter = letter.map(Arc::new);
        }
        if self.has_scoped_pseudo(PseudoElement::FirstLine, &shadow) {
            if let Some(line) = self.matched_pseudo(el, PseudoElement::FirstLine, &style, vp, &shadow, containers, bloom, scratch) {
                style.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(line));
            }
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
        else { self.rules.pseudo_mask & (pseudo.mask() | crate::carousel_props::alias_mask(pseudo, u32::MAX)) != 0 }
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

    fn matched_pseudo<E: SelectorElement>(
        &self, el: E, pseudo: PseudoElement, element_style: &ComputedStyle, vp: ViewportCtx,
        shadow: &ShadowStyleCtx<'_, E>, containers: ContainerScope<'_>,
        bloom: Option<&AncestorBloom>, scratch: &mut StyleScratch,
    ) -> Option<ComputedStyle> {
        scratch.pseudo_alias_mask = pseudo.scroll_button_aliases(&element_style.inherited).iter().fold(0, |m, p| m | p.mask());
        let flags = self.collect_cascade(el, Some(pseudo), vp, None, None, shadow, containers, bloom, scratch);
        let style = flags.map(|flags| self.compute(el, Some(pseudo), Some(element_style), None, vp, None, shadow, containers, flags, scratch));
        scratch.pseudo_alias_mask = 0;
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
        let sources = Sources {
            doc: &self.rules, pres_hints: &self.pres_hints, hints, inline, parts: shadow.parts,
            host: shadow.host_engine.map(|(e, _)| &e.rules),
            slot: shadow.slotted_engine.map(|(e, _)| &e.rules),
        };
        let seq = || scratch.seq.iter().map(|&entry| (sources.declaration(entry), entry.1));
        let parent_style = parent.unwrap_or(&self.initial);

        let is_root = parent.is_none() || el.is_root();
        let is_doc_root = el.is_root() && pseudo.is_none();
        let cq_width = containers.ancestors.iter().rev()
            .find(|e| matches!(e.kind, crate::ContainerType::InlineSize | crate::ContainerType::Size))
            .and_then(|e| e.size).map(|s| s.width);
        let cq_height = containers.ancestors.iter().rev()
            .find(|e| e.kind == crate::ContainerType::Size)
            .and_then(|e| e.size).map(|s| s.height);
        let needs_sibling = flags & BLOCK_HAS_SIBLING_FN != 0
            || (flags & (BLOCK_HAS_VAR_REF | BLOCK_HAS_CUSTOM_PROP) != 0
                && parent_style.custom_properties.has_sibling_fn_value());
        let counts = needs_sibling.then(|| crate::TreeCountCtx::for_element(el));
        let sibling_index = counts.map(|c| c.sibling_index);
        let sibling_count = counts.map(|c| c.sibling_count);
        let mut extras = crate::values::UnitExtras {
            ahem: self.rules.is_ahem_family(&parent_style.inherited.font_family, parent_style.inherited.font_weight),
            root_ahem: if is_root { false } else { parent_style.inherited.root_font_ahem },
            root_line_height: if is_root { None } else { Some(parent_style.inherited.root_line_height) },
            cq_width,
            cq_height,
            sibling_index,
            sibling_count,
            random_element: needs_sibling.then(|| crate::random_fn::element_key(el)),
            font_ratios: None,
            vertical: parent_style.inherited.writing_mode().is_vertical(),
        };
        let _extras_guard = crate::values::UnitExtrasGuard::push(extras);
        let parent_taint: &[String] = parent_style.inherited.ext.as_deref()
            .map_or(&[], |e| e.custom_taint.as_slice());
        let mut if_env = crate::if_fn::IfEnv {
            viewport: vp,
            color_dark_mode: parent_style.inherited.color_scheme.is_dark(vp.dark_mode),
            registry: &self.registry,
            parent_custom: &parent_style.custom_properties,
            parent_taint,
            length_ctx: crate::values::LengthCtx {
                font_size: parent_style.inherited.font_size,
                root_font_size: parent_style.inherited.root_font_size,
                viewport_width: vp.width,
                viewport_height: vp.height,
                line_height: None,
            },
        };

        // Pass 1: custom properties inherit, a registered one by its registration; the declared
        // ones are substituted with unified `var()`, `env()`, `attr()`, and `if()` resolution,
        // with CSS-wide keywords (`initial`, `inherit`, `unset`, `revert`, `revert-layer`, `revert-rule`).
        let rule_element = |st: Stage| st.context.checked_sub(crate::cascade_match::PART_CONTEXT)
            .map_or(el, |k| shadow.parts[k].host);
        let get_attr = |st, name: &str| rule_element(st).attr(name).map(str::to_owned);
        let (mut custom, mut taint_map) = if flags & BLOCK_HAS_CUSTOM_PROP != 0 {
            crate::attr::resolve_custom_properties(seq(), &parent_style.custom_properties, &self.registry, if_env, &get_attr, parent_taint)
        } else {
            (self.registry.base(&parent_style.custom_properties), crate::attr::TaintMap::new())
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
        let custom_no_anim_taint: Option<Arc<CustomProperties>> = (!anim_taint.is_empty()).then(|| {
            let hidden = anim_taint.iter().map(|n| (Arc::from(n.as_str()), None)).collect();
            CustomProperties::with_delta(Arc::clone(&custom), hidden)
        });
        // CSS Properties & Values API 1 §3.2: if `font-size` references a registered custom
        // property whose own declared tokens contain a font-relative unit, that creates a cycle.
        let font_rel_reg: Vec<&str> = if self.registry.is_empty() {
            Vec::new()
        } else {
            seq()
                .filter_map(|(p, _)| match p {
                    Prepared::Custom(c)
                        if self.registry.get(&c.name).is_some() && crate::values_fn::has_font_relative_unit(&c.canonical) =>
                    {
                        Some(c.name.as_str())
                    }
                    _ => None,
                })
                .collect()
        };

        // Pass 1b: resolve `direction` early so inline-axis logical properties
        // map to the right physical side before `revert` and value computation.
        let mut builder = Builder::new(parent_style, &self.initial, vp);
        let mark_imp = |b: &mut Builder<'_>, id: PropId, st: Stage| {
            if st.important {
                b.bx.ext.get_or_insert_with(Default::default).set_important(id);
            }
        };
        // `writing-mode` likewise selects the physical side of every flow-relative property.
        let dir_entries = &mut scratch.dir_decls;
        let direction_props = [PropId::Direction, PropId::WritingMode];
        for &early_id in if flags & BLOCK_HAS_DIR_WM != 0 { &direction_props[..] } else { &[] } {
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
                        let sub = crate::attr::substitute_property_tokens(tokens, &custom, &taint_map, if_env, &get_attr);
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

        // Pass 2: substitute `var()`/`env()`/`attr()`/`if()` in properties, then compute values. A
        // substitution that fails, or gives a longhand an invalid value,
        // makes the declaration invalid at computed-value time: its
        // longhands are `unset` (Variables 1 §3.1).
        let longhands = &mut scratch.longhands;
        let expanded = &mut scratch.expanded;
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
                    let cyclic_vars = if matches!(canonical_property(name), "font-size" | "font") {
                        font_rel_reg.as_slice()
                    } else { &[] };
                    let sub_custom = if matches!(canonical_property(name), "animation" | "animation-name") {
                        custom_no_anim_taint.as_ref().unwrap_or(&custom)
                    } else {
                        &custom
                    };
                    let valid = crate::attr::substitute_excluding_cycles(tokens, sub_custom, &taint_map, if_env, &get_attr, cyclic_vars)
                        .is_some_and(|t| {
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
        if flags & BLOCK_MAY_REVERT != 0 && longhands.iter().any(|(_, v, st)| v.revert_kind(&sources, *st).is_some()) {
            // Only with `revert`/`revert-layer`/`revert-rule` in play: O(n) per such entry.
            let mut kept: Vec<(PropId, Value, Stage)> = Vec::with_capacity(longhands.len());
            let mut last_norm_rev_layer: std::collections::HashMap<PropId, Stage> = std::collections::HashMap::new();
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
                        kept.push((id, Value::Unset, st));
                        continue;
                    }
                }
                kept.retain(|(i, _, s)| !(*i == id && st.reverts(*s, kind)));
                if !kept.iter().any(|(i, ..)| *i == id) {
                    kept.push((id, Value::Unset, st));
                }
            }
            *longhands = kept;
        }

        // `light-dark()` in a colour reads the scheme; `em` and `currentcolor` in every other
        // property read the font size and the colour.
        for (id, v, st) in longhands.iter().filter(|(id, ..)| *id == PropId::ColorScheme) {
            if v.apply(&mut builder, *id, &sources, *st) { mark_imp(&mut builder, *id, *st); }
        }
        if builder.dark_mode != if_env.color_dark_mode && !self.registry.is_empty() {
            if_env.color_dark_mode = builder.dark_mode;
            let has_reg_custom = seq().any(|(p, _)| matches!(p, Prepared::Custom(c) if self.registry.get(&c.name).is_some()));
            if has_reg_custom {
                let (recomputed, _) = crate::attr::resolve_custom_properties(
                    seq(),
                    &parent_style.custom_properties,
                    &self.registry,
                    if_env,
                    &get_attr,
                    &[],
                );
                custom = recomputed;
                // Re-substitute non-ColorScheme properties that used var() against the updated registered colors.
                for (p, st) in seq() {
                    if let Prepared::WithVar(v) = p {
                        let (name, tokens) = (&v.name, &v.tokens[..]);
                        if matches!(canonical_property(name), "direction" | "writing-mode" | "color-scheme") {
                            continue;
                        }
                        expanded.clear();
                        let _counts = st.part_tree_counts();
                        let get_attr = |name: &str| rule_element(st).attr(name).map(str::to_owned);
                        let _scope = crate::random_fn::scope_for(name, tokens);
                        if crate::attr::substitute_property_tokens(tokens, &custom, &taint_map, if_env, &get_attr)
                            .is_some_and(|t| {
                                let t = trim(&t);
                                !t.is_empty() && crate::logical::expand_for_direction(name, t, rtl, expanded)
                                    && expanded.iter().all(|(id, v)| Builder::for_validation().apply_checked(*id, trim(v)))
                            })
                        {
                            longhands.extend(expanded.drain(..).map(|(id, v)| (id, Value::Substituted(v), st)));
                        }
                    }
                }
            }
        }
        let mut font_changed = false;
        for (id, v, st) in longhands.iter().filter(|(id, ..)| matches!(*id, PropId::FontFamily | PropId::FontWeight | PropId::FontStyle | PropId::TextOrientation)) {
            if v.apply(&mut builder, *id, &sources, *st) {
                font_changed = true;
                mark_imp(&mut builder, *id, *st);
            }
        }
        let has_font_units = !self.font_units.is_empty();
        let has_font_size = has_font_units && longhands.iter().any(|(id, ..)| *id == PropId::FontSize);
        let vertical = builder.inherited.writing_mode().is_vertical();
        let same_font = !font_changed && vertical == parent_style.inherited.writing_mode().is_vertical();
        let parent_ratios = if has_font_units && (has_font_size || same_font) {
            crate::font_units::for_style(&self.font_units, &parent_style.inherited)
        } else { None };
        extras.ahem = self.rules.is_ahem_family(&parent_style.inherited.font_family, parent_style.inherited.font_weight);
        extras.vertical = vertical;
        extras.font_ratios = parent_ratios;
        crate::values::set_unit_extras(extras);
        let early = |id: PropId| matches!(id, PropId::Direction | PropId::FontSize | PropId::Color | PropId::ColorScheme | PropId::FontFamily | PropId::FontWeight | PropId::FontStyle | PropId::TextOrientation | PropId::LineHeight);
        for (id, v, st) in longhands.iter().filter(|(id, ..)| matches!(*id, PropId::FontSize | PropId::Color)) {
            if v.apply(&mut builder, *id, &sources, *st) { mark_imp(&mut builder, *id, *st); }
        }
        extras.ahem = self.rules.is_ahem_family(&builder.inherited.font_family, builder.inherited.font_weight);
        extras.font_ratios = if !has_font_units {
            None
        } else if same_font {
            parent_ratios
        } else {
            crate::font_units::for_style(&self.font_units, &builder.inherited)
        };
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
        // Recompute registered custom properties that use font-relative units against this element's font-size.
        if !font_rel_reg.is_empty() && (builder.ctx.font_size != if_env.length_ctx.font_size || builder.ctx.root_font_size != if_env.length_ctx.root_font_size) {
            let mut updated_env = if_env;
            updated_env.length_ctx = builder.ctx;
            let (recomputed, _) = crate::attr::resolve_custom_properties(
                seq(),
                &parent_style.custom_properties,
                &self.registry,
                updated_env,
                &get_attr,
                &[],
            );
            custom = recomputed;
        }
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
        // The origin of the declaration that wins each property a native control's look depends on.
        let mut author = 0u16;
        for (id, v, st) in longhands.iter().filter(|(id, ..)| !early(*id)) {
            if v.apply(&mut builder, *id, &sources, *st) {
                mark_imp(&mut builder, *id, *st);
                if let Some(bit) = FACE_PROPERTIES.iter().position(|face| face == id) {
                    author = author & !(1 << bit) | u16::from(st.origin == 1) << bit;
                }
                // CSS Position 4 §4.2: only the UA's top-layer rules set `overlay`; an author's
                // value computes to `none`.
                if *id == PropId::Overlay && st.origin == 0 {
                    let auto = v.is_ident_ci(&sources, *st, "auto");
                    builder.bx.ext.get_or_insert_with(Default::default).set_extra(PropId::Overlay, auto.then(|| "auto".to_owned()));
                }
            }
        }
        builder.bx.author_face = author != 0;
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
        // Preserve 1-based sibling info when element has animations so `@keyframes` can resolve `sibling-index()`.
        let has_anim = builder.bx.anim.as_ref().is_some_and(|a| !a.animation_name.is_empty());
        if sibling_index.is_some() || has_anim {
            let counts = counts.unwrap_or_else(|| crate::TreeCountCtx::for_element(el));
            builder.bx.ext.get_or_insert_with(Default::default).sibling_info = Some((counts.sibling_index, counts.sibling_count));
        }
        // CSS Display 3 / MathML Core: `display: math` / `block math` on non-MathML elements
        // or pseudo-elements computes to `inline` / `block`.
        if let Some(dcss) = builder.bx.ext.as_ref().and_then(|e| e.display_css) {
            if matches!(dcss, "math" | "block math") {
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
            let own = el.lang().or_else(|| el.attr("xml:lang")).or_else(|| el.attr("lang"));
            let lang = own.or_else(|| builder.inherited.lang().is_none().then(|| el.document_language()).flatten());
            if let Some(lang) = lang.filter(|l| builder.inherited.lang() != Some(*l)) {
                let mut e = builder.inherited.ext.as_deref().cloned().unwrap_or_default();
                e.lang = Some(Arc::from(lang));
                Arc::make_mut(&mut builder.inherited).ext = Some(Arc::new(e));
            }
        }
        let mut style = builder.finish_element(custom, is_root, is_doc_root);
        crate::counters::resolve_content(&mut style, |name| el.attr(name).map(str::to_string));
        style
    }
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
        let entry = |width| ContainerEntry { tree: None, names: vec![], kind: ContainerType::InlineSize,
            size: Some(makepad_web_types::Size::new(width, 100.)) };
        assert_eq!(value(&[entry(400.)]).as_deref(), Some("pass"));
        assert_eq!(value(ContainerScope::EMPTY.ancestors), None);
        assert_eq!(value(&[entry(300.)]), None);
    }
}
