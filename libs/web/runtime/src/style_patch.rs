//! Restyling a few small subtrees in place of the whole document, and patching
//! the laid-out tree for changes that only repaint.
//!
//! [`recompute_subtrees`] resolves the styles of the given roots and their
//! descendants exactly as the full pass does (`style_parallel.rs`): the same
//! table and list hints, the strict-ancestor bloom filter and the container-query
//! ancestors. It says whether nothing changed, only paint changed (colours,
//! decorations, cursor, opacity that stays on one side of 1), or layout must run.
//! [`commit_paint_only_updates`] then patches `WebHost::styles` and the
//! `PaintableTree` in place: no layout, and the spatial index stays valid.
//!
//! Cost: O(restyled elements), at most [`MAX_PATCH_SUBTREE_NODES`]; a patch is
//! O(patched boxes + the lines of their blocks).
#![forbid(unsafe_code)]

use crate::dom_adapter::ScopedElement;
use crate::js_host::WebHost;
use crate::tree_build::{is_replaced, layout_id, list_hint, table_hints, Styles};
use makepad_web_css::style_ext::{InheritedExt, StyleExt};
use makepad_web_css::{
    parse_inline_style, AncestorBloom, BorderCollapse, ComputedStyle, ContainerEntry, ContainerScope, Content, Display,
    Float, Position, PropId, PseudoElement, RuleSet, ShadowStyleCtx, StyleEngine, StyleScratch, ViewportCtx,
};
use makepad_web_dom::{Dom, Namespace, NodeId, MAX_TREE_DEPTH};
use makepad_web_layout::{LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{Size, TextDecoration};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The most elements one incremental restyle visits before a full restyle is cheaper.
pub(crate) const MAX_PATCH_SUBTREE_NODES: usize = 128;

pub(crate) enum SubtreeRestyleResult {
    NoChange,
    PaintOnly(Vec<NodeStyleUpdate>),
    NeedsLayout { updates: Vec<NodeStyleUpdate>, layout_roots: Vec<NodeId> },
    FallbackFullRestyle,
}

pub(crate) struct NodeStyleUpdate {
    pub node: NodeId,
    pub paint_idx: Option<usize>,
    pub old_style: ComputedStyle,
    pub new_style: ComputedStyle,
    pub paint_only: bool,
    pub text_or_deco_changed: bool,
}

/// The properties a change of which only repaints.
const PAINT_PROPS: [PropId; 14] = [
    PropId::Color, PropId::BackgroundColor, PropId::BorderTopColor, PropId::BorderRightColor,
    PropId::BorderBottomColor, PropId::BorderLeftColor, PropId::OutlineColor, PropId::TextDecorationColor,
    PropId::TextDecorationLine, PropId::TextDecorationStyle, PropId::CaretColor, PropId::AccentColor,
    PropId::Cursor, PropId::Opacity,
];

pub(crate) fn is_paint_only_anim_prop(prop: PropId) -> bool {
    PAINT_PROPS.contains(&prop)
}

/// Copies the paint-only fields of `src` into `dst` (the `StyleExt` entries are
/// handled by [`strip_ext_paint`] / [`copy_ext_paint`]).
fn copy_paint_scalars(dst: &mut ComputedStyle, src: &ComputedStyle) {
    let inh = Arc::make_mut(&mut dst.inherited);
    inh.color = src.inherited.color;
    inh.cursor = src.inherited.cursor;
    inh.caret_color = src.inherited.caret_color;
    inh.accent_color = src.inherited.accent_color;
    let css = src.inherited.ext.as_ref().and_then(|e| e.color_css.clone());
    if inh.ext.as_ref().and_then(|e| e.color_css.as_ref()) != css.as_ref() {
        let ext = Arc::make_mut(inh.ext.get_or_insert_with(Default::default));
        ext.color_css = css;
        let empty = *ext == InheritedExt::default();
        if empty {
            inh.ext = None;
        }
    }
    let (b, s) = (&mut dst.box_style, &src.box_style);
    b.background_color = s.background_color;
    b.border_color = s.border_color;
    b.outline_color = s.outline_color;
    b.text_decoration_line = s.text_decoration_line;
    b.text_decoration_color = s.text_decoration_color;
    b.text_decoration_style = s.text_decoration_style;
    b.inherits_color = s.inherits_color;
    // A non-form box gaining a background flips the face flag; forms are never patched.
    b.author_face = s.author_face;
    b.opacity = s.opacity;
}

fn strip_ext_paint(style: &mut ComputedStyle) {
    let Some(ext) = style.box_style.ext.as_mut() else { return };
    ext.computed_colors.retain(|(p, _)| !is_paint_only_anim_prop(*p));
    ext.deferred_colors.retain(|(p, _)| !is_paint_only_anim_prop(*p));
    for p in PAINT_PROPS {
        let idx = p as usize;
        if idx < 256 {
            ext.important_props[idx >> 6] &= !(1u64 << (idx & 63));
        }
    }
    if **ext == StyleExt::default() {
        style.box_style.ext = None;
    }
}

fn copy_ext_paint(dst: &mut ComputedStyle, src: &ComputedStyle) {
    strip_ext_paint(dst);
    let Some(from) = src.box_style.ext.as_deref() else { return };
    let colors: Vec<_> = from.computed_colors.iter().filter(|(p, _)| is_paint_only_anim_prop(*p)).cloned().collect();
    let deferred: Vec<_> = from.deferred_colors.iter().filter(|(p, _)| is_paint_only_anim_prop(*p)).cloned().collect();
    if colors.is_empty() && deferred.is_empty() {
        return;
    }
    let ext = dst.box_style.ext.get_or_insert_with(Default::default);
    ext.computed_colors.extend(colors);
    ext.deferred_colors.extend(deferred);
}

/// The style with its paint-only fields taken from `from`, for comparing two
/// styles on everything but paint.
fn without_paint(style: &ComputedStyle, from: &ComputedStyle) -> ComputedStyle {
    let mut out = style.clone();
    copy_paint_scalars(&mut out, from);
    strip_ext_paint(&mut out);
    out
}

/// True when `old` and `new` differ only in properties that repaint: no
/// geometry, no stacking (opacity stays below 1 or at 1), the same animations.
pub(crate) fn is_paint_only_diff(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    if old.box_style.anim != new.box_style.anim || old.custom_properties != new.custom_properties {
        return false;
    }
    if (old.box_style.opacity < 1.0) != (new.box_style.opacity < 1.0) {
        return false;
    }
    // Only table parts participate in CSS 2.1 §17.6.2 collapsed borders; inline
    // descendants (e.g. `<a href>` inside a `<td>`) inherit `border-collapse: collapse`
    // and resolve `border-color: currentColor` without owning collapsed table edges.
    let table_part = matches!(
        old.box_style.display,
        Display::Table | Display::InlineTable | Display::TableRowGroup | Display::TableHeaderGroup
            | Display::TableFooterGroup | Display::TableRow | Display::TableColumnGroup
            | Display::TableColumn | Display::TableCell
    );
    if table_part
        && old.box_style.border_color != new.box_style.border_color
        && old.inherited.border_collapse == BorderCollapse::Collapse
    {
        return false;
    }
    without_paint(old, new) == without_paint(new, new)
}

/// The query containers above `node`, outermost first, as the full pass stacks them.
pub(crate) fn container_ancestors_for(host: &WebHost, node: NodeId) -> Vec<ContainerEntry> {
    let mut out = Vec::new();
    if host.styles.containers.is_empty() {
        return out;
    }
    for a in host.page.dom.ancestors(node) {
        let Some(&size) = host.styles.containers.get(&a) else { continue };
        let Some(style) = host.base_styles.elements.get(&a).or_else(|| host.styles.elements.get(&a)) else { continue };
        out.push(ContainerEntry { names: style.box_style.container_names.clone(), kind: style.box_style.container_type, size });
    }
    out.reverse();
    out
}

/// A box a paint-only patch may touch: not the canvas, no block-in-inline
/// wrapper around it, not a form control (whose face depends on the cascade).
pub(crate) fn valid_paint_target(tree: &PaintableTree, idx: usize) -> bool {
    let n = &tree.nodes[idx];
    tree.canvas_background_node != Some(idx)
        && !n.is_ib_wrapper()
        && !n.parent.is_some_and(|p| tree.nodes[p].is_ib_wrapper())
        && !matches!(n.content, PaintContent::Form(_))
}

struct Restyle<'a> {
    dom: &'a Dom,
    engine: &'a StyleEngine,
    styles: &'a Styles,
    base: &'a Styles,
    tree: &'a PaintableTree,
    hints: &'a RuleSet,
    vp: ViewportCtx,
    sizes: &'a HashMap<NodeId, Option<Size>>,
    visited: usize,
    scratch: StyleScratch,
    updates: Vec<NodeStyleUpdate>,
    layout_roots: Vec<NodeId>,
}

/// Abandons the patch for a full restyle.
struct Fallback;

impl<'a> Restyle<'a> {
    /// The style an element shows without animations: its base style when it has one.
    fn shown(&self, node: NodeId) -> Option<&'a ComputedStyle> {
        let (base, styles) = (self.base, self.styles);
        base.elements.get(&node).or_else(|| styles.elements.get(&node))
    }

    fn visit(&mut self, node: NodeId, parent: Option<&ComputedStyle>, bloom: AncestorBloom,
        ancestors: &mut Vec<ContainerEntry>, depth: usize) -> Result<(), Fallback> {
        let dom = self.dom;
        let Some(data) = dom.element_data(node) else { return Ok(()) };
        self.visited += 1;
        if self.visited > MAX_PATCH_SUBTREE_NODES || depth >= MAX_TREE_DEPTH {
            return Err(Fallback);
        }
        // Shadow hosts, slottables, slots and SVG take engines and walks this pass does not model.
        if data.shadow_root.is_some() || data.ns == Namespace::Svg || data.is_html("slot")
            || dom.parent(node).and_then(|p| dom.shadow_root(p)).is_some()
        {
            return Err(Fallback);
        }
        let Some(old) = self.shown(node) else { return Err(Fallback) };
        let element = ScopedElement::new(dom, node);
        let inline = data.attr("style").map(parse_inline_style).unwrap_or_default();
        let lh = list_hint(data);
        let hints = lh.as_ref().unwrap_or(self.hints);
        let containers = ContainerScope { ancestors: ancestors.as_slice() };
        let style = self.engine.compute_style_scoped_cq_bloom_with_scratch(
            element, parent, &inline, self.vp, Some(hints), ShadowStyleCtx::default(), containers, Some(&bloom), &mut self.scratch,
        );
        let marker = (style.box_style.display == Display::ListItem).then(|| self.engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(
            element, PseudoElement::Marker, &style, self.vp, ShadowStyleCtx::default(), containers, Some(&bloom), &mut self.scratch,
        )).flatten();
        if marker.as_ref() != self.styles.marker.get(&node) {
            return Err(Fallback);
        }
        let has_children = style.box_style.display != Display::None && !is_replaced(data);
        for (pseudo, map) in [(PseudoElement::Before, &self.styles.before), (PseudoElement::After, &self.styles.after)] {
            let generated = has_children.then(|| self.engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(
                element, pseudo, &style, self.vp, ShadowStyleCtx::default(), containers, Some(&bloom), &mut self.scratch,
            )).flatten().filter(|s| matches!(s.box_style.content, Content::Text(_) | Content::Items(_)));
            if generated.as_ref() != map.get(&node) {
                return Err(Fallback);
            }
        }
        let is_container = style.box_style.display != Display::None && style.box_style.is_query_container();
        if style != *old {
            if old.box_style.display == Display::None || style.box_style.display == Display::None
                || is_container || old.box_style.is_query_container()
            {
                return Err(Fallback);
            }
            let paint_idx = self.tree.index_of(layout_id(node));
            let paint_only = is_paint_only_diff(old, &style) && paint_idx.is_some_and(|i| valid_paint_target(self.tree, i));
            let text_or_deco_changed = old.inherited.color != style.inherited.color
                || old.box_style.text_decoration_line != style.box_style.text_decoration_line
                || old.box_style.text_decoration_color != style.box_style.text_decoration_color
                || old.box_style.text_decoration_style != style.box_style.text_decoration_style;
            if !paint_only {
                self.layout_roots.push(node);
            }
            self.updates.push(NodeStyleUpdate {
                node, paint_idx, old_style: old.clone(), new_style: style.clone(), paint_only, text_or_deco_changed,
            });
        }
        let style_label = data.is_html("button") && style.box_style.display != Display::None;
        if (has_children || style_label) && depth < MAX_TREE_DEPTH {
            if is_container {
                let size = self.sizes.get(&node).copied().flatten();
                ancestors.push(ContainerEntry { names: style.box_style.container_names.clone(), kind: style.box_style.container_type, size });
            }
            let child_bloom = bloom.with_element(ScopedElement::new(dom, node));
            let mut result = Ok(());
            for child in dom.children(node) {
                result = self.visit(child, Some(&style), child_bloom, ancestors, depth + 1);
                if result.is_err() {
                    break;
                }
            }
            if is_container {
                ancestors.pop();
            }
            result?;
        }
        Ok(())
    }
}

/// True when an element is not rendered: under a `display: none` ancestor.
fn under_display_none(host: &WebHost, node: NodeId) -> bool {
    host.page.dom.ancestors(node).any(|a| host.styles.elements.get(&a).is_some_and(|s| s.box_style.display == Display::None))
}

/// Restyles `roots` and their descendants against the document's engine. The
/// old style of an element under an animation is its base (un-animated) style.
pub(crate) fn recompute_subtrees(host: &mut WebHost, roots: &[NodeId]) -> SubtreeRestyleResult {
    if host.page.table_hints.is_none() {
        host.page.table_hints = Some(table_hints(&host.page.dom, host.page.doc));
    }
    let containers: Vec<Vec<ContainerEntry>> = roots.iter().map(|&r| container_ancestors_for(host, r)).collect();
    let host = &*host;
    let Some(hints) = host.page.table_hints.as_ref() else { return SubtreeRestyleResult::FallbackFullRestyle };
    let mut cx = Restyle {
        dom: &host.page.dom, engine: &host.engine, styles: &host.styles, base: &host.base_styles, tree: &host.paint_tree,
        hints, vp: host.media_ctx(), sizes: &host.styles.containers, visited: 0, scratch: StyleScratch::default(),
        updates: Vec::new(), layout_roots: Vec::new(),
    };
    for (&root, mut ancestors) in roots.iter().zip(containers) {
        if cx.dom.element_data(root).is_none() {
            continue;
        }
        if cx.shown(root).is_none() {
            if under_display_none(host, root) {
                continue;
            }
            return SubtreeRestyleResult::FallbackFullRestyle;
        }
        if cx.dom.shadow_host(cx.dom.subtree_root(root)).is_some() {
            return SubtreeRestyleResult::FallbackFullRestyle;
        }
        let parent = cx.dom.parent(root).filter(|&p| cx.dom.element_data(p).is_some());
        let parent_style = match parent {
            Some(p) => match cx.shown(p) {
                Some(s) => Some(s.clone()),
                None => return SubtreeRestyleResult::FallbackFullRestyle,
            },
            None => None,
        };
        let bloom = AncestorBloom::from_ancestors(ScopedElement::new(cx.dom, root));
        if cx.visit(root, parent_style.as_ref(), bloom, &mut ancestors, 0).is_err() {
            return SubtreeRestyleResult::FallbackFullRestyle;
        }
    }
    let Restyle { updates, layout_roots, .. } = cx;
    if updates.is_empty() {
        SubtreeRestyleResult::NoChange
    } else if layout_roots.is_empty() {
        SubtreeRestyleResult::PaintOnly(updates)
    } else {
        SubtreeRestyleResult::NeedsLayout { updates, layout_roots }
    }
}

pub(crate) fn blocks_decoration_propagation(node: &PaintNode) -> bool {
    let bs = &node.style.box_style;
    matches!(bs.position, Position::Absolute | Position::Fixed)
        || bs.float != Float::None
        || matches!(bs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable)
}

fn recompute_decoration(tree: &PaintableTree, owner: usize) -> TextDecoration {
    let mut chain = Vec::new();
    let mut cur = owner;
    loop {
        chain.push(cur);
        if blocks_decoration_propagation(&tree.nodes[cur]) {
            break;
        }
        let Some(p) = tree.nodes[cur].parent else { break };
        cur = p;
    }
    let mut deco = TextDecoration::default();
    for &idx in chain.iter().rev() {
        let style = &tree.nodes[idx].style;
        let bs = &style.box_style;
        let line = bs.text_decoration_line;
        if line.is_none() {
            continue;
        }
        deco = TextDecoration {
            underline: deco.underline || line.underline,
            overline: deco.overline || line.overline,
            line_through: deco.line_through || line.line_through,
            color: bs.text_decoration_color.unwrap_or(style.inherited.color),
            style: bs.text_decoration_style,
            thickness: bs.text_decoration_thickness.as_ref().map(|t| t.resolve(style.inherited.font_size)),
            underline_offset: bs.text_underline_offset,
        };
    }
    deco
}

fn patch_paint_style(pn: &mut PaintNode, new: &ComputedStyle) {
    let style = Arc::make_mut(&mut pn.style);
    copy_paint_scalars(style, new);
    copy_ext_paint(style, new);
}

fn patch_anonymous_children(tree: &mut PaintableTree, parent_idx: usize, src: &ComputedStyle) {
    let children = tree.nodes[parent_idx].children.clone();
    for c in children {
        if tree.nodes[c].id.is_none() {
            let style = Arc::make_mut(&mut tree.nodes[c].style);
            let inh = Arc::make_mut(&mut style.inherited);
            inh.color = src.inherited.color;
            inh.cursor = src.inherited.cursor;
            inh.caret_color = src.inherited.caret_color;
            inh.accent_color = src.inherited.accent_color;
            let css = src.inherited.ext.as_ref().and_then(|e| e.color_css.clone());
            if inh.ext.as_ref().and_then(|e| e.color_css.clone()) != css {
                Arc::make_mut(inh.ext.get_or_insert_with(Default::default)).color_css = css;
            }
            patch_anonymous_children(tree, c, src);
        }
    }
}

fn is_descendant_or_self(tree: &PaintableTree, mut idx: usize, targets: &HashSet<usize>) -> bool {
    loop {
        if targets.contains(&idx) {
            return true;
        }
        let Some(p) = tree.nodes[idx].parent else { return false };
        idx = p;
    }
}

fn collect_blocks_for_text_patch(tree: &PaintableTree, root_idx: usize, blocks: &mut HashSet<usize>) {
    // The nearest enclosing block with lines (for inline elements like `<a>`).
    let mut cur = Some(root_idx);
    while let Some(i) = cur {
        if !tree.nodes[i].lines.is_empty() {
            blocks.insert(i);
            break;
        }
        if tree.nodes[i].content != PaintContent::Inline {
            break;
        }
        cur = tree.nodes[i].parent;
    }
    // And every block with lines inside it.
    let mut stack = vec![root_idx];
    while let Some(i) = stack.pop() {
        if !tree.nodes[i].lines.is_empty() {
            blocks.insert(i);
        }
        stack.extend_from_slice(&tree.nodes[i].children);
    }
}

/// Patches the paint-only fields of the given boxes in the laid-out tree:
/// no layout, the spatial index stays valid.
pub(crate) fn patch_paint_nodes(host: &mut WebHost, patches: &[(NodeId, usize, ComputedStyle, bool)]) {
    let mut text_targets = HashSet::new();
    let mut text_blocks = HashSet::new();
    let mut touched: HashMap<usize, &ComputedStyle> = HashMap::new();
    let tree = &mut host.paint_tree;
    for (_, paint_idx, new_style, text_or_deco_changed) in patches {
        patch_paint_style(&mut tree.nodes[*paint_idx], new_style);
        patch_anonymous_children(tree, *paint_idx, new_style);
        if *text_or_deco_changed {
            text_targets.insert(*paint_idx);
            collect_blocks_for_text_patch(tree, *paint_idx, &mut text_blocks);
            touched.insert(*paint_idx, new_style);
        }
    }
    for &idx in &text_targets {
        if let (Some(m), Some(st)) = (tree.nodes[idx].marker.as_mut(), touched.get(&idx)) {
            m.color = st.inherited.color;
        }
    }
    for block_idx in text_blocks {
        for li in 0..tree.nodes[block_idx].lines.len() {
            for ii in 0..tree.nodes[block_idx].lines[li].items.len() {
                let LineItem::Text(t) = &tree.nodes[block_idx].lines[li].items[ii] else { continue };
                let owner = t.owner;
                if is_descendant_or_self(tree, owner, &text_targets) {
                    let color = tree.nodes[owner].style.inherited.color;
                    let decoration = recompute_decoration(tree, owner);
                    if let LineItem::Text(t) = &mut tree.nodes[block_idx].lines[li].items[ii] {
                        t.color = color;
                        t.decoration = decoration;
                    }
                }
            }
        }
    }
    host.dirty.paint = true;
    host.paint_cache.invalidate_paint();
}

/// Commits paint-only style updates: the computed styles (and the base styles
/// of an element under an animation), then the laid-out tree in place.
pub(crate) fn commit_paint_only_updates(host: &mut WebHost, updates: &[(NodeId, usize, ComputedStyle, bool)]) {
    for (node, _, style, _) in updates {
        if let Some(base) = host.base_styles.elements.get_mut(node) {
            *base = style.clone();
        }
        host.styles.elements.insert(*node, style.clone());
    }
    patch_paint_nodes(host, updates);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_only_diff_tolerates_unchanged_animations_and_rejects_stacking_flips() {
        let mut old = ComputedStyle::default();
        old.box_style.anim = Some(Default::default());
        let mut new = old.clone();
        Arc::make_mut(&mut new.inherited).color = makepad_web_types::Color::rgb(255, 0, 0);
        new.box_style.background_color = makepad_web_types::Color::rgb(0, 0, 255);
        new.box_style.author_face = true;
        assert!(is_paint_only_diff(&old, &new), "colour and face with the same transitions repaint only");
        new.box_style.opacity = 0.5;
        assert!(!is_paint_only_diff(&old, &new), "opacity crossing 1 makes a stacking context");
        old.box_style.opacity = 0.9;
        assert!(is_paint_only_diff(&old, &new), "opacity below 1 on both sides repaints only");
        new.box_style.anim = None;
        assert!(!is_paint_only_diff(&old, &new), "a changed transition list is more than paint");
        new.box_style.anim = old.box_style.anim.clone();
        new.box_style.padding.top = makepad_web_css::LengthPercentage::Px(3.0);
        assert!(!is_paint_only_diff(&old, &new), "geometry is never paint-only");
    }
}
