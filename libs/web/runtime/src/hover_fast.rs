//! Targeted `:hover` invalidation and paint-only incremental hover style patching.
//!
//! Avoids full-document `compute_styles` + `compute_layout` storms when hovering
//! elements during wheel scrolling or mouse movement:
//! 1. [`HoverFilter`] extracts the tags, classes, and ids referenced by `:hover`
//!    selectors in the active stylesheets. Hovering elements that cannot match any
//!    `:hover` selector does 0 style and 0 layout work.
//! 2. When a `:hover` selector *can* match a changed element, [`try_fast_hover_update`]
//!    recomputes styles for only that small subtree and — if only paint-only,
//!    non-stacking, non-geometry properties changed (e.g. `color`, `background-color`,
//!    `border-color`, `outline-color`, `text-decoration`, `cursor`) — patches
//!    `WebHost::styles` and `PaintableTree` in place for O(1) layout cost.
#![forbid(unsafe_code)]

use crate::dom_adapter::ScopedElement;
use crate::js_host::WebHost;
use crate::shadow_js::DocumentShadow;
use crate::tree_build::{layout_id, Sheets};
use makepad_web_css::selector::{Combinator, Compound, PseudoClass, SimpleSelector};
use makepad_web_css::{
    parse_inline_style, BorderCollapse, ComplexSelector, ComputedStyle, ContainerScope, Content,
    CssRule, Display, Float, Position, PseudoElement, SelectorList, ShadowStyleCtx, Stylesheet,
};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeId, MAX_TREE_DEPTH};
use makepad_web_layout::{LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_types::TextDecoration;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Max elements in an incrementally restyled hover subtree before falling back
/// to a normal full restyle.
const MAX_SUBTREE_NODES: usize = 128;

#[derive(Default)]
pub(crate) struct HoverFilter {
    pub(crate) match_all: bool,
    pub(crate) can_incremental: bool,
    tags: HashSet<String>,
    classes: HashSet<String>,
    ids: HashSet<String>,
}

fn pseudo_has_hover(p: &PseudoClass) -> bool {
    match p {
        PseudoClass::Hover => true,
        PseudoClass::Not(list) | PseudoClass::Is(list) | PseudoClass::Where(list) => list_has_hover(list),
        PseudoClass::NthChild { of: Some(list), .. }
        | PseudoClass::NthLastChild { of: Some(list), .. } => list_has_hover(list),
        PseudoClass::Has(rels) => rels.iter().any(|r| complex_has_hover(&r.selector)),
        PseudoClass::Host(Some(comp)) => compound_has_hover_any(comp),
        _ => false,
    }
}

fn compound_has_hover_any(comp: &Compound) -> bool {
    comp.simples.iter().any(|s| matches!(s, SimpleSelector::Pseudo(p) if pseudo_has_hover(p)))
}

fn compound_has_nested_hover(comp: &Compound) -> bool {
    comp.simples.iter().any(|s| match s {
        SimpleSelector::Pseudo(PseudoClass::Hover) => false,
        SimpleSelector::Pseudo(p) => pseudo_has_hover(p),
        _ => false,
    })
}

fn complex_has_hover(sel: &ComplexSelector) -> bool {
    sel.compounds.iter().any(compound_has_hover_any)
        || sel.slotted.as_ref().is_some_and(compound_has_hover_any)
}

fn list_has_hover(list: &SelectorList) -> bool {
    list.selectors.iter().any(complex_has_hover)
}

impl HoverFilter {
    pub(crate) fn build(sheets: &Sheets, shadow: &DocumentShadow) -> Self {
        let mut filter = Self {
            match_all: false,
            can_incremental: true,
            tags: HashSet::new(),
            classes: HashSet::new(),
            ids: HashSet::new(),
        };
        if !shadow.shadow_engines.is_empty() {
            filter.match_all = true;
            filter.can_incremental = false;
            return filter;
        }
        for &root in &sheets.roots {
            filter.scan_slot(sheets, root);
        }
        for &(_, id) in &shadow.document_adopted {
            if let Some(sheet) = shadow.sheets.get(&id) {
                filter.scan_sheet(&sheet.parsed);
            }
        }
        filter
    }

    fn scan_slot(&mut self, sheets: &Sheets, idx: usize) {
        let slot = &sheets.slots[idx];
        for &imp in &slot.imports {
            self.scan_slot(sheets, imp);
        }
        if let Some(sheet) = &slot.sheet {
            self.scan_sheet(sheet);
        }
    }

    fn scan_sheet(&mut self, sheet: &Stylesheet) {
        self.scan_rules(&sheet.rules);
    }

    fn scan_rules(&mut self, rules: &[CssRule]) {
        for rule in rules {
            match rule {
                CssRule::Style(r) => {
                    for sel in &r.selectors.selectors {
                        self.scan_selector(sel);
                    }
                }
                CssRule::Media(m) => self.scan_rules(&m.rules),
                CssRule::Supports(s) => self.scan_rules(&s.rules),
                CssRule::Container(c) => self.scan_rules(&c.rules),
                CssRule::LayerBlock(l) => self.scan_rules(&l.rules),
                CssRule::Scope(sc) => {
                    if sc.start.as_ref().is_some_and(list_has_hover)
                        || sc.end.as_ref().is_some_and(list_has_hover)
                    {
                        self.match_all = true;
                        self.can_incremental = false;
                    }
                    self.scan_rules(&sc.rules);
                }
                _ => {}
            }
        }
    }

    fn scan_selector(&mut self, sel: &ComplexSelector) {
        if !complex_has_hover(sel) {
            return;
        }
        if sel.slotted.as_ref().is_some_and(compound_has_hover_any) {
            self.match_all = true;
            self.can_incremental = false;
            return;
        }
        // `compounds` is stored right-to-left (0 is subject).
        for (idx, comp) in sel.compounds.iter().enumerate() {
            if !compound_has_hover_any(comp) {
                continue;
            }
            if compound_has_nested_hover(comp) {
                self.match_all = true;
                self.can_incremental = false;
                return;
            }
            // If any combinator to the right of `comp` is a sibling combinator,
            // hovering `comp` can affect sibling subtrees outside `comp`.
            for right in &sel.compounds[..idx] {
                if matches!(right.combinator, Combinator::NextSibling | Combinator::SubsequentSibling) {
                    self.can_incremental = false;
                }
            }
            // Extract the most specific static key on the `:hover` compound itself.
            if let Some(id) = comp.simples.iter().find_map(|s| match s {
                SimpleSelector::Id(id) => Some(id),
                _ => None,
            }) {
                self.ids.insert(id.clone());
            } else if let Some(cls) = comp.simples.iter().find_map(|s| match s {
                SimpleSelector::Class(c) => Some(c),
                _ => None,
            }) {
                self.classes.insert(cls.clone());
            } else if let Some(tag) = comp.simples.iter().find_map(|s| match s {
                SimpleSelector::Type(_, t) => Some(t),
                _ => None,
            }) {
                self.tags.insert(tag.clone());
            } else {
                self.match_all = true;
            }
        }
    }

    pub(crate) fn matches_element(&self, dom: &Dom, node: NodeId) -> bool {
        if self.match_all {
            return true;
        }
        let Some(e) = dom.element_data(node) else { return false };
        if !self.tags.is_empty() && self.tags.contains(e.tag.as_str()) {
            return true;
        }
        if !self.ids.is_empty() {
            if let Some(id) = e.attr("id") {
                if self.ids.contains(id) {
                    return true;
                }
            }
        }
        if !self.classes.is_empty() {
            if let Some(cls) = e.attr("class") {
                if cls.split_ascii_whitespace().any(|c| self.classes.contains(c)) {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn may_affect_any(&self, dom: &Dom, changed: &[NodeId]) -> bool {
        if self.match_all {
            return !changed.is_empty();
        }
        if self.tags.is_empty() && self.classes.is_empty() && self.ids.is_empty() {
            return false;
        }
        changed.iter().any(|&n| self.matches_element(dom, n))
    }
}

fn is_paint_only_diff(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    if old.box_style.anim.is_some() || new.box_style.anim.is_some() {
        return false;
    }
    if old.custom_properties != new.custom_properties {
        return false;
    }
    if old.box_style.border_color != new.box_style.border_color
        && old.inherited.border_collapse == BorderCollapse::Collapse
    {
        return false;
    }
    let mut patched = old.clone();
    {
        let inh = Arc::make_mut(&mut patched.inherited);
        inh.color = new.inherited.color;
        inh.cursor = new.inherited.cursor;
        inh.caret_color = new.inherited.caret_color;
        inh.accent_color = new.inherited.accent_color;
    }
    patched.box_style.background_color = new.box_style.background_color;
    patched.box_style.border_color = new.box_style.border_color;
    patched.box_style.outline_color = new.box_style.outline_color;
    patched.box_style.text_decoration_line = new.box_style.text_decoration_line;
    patched.box_style.text_decoration_color = new.box_style.text_decoration_color;
    patched.box_style.text_decoration_style = new.box_style.text_decoration_style;
    patched.box_style.inherits_color = new.box_style.inherits_color;
    patched == *new
}

fn has_table_or_list_hint(dom: &Dom, node: NodeId) -> bool {
    let mut cur = Some(node);
    while let Some(n) = cur {
        if let Some(e) = dom.element_data(n) {
            if (e.is_html("table") && (e.attr("border").is_some() || e.attr("cellpadding").is_some() || e.attr("cellspacing").is_some()))
                || (e.is_html("ol") && e.attr("start").is_some())
                || (e.is_html("li") && e.attr("value").is_some())
            {
                return true;
            }
        }
        cur = dom.parent(n);
    }
    false
}

fn is_replaced_elem(e: &ElementData) -> bool {
    match e.ns {
        Namespace::Html => matches!(
            e.tag.as_str(),
            "img" | "embed" | "input" | "select" | "textarea" | "button" | "canvas" | "iframe" | "video" | "audio" | "br"
        ),
        Namespace::Svg => e.tag == "svg",
        Namespace::MathMl => false,
    }
}

fn blocks_decoration_propagation(node: &PaintNode) -> bool {
    let bs = &node.style.box_style;
    matches!(bs.position, Position::Absolute | Position::Fixed)
        || bs.float != Float::None
        || matches!(
            bs.display,
            Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable
        )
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
    let inh = Arc::make_mut(&mut style.inherited);
    inh.color = new.inherited.color;
    inh.cursor = new.inherited.cursor;
    inh.caret_color = new.inherited.caret_color;
    inh.accent_color = new.inherited.accent_color;
    style.box_style.background_color = new.box_style.background_color;
    style.box_style.border_color = new.box_style.border_color;
    style.box_style.outline_color = new.box_style.outline_color;
    style.box_style.text_decoration_line = new.box_style.text_decoration_line;
    style.box_style.text_decoration_color = new.box_style.text_decoration_color;
    style.box_style.text_decoration_style = new.box_style.text_decoration_style;
    style.box_style.inherits_color = new.box_style.inherits_color;
}

fn patch_anonymous_children(tree: &mut PaintableTree, parent_idx: usize, inh_src: &ComputedStyle) {
    let children = tree.nodes[parent_idx].children.clone();
    for c in children {
        if tree.nodes[c].id.is_none() {
            let style = Arc::make_mut(&mut tree.nodes[c].style);
            let inh = Arc::make_mut(&mut style.inherited);
            inh.color = inh_src.inherited.color;
            inh.cursor = inh_src.inherited.cursor;
            inh.caret_color = inh_src.inherited.caret_color;
            inh.accent_color = inh_src.inherited.accent_color;
            patch_anonymous_children(tree, c, inh_src);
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
    // Nearest enclosing block with lines (for inline elements like `<a>`).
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
    // Also any descendant blocks inside `root_idx`.
    let mut stack = vec![root_idx];
    while let Some(i) = stack.pop() {
        if !tree.nodes[i].lines.is_empty() {
            blocks.insert(i);
        }
        stack.extend_from_slice(&tree.nodes[i].children);
    }
}

/// Attempts to handle a hover chain change without a full-document restyle/relayout.
/// Returns `true` if completely handled, or `false` to fall back to `host.dirty.style = true`.
pub(crate) fn try_fast_hover_update(host: &mut WebHost, changed: &[NodeId]) -> bool {
    if !host.page.traits.hover || changed.is_empty() {
        return true;
    }
    if host.paint_cache.hover_filter.is_none() {
        host.paint_cache.hover_filter = Some(HoverFilter::build(&host.page.sheets, &host.shadow));
    }
    let filter = host.paint_cache.hover_filter.as_ref().expect("filter built");
    if !filter.may_affect_any(&host.page.dom, changed) {
        return true;
    }
    if !filter.can_incremental
        || host.dirty.style
        || host.dirty.layout
        || host.dirty.engine
        || host.dirty.hints
        || !host.has_rendered_once
        || host.paint_tree.nodes.is_empty()
        || !host.styles.containers.is_empty()
        || host.animations.has_effects()
        || host.page.generation != Some(host.page.dom.generation())
    {
        return false;
    }

    // Minimal roots among `changed` that can match `:hover`.
    let mut candidates: Vec<NodeId> = changed
        .iter()
        .copied()
        .filter(|&n| filter.matches_element(&host.page.dom, n))
        .collect();
    if candidates.is_empty() {
        return true;
    }
    let cand_set: HashSet<NodeId> = candidates.iter().copied().collect();
    candidates.retain(|&n| {
        let mut p = host.page.dom.parent(n);
        while let Some(anc) = p {
            if cand_set.contains(&anc) {
                return false;
            }
            p = host.page.dom.parent(anc);
        }
        true
    });

    let vp = host.media_ctx();
    let dom = &host.page.dom;
    let mut updates: Vec<(NodeId, usize, ComputedStyle, bool)> = Vec::new();
    let mut visited = 0usize;

    for root in candidates {
        if has_table_or_list_hint(dom, root) {
            return false;
        }
        let parent_style = dom.parent(root).and_then(|p| host.styles.elements.get(&p)).cloned();
        let mut stack: Vec<(NodeId, Option<ComputedStyle>, usize)> = vec![(root, parent_style, 0)];
        while let Some((node, parent_st, depth)) = stack.pop() {
            visited += 1;
            if visited > MAX_SUBTREE_NODES || depth >= MAX_TREE_DEPTH {
                return false;
            }
            let Some(data) = dom.element_data(node) else { continue };
            if data.shadow_root.is_some() || data.ns == Namespace::Svg {
                return false;
            }
            let Some(old_style) = host.styles.elements.get(&node) else {
                // Element wasn't styled (e.g. under `display: none`); cannot affect paint unless shown.
                continue;
            };
            let element = ScopedElement::new(dom, node);
            let inline = data.attr("style").map(parse_inline_style).unwrap_or_default();
            let containers = ContainerScope { ancestors: &[] };
            let new_style = host.engine.compute_style_scoped_cq(
                element,
                parent_st.as_ref(),
                &inline,
                vp,
                None,
                ShadowStyleCtx::default(),
                containers,
            );
            // Verify generated pseudo-element styles did not change.
            if new_style.box_style.display == Display::ListItem {
                let m = host.engine.compute_pseudo_style_scoped_cq(
                    element, PseudoElement::Marker, &new_style, vp, ShadowStyleCtx::default(), containers,
                );
                if m.as_ref() != host.styles.marker.get(&node) {
                    return false;
                }
            }
            let has_children = new_style.box_style.display != Display::None && !is_replaced_elem(data);
            if has_children {
                for (pseudo, map) in [(PseudoElement::Before, &host.styles.before), (PseudoElement::After, &host.styles.after)] {
                    let g = host.engine.compute_pseudo_style_scoped_cq(
                        element, pseudo, &new_style, vp, ShadowStyleCtx::default(), containers,
                    ).filter(|s| matches!(s.box_style.content, Content::Text(_) | Content::Items(_)));
                    if g.as_ref() != map.get(&node) {
                        return false;
                    }
                }
            }
            let changed_self = new_style != *old_style;
            if changed_self {
                if !is_paint_only_diff(old_style, &new_style) {
                    return false;
                }
                let Some(paint_idx) = host.paint_tree.index_of(layout_id(node)) else {
                    return false;
                };
                if host.paint_tree.canvas_background_node == Some(paint_idx)
                    || host.paint_tree.nodes[paint_idx].is_ib_wrapper()
                    || host.paint_tree.nodes[paint_idx].parent.is_some_and(|p| host.paint_tree.nodes[p].is_ib_wrapper())
                    || matches!(host.paint_tree.nodes[paint_idx].content, PaintContent::Form(_))
                {
                    return false;
                }
                let text_or_deco_changed = old_style.inherited.color != new_style.inherited.color
                    || old_style.box_style.text_decoration_line != new_style.box_style.text_decoration_line
                    || old_style.box_style.text_decoration_color != new_style.box_style.text_decoration_color
                    || old_style.box_style.text_decoration_style != new_style.box_style.text_decoration_style;
                updates.push((node, paint_idx, new_style.clone(), text_or_deco_changed));
            }
            if has_children {
                for child in dom.children(node) {
                    if dom.element_data(child).is_some() {
                        stack.push((child, Some(new_style.clone()), depth + 1));
                    }
                }
            }
        }
    }

    if updates.is_empty() {
        return true;
    }

    // Commit paint-only style updates in place (0 layout, PaintIndex stays valid!).
    let mut text_targets = HashSet::new();
    let mut text_blocks = HashSet::new();
    let mut touched_nodes: HashMap<usize, ComputedStyle> = HashMap::new();
    for (node, paint_idx, new_style, text_or_deco_changed) in updates {
        host.styles.elements.insert(node, new_style.clone());
        patch_paint_style(&mut host.paint_tree.nodes[paint_idx], &new_style);
        patch_anonymous_children(&mut host.paint_tree, paint_idx, &new_style);
        if text_or_deco_changed {
            text_targets.insert(paint_idx);
            collect_blocks_for_text_patch(&host.paint_tree, paint_idx, &mut text_blocks);
            touched_nodes.insert(paint_idx, new_style);
        }
    }
    if !text_targets.is_empty() {
        for &idx in &text_targets {
            if let Some(m) = host.paint_tree.nodes[idx].marker.as_mut() {
                if let Some(st) = touched_nodes.get(&idx) {
                    m.color = st.inherited.color;
                }
            }
        }
        for block_idx in text_blocks {
            let line_count = host.paint_tree.nodes[block_idx].lines.len();
            for li in 0..line_count {
                let item_count = host.paint_tree.nodes[block_idx].lines[li].items.len();
                for ii in 0..item_count {
                    let owner = match &host.paint_tree.nodes[block_idx].lines[li].items[ii] {
                        LineItem::Text(t) => t.owner,
                        _ => continue,
                    };
                    if is_descendant_or_self(&host.paint_tree, owner, &text_targets) {
                        let new_color = host.paint_tree.nodes[owner].style.inherited.color;
                        let new_deco = recompute_decoration(&host.paint_tree, owner);
                        if let LineItem::Text(t) = &mut host.paint_tree.nodes[block_idx].lines[li].items[ii] {
                            t.color = new_color;
                            t.decoration = new_deco;
                        }
                    }
                }
            }
        }
    }

    host.dirty.paint = true;
    host.paint_cache.invalidate_paint();
    true
}
