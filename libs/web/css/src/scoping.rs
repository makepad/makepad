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

use crate::cascade::{Origin, Rule, RuleSet, StyleEngine};
use crate::container::ContainerScope;
use crate::parser::Declaration;
use crate::selector::{ComplexSelector, PseudoElement, SelectorElement};
use crate::shorthand::*;
use crate::style::*;
use crate::tokenizer::Token;
use crate::values::{comp_ident, substitute_vars};
use std::borrow::Cow;
use std::cmp::Reverse;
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

/// Where a declaration sits in the cascade: its origin (0 user agent, 1
/// author, 2 user agent important) and its group in that origin (one per
/// layer and importance), which `revert` and `revert-layer` roll back.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stage {
    origin: u8,
    group: u32,
}

const fn stage(origin: u8, group: u32) -> Stage {
    Stage { origin, group }
}

/// The shadow tree contexts of one element, beyond its own tree.
pub struct ShadowStyleCtx<'a, E: SelectorElement> {
    /// The engine of the shadow tree the element hosts, and the element as
    /// that tree's `:host` rules see it.
    pub host_engine: Option<(&'a StyleEngine, E)>,
    /// The engine of the shadow tree the element is slotted into, and the
    /// slot it is assigned to.
    pub slotted_engine: Option<(&'a StyleEngine, E)>,
}

impl<E: SelectorElement> Default for ShadowStyleCtx<'_, E> {
    fn default() -> Self {
        ShadowStyleCtx { host_engine: None, slotted_engine: None }
    }
}

/// Appends the normal or important declarations of `rules` (of one origin,
/// or all) in order, each with its stage.
fn decls<'r>(
    seq: &mut Vec<(&'r Prepared, Stage)>,
    rules: &[&'r Rule],
    origin: Option<Origin>,
    important: bool,
    stage: impl Fn(&Rule) -> Stage,
) {
    for r in rules.iter().filter(|r| origin.is_none_or(|o| r.origin == o)) {
        let st = stage(r);
        seq.extend(if important { r.block.important.iter() } else { r.block.normal.iter() }.map(|p| (p, st)));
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
        let mut style = self.compute(el, None, parent, inline, vp, hints, &shadow, containers).0;
        if self.rules.has_first_letter {
            let first = PseudoElement::FirstLetter;
            let (letter, matched) = self.compute(el, Some(first), Some(&style), &[], vp, None, &shadow, containers);
            if matched {
                style.box_style.first_letter = Some(Arc::new(letter));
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
        let (style, matched) = self.compute(el, Some(pseudo), Some(element_style), &[], vp, None, &shadow, containers);
        matched.then_some(style)
    }

    /// This engine's rules in `bucket` (its `:host` or `::slotted()` rules)
    /// that `test` accepts, in cascade order.
    fn scoped_rules(
        &self,
        bucket: &[u32],
        pseudo: Option<PseudoElement>,
        vp: &ViewportCtx,
        containers: ContainerScope<'_>,
        test: impl Fn(&ComplexSelector) -> bool,
    ) -> Vec<&Rule> {
        let mut matched: Vec<&Rule> = bucket
            .iter()
            .map(|&i| &self.rules.rules[i as usize])
            .filter(|r| r.selector.pseudo_element == pseudo && self.media_matches(r.media, vp)
                && self.container_matches(r.container, containers) && test(&r.selector))
            .collect();
        matched.sort_by_key(|r| (r.origin, self.rank(r), r.selector.specificity, r.order));
        matched
    }

    /// `rules` (in cascade order) reordered for their important
    /// declarations: earlier layers win (Cascade 5 §6.4).
    fn important_order<'r>(&self, rules: &[&'r Rule]) -> Vec<&'r Rule> {
        let mut v = rules.to_vec();
        if self.layer_ranks.len() > 1 {
            v.sort_by_key(|r| (r.origin, Reverse(self.rank(r)), r.selector.specificity, r.order));
        }
        v
    }

    fn rank(&self, r: &Rule) -> u32 {
        self.layer_ranks.get(r.layer as usize).copied().unwrap_or(u32::MAX)
    }

    #[allow(clippy::too_many_arguments)]
    fn compute<E: SelectorElement>(
        &self,
        el: E,
        pseudo: Option<PseudoElement>,
        parent: Option<&ComputedStyle>,
        inline: &[Declaration],
        vp: ViewportCtx,
        hints: Option<&RuleSet>,
        shadow: &ShadowStyleCtx<'_, E>,
        containers: ContainerScope<'_>,
    ) -> (ComputedStyle, bool) {
        let mut candidates = Vec::new();
        self.rules.candidates(el, &mut candidates);
        let mut matched: Vec<&Rule> = candidates
            .iter()
            .map(|&i| &self.rules.rules[i as usize])
            .filter(|r| {
                r.selector.pseudo_element == pseudo
                    && self.media_matches(r.media, &vp)
                    && self.container_matches(r.container, containers)
                    && r.selector.matches(el)
            })
            .collect();
        matched.sort_by_key(|r| (r.origin, self.rank(r), r.selector.specificity, r.order));
        // Important declarations of earlier layers win (Cascade 5 §6.4).
        let important: Cow<'_, [&Rule]> = if self.layer_ranks.len() > 1 {
            let mut v = matched.clone();
            v.sort_by_key(|r| (r.origin, Reverse(self.rank(r)), r.selector.specificity, r.order));
            Cow::Owned(v)
        } else {
            Cow::Borrowed(&matched)
        };
        // Important `:host` and `::slotted()` declarations also take their
        // shadow tree's layers in reverse order.
        let (host, host_important) = shadow.host_engine.map_or_else(Default::default, |(engine, host)| {
            let normal = engine.scoped_rules(&engine.rules.host_rules, pseudo, &vp, containers, |s| s.matches(host));
            let important = engine.important_order(&normal);
            (normal, important)
        });
        let (slotted, slotted_important) = shadow.slotted_engine.map_or_else(Default::default, |(engine, slot)| {
            let normal = engine.scoped_rules(&engine.rules.slotted_rules, pseudo, &vp, containers, |s| s.matches_slotted(el, slot));
            let important = engine.important_order(&normal);
            (normal, important)
        });
        let any_matched = !matched.is_empty() || !host.is_empty() || !slotted.is_empty();
        let inline_block = prepare_block(inline);

        // Groups: author layers by rank (normal even, important odd), then the other author sources.
        let layered = |imp: u32| move |r: &Rule| stage(1, self.rank(r).saturating_mul(2) | imp);
        let (hints_g, host_g, slot_g, inline_g) = (u32::MAX - 8, u32::MAX - 6, u32::MAX - 4, u32::MAX - 2);
        let mut seq: Vec<(&Prepared, Stage)> = Vec::new();
        decls(&mut seq, &matched, Some(Origin::UserAgent), false, |_| stage(0, 0));
        if let Some(hints) = hints {
            let mut hinted = Vec::new();
            hints.candidates(el, &mut hinted);
            for i in hinted {
                let r = &hints.rules[i as usize];
                if r.selector.matches(el) {
                    seq.extend(r.block.normal.iter().map(|p| (p, stage(1, hints_g))));
                }
            }
        }
        decls(&mut seq, &host, None, false, |_| stage(1, host_g));
        decls(&mut seq, &slotted, None, false, |_| stage(1, slot_g));
        decls(&mut seq, &matched, Some(Origin::Author), false, layered(0));
        seq.extend(inline_block.normal.iter().map(|p| (p, stage(1, inline_g))));
        decls(&mut seq, &important, Some(Origin::Author), true, layered(1));
        seq.extend(inline_block.important.iter().map(|p| (p, stage(1, inline_g + 1))));
        decls(&mut seq, &slotted_important, None, true, |_| stage(1, slot_g + 1));
        decls(&mut seq, &host_important, None, true, |_| stage(1, host_g + 1));
        decls(&mut seq, &important, Some(Origin::UserAgent), true, |_| stage(2, 0));

        let parent_style = parent.unwrap_or(&self.initial);

        let revert_kind = |v: &[Token]| match comp_ident(trim(v)) {
            Some(w) if w.eq_ignore_ascii_case("revert") => Some(false),
            Some(w) if w.eq_ignore_ascii_case("revert-layer") => Some(true),
            _ => None,
        };

        // Pass 1: custom properties inherit, a registered one by its registration; the declared
        // ones are substituted.
        // `revert`/`revert-layer` roll a custom property back to an earlier
        // origin or layer (Cascade 5 §7.3), as for any other property.
        let reverts = seq.iter().any(|(p, _)| matches!(p, Prepared::Custom(_, t) if revert_kind(t).is_some()));
        let custom = if reverts {
            let mut kept: Vec<(&Prepared, Stage)> = Vec::new();
            for &(p, st) in &seq {
                let Prepared::Custom(name, t) = p else { continue };
                match revert_kind(t) {
                    None => kept.push((p, st)),
                    Some(layer) => kept.retain(|(q, s)| {
                        !(matches!(q, Prepared::Custom(n, _) if n == name) && if layer { *s == st } else { s.origin == st.origin })
                    }),
                }
            }
            custom_properties(kept.iter().map(|(p, _)| *p), &parent_style.custom_properties, &self.registry)
        } else {
            custom_properties(seq.iter().map(|(p, _)| *p), &parent_style.custom_properties, &self.registry)
        };

        // Pass 2: substitute `var()` in properties, then compute values. A
        // substitution that fails, or gives a longhand an invalid value,
        // makes the declaration invalid at computed-value time: its
        // longhands are `unset` (Variables 1 §3.1).
        let unset = [Token::Ident("unset".into())];
        let mut longhands: Vec<(PropId, Cow<'_, [Token]>, Stage)> = Vec::with_capacity(seq.len());
        let mut expanded = Vec::new();
        for (p, st) in &seq {
            match p {
                Prepared::Longhand(id, tokens) => longhands.push((*id, Cow::Borrowed(tokens.as_slice()), *st)),
                Prepared::WithVar(name, tokens) => {
                    expanded.clear();
                    let valid = substitute_vars(tokens, &mut |n| custom.get(n).cloned(), 0).is_some_and(|t| {
                        let t = trim(&t);
                        if t.is_empty() || !expand(name, t, &mut expanded) {
                            return false;
                        }
                        let mut check = Builder::for_validation();
                        expanded.iter().all(|(id, v)| check.apply_checked(*id, trim(v)))
                    });
                    if valid {
                        longhands.extend(expanded.drain(..).map(|(id, v)| (id, Cow::Owned(v), *st)));
                    } else {
                        let canon = canonical_property(name);
                        let ids = PropId::from_name(canon).map_or_else(|| shorthand_longhands(canon).unwrap_or(&[]).to_vec(), |id| vec![id]);
                        longhands.extend(ids.into_iter().map(|id| (id, Cow::Borrowed(&unset[..]), *st)));
                    }
                }
                Prepared::Custom(..) => {}
            }
        }
        if longhands.iter().any(|(_, v, _)| revert_kind(v).is_some()) {
            // Only with `revert`/`revert-layer` in play: O(n) per such entry.
            let mut kept: Vec<(PropId, Cow<'_, [Token]>, Stage)> = Vec::with_capacity(longhands.len());
            for (id, v, st) in longhands {
                let Some(layer) = revert_kind(&v) else {
                    kept.push((id, v, st));
                    continue;
                };
                kept.retain(|(i, _, s)| !(*i == id && if layer { *s == st } else { s.origin == st.origin }));
                if !kept.iter().any(|(i, ..)| *i == id) {
                    kept.push((id, Cow::Borrowed(&unset[..]), st));
                }
            }
            longhands = kept;
        }

        let is_root = parent.is_none() || el.is_root();
        let is_doc_root = el.is_root() && pseudo.is_none();
        let mut builder = Builder::new(parent_style, &self.initial, vp);
        // `light-dark()` in a colour reads the scheme; `em` and `currentcolor` in every other
        // property read the font size and the colour.
        for (id, v, _) in longhands.iter().filter(|(id, ..)| *id == PropId::ColorScheme) {
            builder.apply(*id, v);
        }
        let early = |id: PropId| matches!(id, PropId::FontSize | PropId::Color | PropId::ColorScheme);
        for (id, v, _) in longhands.iter().filter(|(id, ..)| early(*id) && *id != PropId::ColorScheme) {
            builder.apply(*id, v);
        }
        builder.ctx.font_size = builder.inherited.font_size;
        if is_root {
            builder.ctx.root_font_size = builder.inherited.font_size;
        }
        // `lh` in every other property reads the line height.
        for (id, v, _) in longhands.iter().filter(|(id, ..)| *id == PropId::LineHeight) {
            builder.apply(*id, v);
        }
        builder.ctx.line_height = Some(builder.inherited.line_height_px(builder.inherited.font_size * 1.2));
        // The origin of the declaration that wins each property a native control's look depends on.
        let mut author = 0u16;
        for (id, v, st) in longhands.iter().filter(|(id, ..)| !early(*id)) {
            if builder.apply_checked(*id, v) {
                if let Some(bit) = FACE_PROPERTIES.iter().position(|face| face == id) {
                    author = author & !(1 << bit) | u16::from(st.origin == 1) << bit;
                }
            }
        }
        builder.bx.author_face = author != 0;
        let mut style = builder.finish_element(custom, is_root, is_doc_root);
        crate::counters::resolve_content(&mut style, |name| el.attr(name).map(str::to_string));
        (style, any_matched)
    }
}
