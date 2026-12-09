#![forbid(unsafe_code)]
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

use crate::dom_adapter::{ScopedElement, TopLayerSet};
use crate::js_host::WebHost;
use crate::tree_build::{is_replaced, layout_id, list_hint, table_hints, Styles};
use makepad_web_css::style_ext::{InheritedExt, StyleExt};
use makepad_web_css::{
    map_point, parse_inline_style, AncestorBloom, BackgroundImage, BorderCollapse, BoxStyle, ComputedStyle, ContainerEntry,
    ContainerScope, Content, Display, FlexWrap, Float, Isolation, Overflow, Position, PropId, PseudoElement, RuleSet, ShadowStyleCtx,
    StyleEngine, StyleScratch, ViewportCtx,
};
use makepad_web_dom::{Dom, Namespace, NodeId, MAX_TREE_DEPTH};
use makepad_web_layout::{LineItem, PaintContent, PaintNode, PaintableTree, TextFragment};
use makepad_web_types::{Point, Rect, Size, TextDecoration};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The most elements one incremental restyle visits before a full restyle is cheaper.
pub(crate) const MAX_PATCH_SUBTREE_NODES: usize = 256;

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
    /// True when changed paint bounds require refreshing this subtree in the spatial index.
    pub bounds_changed: bool,
}

/// The properties a change of which only repaints (without layout).
const PAINT_PROPS: [PropId; 19] = [
    PropId::Color, PropId::BackgroundColor, PropId::BorderTopColor, PropId::BorderRightColor,
    PropId::BorderBottomColor, PropId::BorderLeftColor, PropId::OutlineColor, PropId::OutlineWidth,
    PropId::OutlineStyle, PropId::OutlineOffset, PropId::BoxShadow, PropId::TextDecorationColor,
    PropId::TextDecorationLine, PropId::TextDecorationStyle, PropId::CaretColor, PropId::AccentColor,
    PropId::Cursor, PropId::Opacity, PropId::Transform,
];

pub(crate) fn is_paint_only_anim_prop(prop: PropId) -> bool {
    matches!(
        prop,
        PropId::Color | PropId::BackgroundColor | PropId::BorderTopColor | PropId::BorderRightColor
            | PropId::BorderBottomColor | PropId::BorderLeftColor | PropId::OutlineColor
            | PropId::TextDecorationColor | PropId::TextDecorationLine | PropId::TextDecorationStyle
            | PropId::CaretColor | PropId::AccentColor | PropId::Cursor | PropId::Opacity | PropId::Transform
    )
}

/// True when an outline, shadow, filter or transform change can move the painted bounds.
pub(crate) fn paint_bounds_changed(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    let (a, b) = (&old.box_style, &new.box_style);
    a.outline_width != b.outline_width
        || a.outline_style != b.outline_style
        || a.outline_auto != b.outline_auto
        || a.outline_offset != b.outline_offset
        || a.box_shadow != b.box_shadow
        || a.filter != b.filter
        || a.transform != b.transform
}

/// True when `bs` establishes a stacking context independently of `opacity`.
fn has_non_opacity_stacking_context(bs: &BoxStyle) -> bool {
    (bs.z_index.is_some() && bs.position != Position::Static)
        || !bs.transform.is_empty()
        || !bs.filter.is_empty()
        || bs.isolation == Isolation::Isolate
}

/// True when all background-image layers are pure CSS gradients / `none` (never `url(...)`).
fn gradient_only_bg(images: &[BackgroundImage]) -> bool {
    images.iter().all(|img| !matches!(img, BackgroundImage::Url(_)))
}

/// Copies the paint-only fields of `src` into `dst` (the `StyleExt` entries are
/// handled by [`strip_ext_paint`] / [`copy_ext_paint`]).
fn copy_paint_scalars(dst: &mut ComputedStyle, src: &ComputedStyle) {
    let inh = Arc::make_mut(&mut dst.inherited);
    inh.color = src.inherited.color;
    inh.cursor = src.inherited.cursor;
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
    // The background shorthand also sets background-size. Without an image its
    // computed size can be copied exactly without changing any geometry.
    if b.background_sizes != s.background_sizes && !b.has_background_image() && !s.has_background_image() {
        b.background_sizes = s.background_sizes.clone();
    }
    let fixed_att = b.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundAttachment)).is_some_and(|v| v.contains("fixed"));
    if gradient_only_bg(&b.background_images) && gradient_only_bg(&s.background_images)
        && (!fixed_att || b.has_background_image() == s.has_background_image())
    {
        b.background_images = s.background_images.clone();
    }
    b.border_color = s.border_color;
    b.outline_color = s.outline_color;
    b.outline_width = s.outline_width;
    b.outline_style = s.outline_style;
    b.outline_auto = s.outline_auto;
    b.outline_offset = s.outline_offset;
    b.box_shadow = s.box_shadow.clone();
    if b.filter.is_empty() == s.filter.is_empty()
        && b.ext.as_ref().and_then(|e| e.filter_css.as_ref()).is_none()
        && s.ext.as_ref().and_then(|e| e.filter_css.as_ref()).is_none()
    {
        b.filter = s.filter.clone();
    }
    b.text_decoration_line = s.text_decoration_line;
    b.text_decoration_color = s.text_decoration_color;
    b.text_decoration_style = s.text_decoration_style;
    b.inherits_color = s.inherits_color;
    // A non-form box gaining a background flips the face flag; forms only patch when `author_face` is unchanged.
    b.author_face = s.author_face;
    b.opacity = s.opacity;
    if b.transform != s.transform && b.has_transform() && s.has_transform()
        && !b.transform_style_preserve_3d() && !s.transform_style_preserve_3d()
    {
        b.transform = s.transform.clone();
    }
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
/// geometry, no stacking (opacity/filter stacking status unchanged), the same animations.
pub(crate) fn is_paint_only_diff(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    is_paint_only_diff_inner(old, new, false)
}

/// Like [`is_paint_only_diff`], for [`crate::anim_patch`] where `AnimationEngine::sample`
/// has already propagated custom-property changes to every affected descendant.
pub(crate) fn is_paint_only_diff_for_anim(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    is_paint_only_diff_inner(old, new, true)
}

fn is_paint_only_diff_inner(old: &ComputedStyle, new: &ComputedStyle, allow_custom_props: bool) -> bool {
    let (a, b) = (&old.box_style, &new.box_style);
    if a.transform != b.transform && (!a.has_transform() || !b.has_transform()
        || a.transform_style_preserve_3d() || b.transform_style_preserve_3d())
    {
        return false;
    }
    if old.box_style.anim != new.box_style.anim || (!allow_custom_props && old.custom_properties != new.custom_properties) {
        return false;
    }
    if (old.box_style.opacity < 1.0) != (new.box_style.opacity < 1.0)
        && (!(has_non_opacity_stacking_context(&old.box_style) && has_non_opacity_stacking_context(&new.box_style))
            || old.box_style.transform_style_preserve_3d()
            || new.box_style.transform_style_preserve_3d())
    {
        return false;
    }
    if old.box_style.filter.is_empty() != new.box_style.filter.is_empty() {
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
    if allow_custom_props && old.custom_properties != new.custom_properties {
        let mut a = without_paint(old, new);
        let b = without_paint(new, new);
        a.custom_properties = Arc::clone(&b.custom_properties);
        return a == b;
    }
    without_paint(old, new) == without_paint(new, new)
}

/// The query containers above `node`, outermost first, as the full pass stacks them.
pub(crate) fn container_ancestors_for(host: &WebHost, node: NodeId) -> Vec<ContainerEntry> {
    container_ancestors_in(&host.styles, &host.base_styles, &host.page.dom, node, host.engine.has_dynamic_container_queries())
}

/// The query containers above node, outermost first, using their unanimated names and types.
pub(crate) fn container_ancestors_in(styles: &Styles, base: &Styles, dom: &Dom, node: NodeId, need_tree: bool) -> Vec<ContainerEntry> {
    let mut out = Vec::new();
    if styles.containers.is_empty() {
        return out;
    }
    for a in dom.ancestors(node) {
        let Some(&size) = styles.containers.get(&a) else { continue };
        let Some(style) = base.elements.get(&a).or_else(|| styles.elements.get(&a)) else { continue };
        out.push(ContainerEntry { names: style.box_style.container_names.clone(), kind: style.box_style.container_type, size,
            tree: need_tree.then(|| makepad_web_css::TreeCountCtx::for_element(ScopedElement::new(dom, a))) });
    }
    out.reverse();
    out
}

/// A box a paint-only patch may touch: not the canvas, no block-in-inline
/// wrapper around it, not a form control (whose face depends on the cascade).
pub(crate) fn in_multicol(tree: &PaintableTree, idx: usize) -> bool {
    std::iter::successors(Some(idx), |&p| tree.nodes[p].parent)
        .any(|p| !tree.nodes[p].column_boxes.is_empty())
}

pub(crate) fn valid_paint_target(tree: &PaintableTree, idx: usize) -> bool {
    let n = &tree.nodes[idx];
    tree.canvas_background_node != Some(idx)
        && !n.is_ib_wrapper()
        && !n.parent.is_some_and(|p| tree.nodes[p].is_ib_wrapper())
        && !matches!(n.content, PaintContent::Form(_))
        && !in_multicol(tree, idx)
}

/// Whether a paint-only patch of paint node `idx` could make or break a lam-alef drawn as one
/// glyph across inline boxes. Layout ligates them only between runs that paint alike, through
/// boxes without paint effects, so a restyle there needs layout: when `idx` encloses a run of
/// such a ligature, or Arabic letters that meet those of another owner or across another box's
/// edge (an empty box's too), on one line or across a soft wrap (the reverse transition, runs
/// kept apart that the restyle lets ligate). Paint still splits a ligature whose runs stop
/// painting alike, should one reach it. Cost: one pass over the lines it reaches.
pub(crate) fn near_cross_owner_arabic(tree: &PaintableTree, idx: usize) -> bool {
    let id = tree.nodes[idx].id;
    let encloses = |mut x: usize| {
        for _ in 0..MAX_TREE_DEPTH {
            let n = &tree.nodes[x];
            if x == idx || (id.is_some() && n.id == id) {
                return true;
            }
            match n.inline_parent_id.and_then(|i| tree.index_of(i)).filter(|&p| p != x).or(n.parent) {
                Some(p) => x = p,
                None => return false,
            }
        }
        false
    };
    let arabic = |c: char| matches!(c as u32, 0x0600..=0x06FF | 0x0750..=0x077F | 0x0870..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF);
    let letters = |t: &TextFragment| t.text.chars().filter(|&c| !TextFragment::joins_transparently(c)).collect::<Vec<_>>();
    // A box and its pieces on later lines are one owner.
    let key = |o: usize| tree.nodes[o].id.ok_or(o);
    // Run `a`'s last letter meets run `b`'s first in logical order, across the edges and marks of
    // `between`: two owners there, one of them restyled.
    let meets = |(a, a_owner): (&[char], usize), between: &[usize], (b, b_owner): (&[char], usize)| {
        let owners = || std::iter::once(a_owner).chain(between.iter().copied()).chain(std::iter::once(b_owner));
        a.last().is_some_and(|&c| arabic(c)) && b.first().is_some_and(|&c| arabic(c))
            && owners().any(|o| key(o) != key(a_owner)) && owners().any(&encloses)
    };
    // From one end of a line in logical order: the first run with letters, and the boxes and
    // mark-only runs before it; nothing past an atomic inline. A lone hyphen may be the one a
    // discretionary break shows at the line's end: it goes away when the pair rejoins, so the
    // scan goes on past it.
    let edge = |items: &mut dyn Iterator<Item = &LineItem>| {
        let mut between = Vec::new();
        for item in items {
            match item {
                LineItem::Text(t) => match letters(t) {
                    own if own.is_empty() || own == ['-'] || own == ['\u{2010}'] => between.push(t.owner),
                    own => return Some((own, t.owner, between)),
                },
                LineItem::InlineBox { node, .. } => between.push(*node),
                LineItem::Atomic { .. } => return None,
            }
        }
        None
    };
    let root = match tree.nodes[idx].content {
        PaintContent::Inline => tree.nodes[idx].parent.unwrap_or(idx),
        _ => idx,
    };
    let mut stack = vec![root];
    while let Some(b) = stack.pop() {
        let n = &tree.nodes[b];
        stack.extend(n.children.iter().copied());
        let rtl = n.style.inherited.direction == makepad_web_css::Direction::Rtl;
        for (k, line) in n.lines.iter().enumerate() {
            // The last run with letters to the left, and the boxes and mark-only runs since.
            let mut left: Option<(Vec<char>, usize, Vec<usize>)> = None;
            for item in &line.items {
                let t = match item {
                    LineItem::Text(t) => t,
                    LineItem::InlineBox { node, .. } => {
                        if let Some((_, _, between)) = left.as_mut() {
                            between.push(*node);
                        }
                        continue;
                    }
                    LineItem::Atomic { .. } => {
                        left = None;
                        continue;
                    }
                };
                if (t.shaping_text.as_deref() == Some("") || t.shaping_advance > 0.0) && encloses(t.owner) {
                    return true;
                }
                let own = letters(t);
                if own.is_empty() {
                    if let Some((_, _, between)) = left.as_mut() {
                        between.push(t.owner);
                    }
                    continue;
                }
                // Runs with Arabic letters are right to left: this one, on the right, comes first.
                if let Some((a, owner, between)) = left.take() {
                    if meets((&own, t.owner), &between, (&a, owner)) {
                        return true;
                    }
                }
                left = Some((own, t.owner, Vec::new()));
            }
            // A soft wrap: this line's logical end meets the next line's logical start.
            let Some(next) = n.lines.get(k + 1) else { continue };
            let end = if rtl { edge(&mut line.items.iter()) } else { edge(&mut line.items.iter().rev()) };
            let start = if rtl { edge(&mut next.items.iter().rev()) } else { edge(&mut next.items.iter()) };
            if let (Some((a, a_owner, mut between)), Some((b, b_owner, after))) = (end, start) {
                between.extend(after);
                if meets((&a, a_owner), &between, (&b, b_owner)) {
                    return true;
                }
            }
        }
    }
    false
}

/// The hidden parent whose scroll extent can be rebuilt from paint boxes alone.
/// Layout retains other inputs (flow margins, lines, resolved padding) only on its fragments.
pub(crate) fn can_patch_transform_paint_only(tree: &PaintableTree, idx: usize, new_style: &ComputedStyle) -> Option<usize> {
    let node = &tree.nodes[idx];
    let p = node.parent?;
    let parent = &tree.nodes[p];
    let bs = &parent.style.box_style;
    if p == 0 || bs.overflow_x != Overflow::Hidden || bs.overflow_y != Overflow::Hidden
        || parent.scroll_offset != Point::ZERO || !parent.lines.is_empty() || parent.children.len() > 32
        || parent.marker.is_some() || parent.marker_image.is_some() || !parent.column_boxes.is_empty()
        || tree.node_transform(idx).is_none() || new_style.box_style.transform_matrix(node.border_box).is_none()
    {
        return None;
    }
    if std::iter::successors(Some(p), |&i| tree.nodes[i].parent).any(|i| {
        let a = &tree.nodes[i].style.box_style;
        a.line_clamp.is_some() || a.std_line_clamp.is_some()
    }) {
        return None;
    }
    let zero_padding = parent.content_box == parent.padding_box && bs.padding == Default::default();
    for &c in &parent.children {
        let child = &tree.nodes[c];
        let bs = &child.style.box_style;
        if child.content == PaintContent::Inline || !child.children.is_empty() || !child.lines.is_empty()
            || bs.clip_axes() != (false, false) || bs.float != Float::None || bs.position == Position::Sticky
            || (!child.style.is_out_of_flow() && !(zero_padding && tree.node_transform(c).is_some()))
        {
            return None;
        }
    }
    Some(p)
}

/// Matches the layout emitter's scroll origin, including reversed flex axes.
fn scroll_overflow_neg(style: &ComputedStyle) -> (bool, bool) {
    let ws = style.inherited.writing_space();
    let start_at_max = |x| if x == ws.inline_is_y() {
        ws.mode.is_block_rtl()
    } else {
        ws.mode.is_inline_reversed(ws.dir)
    };
    let bs = &style.box_style;
    if matches!(bs.display, Display::Flex | Display::InlineFlex) {
        let main_x = bs.flex_direction.is_row() ^ ws.inline_is_y();
        let main = bs.flex_direction.is_reverse() ^ start_at_max(main_x);
        let cross = (bs.flex_wrap == FlexWrap::WrapReverse) ^ start_at_max(!main_x);
        if main_x { (main, cross) } else { (cross, main) }
    } else {
        (start_at_max(true), start_at_max(false))
    }
}

fn overflow_union(a: Rect, b: Rect) -> Rect {
    if b.width <= 0.0 && b.height <= 0.0 {
        return a;
    }
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

fn map_affine_rect(m: [f32; 6], r: Rect) -> Rect {
    let [first, rest @ ..] = [
        Point::new(r.x, r.y), Point::new(r.right(), r.y),
        Point::new(r.x, r.bottom()), Point::new(r.right(), r.bottom()),
    ].map(|pt| map_point(m, pt));
    let (mut lo, mut hi) = (first, first);
    for pt in rest {
        lo = Point::new(lo.x.min(pt.x), lo.y.min(pt.y));
        hi = Point::new(hi.x.max(pt.x), hi.y.max(pt.y));
    }
    Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y)
}

/// Mirrors paintable_emit's coverage and origin clamp for the eligible leaf children.
fn recompute_hidden_parent_overflow_rect(tree: &mut PaintableTree, p: usize) {
    let parent = &tree.nodes[p];
    let pad = parent.padding_box;
    let (neg_x, neg_y) = scroll_overflow_neg(&parent.style);
    let outside = |lo, hi, size, origin, neg| if neg {
        (size > 0.0 && lo >= origin) || lo > origin
    } else {
        (size > 0.0 && hi <= origin) || hi < origin
    };
    let mut overflow = pad;
    let content = parent.content_box;
    let (mut inflow_l, mut inflow_r) = (content.right(), content.x);
    let (mut inflow_t, mut inflow_b) = (content.bottom(), content.y);
    let mut has_inflow = false;
    for &c in &parent.children {
        if tree.is_viewport_fixed(c) {
            continue;
        }
        let child = &tree.nodes[c];
        let mut covered = overflow_union(child.border_box, child.overflow_rect);
        let matrix = tree.node_transform(c);
        if let Some(m) = matrix {
            covered = map_affine_rect(m, covered);
        }
        if outside(covered.x, covered.right(), covered.width, if neg_x { pad.right() } else { pad.x }, neg_x)
            || outside(covered.y, covered.bottom(), covered.height, if neg_y { pad.bottom() } else { pad.y }, neg_y)
        {
            continue;
        }
        if !child.style.is_out_of_flow() && matrix.is_some() && (covered.width > 0.0 || covered.height > 0.0) {
            has_inflow = true;
            inflow_l = inflow_l.min(covered.x);
            inflow_r = inflow_r.max(covered.right());
            inflow_t = inflow_t.min(covered.y);
            inflow_b = inflow_b.max(covered.bottom());
        }
        overflow = overflow_union(overflow, covered);
    }
    if has_inflow {
        // Eligible in-flow children have a zero-padding parent. Keep the emitter's
        // separate edge maxima and extent calculation before clamping to the origin.
        let x = if neg_x { overflow.x.min(inflow_l) } else { overflow.x };
        let r = if neg_x { overflow.right() } else { overflow.right().max(inflow_r + 0.0) };
        let y = if neg_y { overflow.y.min(inflow_t) } else { overflow.y };
        let b = if neg_y { overflow.bottom() } else { overflow.bottom().max(inflow_b + 0.0) };
        overflow = Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0));
    }
    let (left, right) = if neg_x { (overflow.x, pad.right()) } else { (pad.x, overflow.right()) };
    let (top, bottom) = if neg_y { (overflow.y, pad.bottom()) } else { (pad.y, overflow.bottom()) };
    tree.nodes[p].overflow_rect = Rect::new(left, top, right - left, bottom - top);
}

/// True when any flat-tree DOM ancestor above `node` applies `line-clamp` / `-webkit-line-clamp`
/// (crossing assigned `<slot>`s, shadow hosts, and out-of-flow containing-block boundaries).
pub(crate) fn has_ancestor_line_clamp_dom(
    dom: &Dom,
    shadow: &crate::shadow_js::DocumentShadow,
    styles: &Styles,
    node: NodeId,
) -> bool {
    let mut cur = node;
    for _ in 0..256 {
        let Some(next) = crate::relayout_local::flat_tree_parent(dom, shadow, cur) else {
            return false;
        };
        cur = next;
        if let Some(s) = styles.elements.get(&cur) {
            if s.box_style.line_clamp.is_some() || s.box_style.std_line_clamp.is_some() {
                return true;
            }
        }
    }
    true
}

/// True when paint-only color/text-decoration patching on `node` cannot safely recompute every
/// `TextFragment` under `node`'s paint subtree: a flat-tree `display: contents` ancestor with
/// `text-decoration-line`, a `::first-line`/`::first-letter` block on/above/below `node`,
/// a `display: contents` descendant or `::before`/`::after` pseudo anywhere inside `node`'s
/// non-`display: none` subtree (including inside atomic inlines, floats, abspos, and shadow
/// trees), a `<slot>` element, or an active CSS carousel.
pub(crate) fn has_contents_decoration_around(
    dom: &Dom,
    shadow: &crate::shadow_js::DocumentShadow,
    styles: &Styles,
    has_carousel: bool,
    node: NodeId,
) -> bool {
    if has_carousel {
        return true;
    }
    let blocks = |bs: &BoxStyle| {
        matches!(bs.position, Position::Absolute | Position::Fixed)
            || bs.float != Float::None
            || matches!(bs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable)
    };
    let has_special_pseudo = |id: NodeId, s: Option<&ComputedStyle>| {
        s.is_some_and(|st| {
            st.box_style.first_letter.is_some()
                || st.box_style.ext.as_deref().is_some_and(|e| e.first_line.is_some())
        }) || styles.before.get(&id).is_some_and(|p| p.box_style.display == Display::Contents)
            || styles.after.get(&id).is_some_and(|p| p.box_style.display == Display::Contents)
    };
    if has_special_pseudo(node, styles.elements.get(&node))
        || dom.element_data(node).is_some_and(|e| e.is_html("slot"))
    {
        return true;
    }
    let mut cur = node;
    let mut anc_done = false;
    for _ in 0..256 {
        let parent_sr = dom.parent(cur).and_then(|p| dom.shadow_root(p));
        let assigned_slot = match parent_sr {
            Some(sr) if shadow.manual_roots.contains(&sr) => shadow.manual_assigned_slot(dom, cur),
            Some(_) => dom.assigned_slot(cur),
            None => None,
        };
        let Some(next) = assigned_slot.or_else(|| dom.parent(cur).or_else(|| dom.shadow_host(cur))) else {
            anc_done = true;
            break;
        };
        cur = next;
        let Some(s) = styles.elements.get(&cur) else { continue };
        if s.box_style.first_letter.is_some()
            || s.box_style.ext.as_deref().is_some_and(|e| e.first_line.is_some())
        {
            return true;
        }
        if s.box_style.display == Display::Contents {
            if !s.box_style.text_decoration_line.is_none() {
                return true;
            }
        } else if blocks(&s.box_style) {
            anc_done = true;
            break;
        }
    }
    if !anc_done {
        return true;
    }
    let mut stack: Vec<NodeId> = Vec::new();
    if let Some(sr) = dom.shadow_root(node) {
        stack.push(sr);
    }
    stack.extend(dom.children(node));
    let mut visited = 0usize;
    while let Some(d) = stack.pop() {
        visited += 1;
        if visited > MAX_PATCH_SUBTREE_NODES {
            return true;
        }
        let Some(s) = styles.elements.get(&d) else {
            // Shadow roots without element styles still pass into their children.
            if dom.node(d).is_some_and(|n| n.is_shadow_root()) {
                stack.extend(dom.children(d));
            }
            continue;
        };
        if s.box_style.display == Display::None {
            continue;
        }
        if s.box_style.display == Display::Contents
            || has_special_pseudo(d, Some(s))
            || dom.element_data(d).is_some_and(|e| e.is_html("slot"))
        {
            // A `display: contents` descendant/pseudo, `<slot>`, or `::first-line`/`::first-letter`
            // has text whose color/decoration does not come solely from its paint-box owner.
            return true;
        }
        // `patch_paint_nodes` walks every descendant block (including inline-blocks, floats,
        // abspos, and shadow subtrees), so keep descending through all non-`display: none` boxes.
        if let Some(sr) = dom.shadow_root(d) {
            stack.push(sr);
        }
        stack.extend(dom.children(d));
    }
    false
}

struct Restyle<'a> {
    top_layer: Option<TopLayerSet<'a>>,
    dom: &'a Dom,
    shadow: &'a crate::shadow_js::DocumentShadow,
    engine: &'a StyleEngine,
    styles: &'a Styles,
    base: &'a Styles,
    tree: &'a PaintableTree,
    hints: &'a RuleSet,
    vp: ViewportCtx,
    sizes: &'a HashMap<NodeId, Option<Size>>,
    focus: Option<NodeId>,
    has_carousel: bool,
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
        let element = ScopedElement::new(dom, node).with_top_layer(self.top_layer);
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
            )).flatten().filter(|s| matches!(s.box_style.content, Content::Text(_) | Content::Items(_))
                || crate::tree_build::build_images::content_image(&s.box_style).is_some());
            if generated.as_ref() != map.get(&node) {
                return Err(Fallback);
            }
        }
        let is_container = style.box_style.display != Display::None && style.box_style.is_query_container();
        if style != *old {
            if old.box_style.display == Display::None || style.box_style.display == Display::None
                || is_container || old.box_style.is_query_container()
                || old.box_style.counter_reset != style.box_style.counter_reset
                || old.box_style.counter_increment != style.box_style.counter_increment
                || old.box_style.counter_set != style.box_style.counter_set
                || old.inherited.list_style_type != style.inherited.list_style_type
                || old.inherited.quotes != style.inherited.quotes
                || (old.box_style.display != style.box_style.display
                    && (matches!(old.box_style.display, Display::Contents | Display::ListItem)
                        || matches!(style.box_style.display, Display::Contents | Display::ListItem)))
            {
                return Err(Fallback);
            }
            let paint_idx = self.tree.index_of(layout_id(node));
            let target_ok = paint_idx.is_some_and(|i| {
                let n = &self.tree.nodes[i];
                // Layout can multiply a box's painted opacity (e.g. abspos under a clamped-out
                // translucent ancestor); avoid overwriting that layout-adjusted opacity in place,
                // including when fading in from 0 (where 0 * mul == 0 hides the multiplier).
                if n.style.box_style.opacity != old.box_style.opacity
                    || (old.box_style.opacity == 0.0
                        && style.box_style.opacity > 0.0
                        && has_ancestor_line_clamp_dom(dom, self.shadow, self.styles, node))
                {
                    return false;
                }
                if matches!(n.content, PaintContent::Form(_)) {
                    self.tree.canvas_background_node != Some(i)
                        && !n.is_ib_wrapper()
                        && !n.parent.is_some_and(|p| self.tree.nodes[p].is_ib_wrapper())
                        && !in_multicol(self.tree, i)
                        && old.box_style.author_face == style.box_style.author_face
                } else {
                    valid_paint_target(self.tree, i)
                }
            });
            let focused_textarea_caret = self.focus == Some(node)
                && data.is_html("textarea")
                && old.inherited.caret_color.unwrap_or(old.inherited.color)
                    != style.inherited.caret_color.unwrap_or(style.inherited.color);
            let text_or_deco_changed = old.inherited.color != style.inherited.color
                || old.box_style.text_decoration_line != style.box_style.text_decoration_line
                || old.box_style.text_decoration_color != style.box_style.text_decoration_color
                || old.box_style.text_decoration_style != style.box_style.text_decoration_style;
            let contents_deco = text_or_deco_changed
                && has_contents_decoration_around(dom, self.shadow, self.styles, self.has_carousel, node);
            let paint_only = target_ok && !focused_textarea_caret && !contents_deco && is_paint_only_diff(old, &style)
                && (old.box_style.transform == style.box_style.transform
                    || paint_idx.is_some_and(|i| can_patch_transform_paint_only(self.tree, i, &style).is_some()))
                && !paint_idx.is_some_and(|i| near_cross_owner_arabic(self.tree, i));
            let bounds_changed = paint_only && paint_bounds_changed(old, &style);
            if !paint_only {
                self.layout_roots.push(node);
            }
            self.updates.push(NodeStyleUpdate {
                node, paint_idx, old_style: old.clone(), new_style: style.clone(), paint_only, text_or_deco_changed, bounds_changed,
            });
        }
        let style_label = data.is_html("button") && style.box_style.display != Display::None;
        if (has_children || style_label) && depth < MAX_TREE_DEPTH {
            if is_container {
                let size = self.sizes.get(&node).copied().flatten();
                ancestors.push(ContainerEntry { names: style.box_style.container_names.clone(), kind: style.box_style.container_type, size,
                    tree: self.engine.has_dynamic_container_queries().then(|| makepad_web_css::TreeCountCtx::for_element(element)) });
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

/// True when an element sits under a `display: none` ancestor.
fn under_display_none(host: &WebHost, node: NodeId) -> bool {
    host.page.dom.ancestors(node).any(|a| {
        host.styles.elements.get(&a).is_some_and(|s| s.box_style.display == Display::None)
    })
}

/// True when an element sits under a replaced ancestor whose children full restyle skips
/// (such as `<select>`), other than `<button>` / SVG.
fn under_replaced_ancestor(host: &WebHost, node: NodeId) -> bool {
    host.page.dom.ancestors(node).any(|a| {
        host.page.dom.element_data(a).is_some_and(|d| is_replaced(d) && !d.is_html("button") && d.ns != Namespace::Svg)
    })
}

/// True when an element sits under any ancestor skipped by full restyle.
fn under_unwalked_ancestor(host: &WebHost, node: NodeId) -> bool {
    under_display_none(host, node) || under_replaced_ancestor(host, node)
}

/// Restyles `roots` and their descendants against the document's engine. The
/// old style of an element under an animation is its base (un-animated) style.
pub(crate) fn recompute_subtrees(host: &mut WebHost, roots: &[NodeId]) -> SubtreeRestyleResult {
    if crate::hover_fast::focus_within_is_stale(host) {
        return SubtreeRestyleResult::FallbackFullRestyle;
    }
    if host.page.table_hints.is_none() {
        host.page.table_hints = Some(table_hints(&host.page.dom, host.page.doc));
    }
    let containers: Vec<Vec<ContainerEntry>> = roots.iter().map(|&r| container_ancestors_for(host, r)).collect();
    let host = &*host;
    let Some(hints) = host.page.table_hints.as_ref() else { return SubtreeRestyleResult::FallbackFullRestyle };
    let mut cx = Restyle {
        top_layer: host.media.top_layer_set(),
        dom: &host.page.dom, shadow: &host.shadow, engine: &host.engine, styles: &host.styles, base: &host.base_styles, tree: &host.paint_tree,
        hints, vp: host.media_ctx(), sizes: &host.styles.containers, focus: host.input.focus,
        has_carousel: !host.page.pictures.carousel.scrollers.is_empty(), visited: 0, scratch: StyleScratch::default(),
        updates: Vec::new(), layout_roots: Vec::new(),
    };
    for (&root, mut ancestors) in roots.iter().zip(containers) {
        if cx.dom.element_data(root).is_none() {
            continue;
        }
        if cx.shown(root).is_none() {
            if under_unwalked_ancestor(host, root) {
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

/// Restyles `roots` and their descendants for structural DOM tree/text/visibility edits
/// (including newly inserted elements, `display: none <-> visible` transitions, updated
/// `::before`/`::after`/`::marker` pseudos, and inline `<svg>` elements), committing the
/// updated styles and syncing touched inline `<svg>`s without restyling the rest of the
/// document. Returns `false`, leaving `host` unchanged, when only a full restyle is exact.
pub(crate) fn recompute_structural_subtrees(host: &mut WebHost, roots: &[NodeId]) -> bool {
    if !host.has_rendered_once
        || host.paint_tree.nodes.is_empty()
        || host.styles.has_named_counters_or_quotes
        || crate::hover_fast::focus_within_is_stale(host)
    {
        return false;
    }
    if host.page.table_hints.is_none() {
        host.page.table_hints = Some(table_hints(&host.page.dom, host.page.doc));
    }
    let containers: Vec<Vec<ContainerEntry>> = roots.iter().map(|&r| container_ancestors_for(host, r)).collect();
    let effects: HashSet<NodeId> = crate::anim_patch::effect_nodes(&host.animations).collect();
    // If any previously animated or base-styled element was detached OR moved under an
    // existing `display: none` ancestor, fall back to full restyle so `AnimationEngine::reconcile`
    // removes its effect cleanly.
    if host.animations.animated_nodes.iter()
        .chain(effects.iter())
        .chain(host.base_styles.elements.keys())
        .any(|&n| host.page.dom.subtree_root(n) != host.page.doc || under_unwalked_ancestor(host, n))
    {
        return false;
    }

    struct StructEntry {
        node: NodeId,
        style: ComputedStyle,
        before: Option<ComputedStyle>,
        after: Option<ComputedStyle>,
        marker: Option<ComputedStyle>,
        prune_children: bool,
    }

    fn any_shadow_descendant(dom: &Dom, root: NodeId, pred: impl Fn(NodeId) -> bool) -> bool {
        let mut stack: Vec<NodeId> = Vec::new();
        if let Some(sr) = dom.shadow_root(root) {
            stack.push(sr);
        }
        for c in dom.children(root) {
            stack.push(c);
        }
        while let Some(n) = stack.pop() {
            if pred(n) {
                return true;
            }
            if let Some(sr) = dom.shadow_root(n) {
                stack.push(sr);
            }
            for c in dom.children(n) {
                stack.push(c);
            }
        }
        false
    }

    fn prune_cached_styles_under(host: &mut WebHost, root: NodeId, include_root: bool) {
        crate::style_patch::prune_cached_styles(host, root, include_root, false);
    }

    struct StructRestyle<'a> {
        top_layer: Option<TopLayerSet<'a>>,
        dom: &'a Dom,
        engine: &'a StyleEngine,
        styles: &'a Styles,
        base: &'a Styles,
        anim_nodes: &'a HashSet<NodeId>,
        effects: &'a HashSet<NodeId>,
        hints: &'a RuleSet,
        vp: ViewportCtx,
        visited: usize,
        scratch: StyleScratch,
        entries: Vec<StructEntry>,
        touched_svgs: Vec<NodeId>,
    }

    fn is_table_display(d: Display) -> bool {
        matches!(
            d,
            Display::Table | Display::InlineTable | Display::TableRowGroup | Display::TableHeaderGroup
                | Display::TableFooterGroup | Display::TableRow | Display::TableColumnGroup
                | Display::TableColumn | Display::TableCell
        )
    }

    impl<'a> StructRestyle<'a> {
        fn visit(&mut self, node: NodeId, parent: Option<&ComputedStyle>, bloom: AncestorBloom,
            ancestors: &[ContainerEntry], depth: usize, inside_svg: bool) -> Result<(), Fallback> {
            let dom = self.dom;
            let Some(data) = dom.element_data(node) else { return Ok(()) };
            self.visited += 1;
            if self.visited > MAX_PATCH_SUBTREE_NODES || depth >= MAX_TREE_DEPTH {
                return Err(Fallback);
            }
            if data.shadow_root.is_some()
                || data.is_html("slot")
                || data.is_html("iframe")
                || data.is_html("frame")
                || data.is_html("base")
                || data.is_html("canvas")
                || data.is_html("object")
                || data.is_html("video")
                || data.is_html("audio")
                || data.is_html("body")
                || data.is_html("html")
                || dom.parent(node).and_then(|p| dom.shadow_root(p)).is_some()
            {
                return Err(Fallback);
            }
            let old = self.base.elements.get(&node).or_else(|| self.styles.elements.get(&node));
            let uses_cq = crate::tree_build::style_uses_named_counters_or_quotes;
            if self.anim_nodes.contains(&node)
                || self.base.elements.contains_key(&node)
                || self.effects.contains(&node)
                || old.is_some_and(|o| o.box_style.is_query_container() || uses_cq(o))
            {
                return Err(Fallback);
            }
            let element = ScopedElement::new(dom, node).with_top_layer(self.top_layer);
            let inline = data.attr("style").map(parse_inline_style).unwrap_or_default();
            let lh = list_hint(data);
            let hints = lh.as_ref().unwrap_or(self.hints);
            let containers = ContainerScope { ancestors };
            let style = self.engine.compute_style_scoped_cq_bloom_with_scratch(
                element, parent, &inline, self.vp, Some(hints), ShadowStyleCtx::default(), containers, Some(&bloom), &mut self.scratch,
            );
            let style_changed = old != Some(&style);
            let anim_touched = style_changed
                && (style.box_style.anim.is_some() || old.is_some_and(|o| o.box_style.anim.is_some()));
            if anim_touched
                || style.box_style.is_query_container()
                || uses_cq(&style)
                || is_table_display(style.box_style.display)
                || old.is_some_and(|o| is_table_display(o.box_style.display))
            {
                return Err(Fallback);
            }
            let marker = (style.box_style.display == Display::ListItem).then(|| {
                self.engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(
                    element, PseudoElement::Marker, &style, self.vp, ShadowStyleCtx::default(), containers, Some(&bloom), &mut self.scratch,
                )
            }).flatten();
            let has_children = style.box_style.display != Display::None && !is_replaced(data);
            let mut before = None;
            let mut after = None;
            if has_children {
                for (pseudo, slot) in [(PseudoElement::Before, &mut before), (PseudoElement::After, &mut after)] {
                    *slot = self.engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(
                        element, pseudo, &style, self.vp, ShadowStyleCtx::default(), containers, Some(&bloom), &mut self.scratch,
                    ).filter(|s| matches!(s.box_style.content, Content::Text(_) | Content::Items(_))
                        || crate::tree_build::build_images::content_image(&s.box_style).is_some());
                }
            }
            let pseudo_anim_touched = |old_p: Option<&ComputedStyle>, new_p: Option<&ComputedStyle>| {
                old_p != new_p && (old_p.is_some_and(|s| s.box_style.anim.is_some())
                    || new_p.is_some_and(|s| s.box_style.anim.is_some()))
            };
            if pseudo_anim_touched(self.styles.before.get(&node), before.as_ref())
                || pseudo_anim_touched(self.styles.after.get(&node), after.as_ref())
                || pseudo_anim_touched(self.styles.marker.get(&node), marker.as_ref())
                || self.styles.before.get(&node).is_some_and(uses_cq)
                || self.styles.after.get(&node).is_some_and(uses_cq)
                || self.styles.marker.get(&node).is_some_and(uses_cq)
                || before.as_ref().is_some_and(uses_cq)
                || after.as_ref().is_some_and(uses_cq)
                || marker.as_ref().is_some_and(uses_cq)
            {
                return Err(Fallback);
            }
            let is_outer_svg = !inside_svg && data.ns == Namespace::Svg && data.tag == "svg";
            if is_outer_svg {
                self.touched_svgs.push(node);
            }
            let is_none = style.box_style.display == Display::None;
            let style_label = data.is_html("button") && !is_none;
            let style_svg = data.ns == Namespace::Svg && !is_none;
            let walk_children = has_children || style_label || style_svg;
            let has_active_effects = !self.anim_nodes.is_empty()
                || !self.effects.is_empty()
                || !self.base.elements.is_empty();
            if !walk_children
                && has_active_effects
                && any_shadow_descendant(dom, node, |d| {
                    self.anim_nodes.contains(&d)
                        || self.effects.contains(&d)
                        || self.base.elements.contains_key(&d)
                })
            {
                return Err(Fallback);
            }
            if walk_children && depth < MAX_TREE_DEPTH {
                let child_bloom = bloom.with_element(ScopedElement::new(dom, node));
                for child in dom.children(node) {
                    self.visit(child, Some(&style), child_bloom, ancestors, depth + 1, inside_svg || is_outer_svg)?;
                }
            }
            self.entries.push(StructEntry { node, style, before, after, marker, prune_children: !walk_children });
            Ok(())
        }
    }

    let mut layout_roots: Vec<NodeId> = Vec::new();
    let mut hidden_roots_to_prune: Vec<NodeId> = Vec::new();
    let (entries, touched_svgs) = {
        let host_ref = &*host;
        let Some(hints) = host_ref.page.table_hints.as_ref() else { return false };
        let mut cx = StructRestyle {
            top_layer: host_ref.media.top_layer_set(),
            dom: &host_ref.page.dom,
            engine: &host_ref.engine,
            styles: &host_ref.styles,
            base: &host_ref.base_styles,
            anim_nodes: &host_ref.animations.animated_nodes,
            effects: &effects,
            hints,
            vp: host_ref.media_ctx(),
            visited: 0,
            scratch: StyleScratch::default(),
            entries: Vec::new(),
            touched_svgs: Vec::new(),
        };
        for (&root, ancestors) in roots.iter().zip(&containers) {
            if cx.dom.element_data(root).is_none() {
                continue;
            }
            if cx.dom.subtree_root(root) != host_ref.page.doc {
                if cx.dom.shadow_host(cx.dom.subtree_root(root)).is_some() {
                    return false;
                }
                continue;
            }
            if !effects.is_empty() && std::iter::once(root).chain(cx.dom.ancestors(root)).any(|a| effects.contains(&a)) {
                return false;
            }
            if under_display_none(host_ref, root) {
                if std::iter::once(root)
                    .chain(cx.dom.ancestors(root))
                    .any(|a| cx.dom.element_data(a).is_some_and(|d| d.ns == Namespace::Svg))
                {
                    return false;
                }
                hidden_roots_to_prune.push(root);
                continue;
            }
            if under_replaced_ancestor(host_ref, root) {
                // Mutations inside replaced controls (e.g. `<option>` text or `<optgroup>` inside
                // `<select>`) can alter the control's label and intrinsic width; take the full pass.
                return false;
            }
            let Some(parent) = cx.dom.parent(root).filter(|&p| cx.dom.element_data(p).is_some()) else {
                return false;
            };
            let Some(parent_style) = cx.base.elements.get(&parent).or_else(|| cx.styles.elements.get(&parent)) else {
                return false;
            };
            let old_display = cx.styles.elements.get(&root).map(|s| s.box_style.display);
            let bloom = AncestorBloom::from_ancestors(ScopedElement::new(cx.dom, root));
            if cx.visit(root, Some(parent_style), bloom, ancestors, 0, false).is_err() {
                return false;
            }
            let new_display = cx.entries.last().filter(|e| e.node == root).map(|e| e.style.box_style.display);
            // If `root` flipped `display: none <-> visible` (so it had or now has no paint box),
            // climb its layout root to `parent` so `parent` splices `root` in/out cleanly.
            let was_none = old_display.is_none_or(|d| d == Display::None);
            let now_none = new_display.is_none_or(|d| d == Display::None);
            if was_none && now_none {
                // `cx.visit` already queued `root` with `is_none: true`, so the loop below
                // prunes stale descendant styles while committing `root`'s updated style.
                continue;
            }
            let lr = if was_none != now_none { parent } else { root };
            if !layout_roots.contains(&lr) {
                layout_roots.push(lr);
            }
        }
        (cx.entries, cx.touched_svgs)
    };

    for hr in hidden_roots_to_prune {
        // Clear any stale cached styles on previously visible nodes (including shadow descendants)
        // moved under an existing `display: none` ancestor so `getComputedStyle` recomputes on demand.
        prune_cached_styles_under(host, hr, true);
    }
    let mut styled_nodes = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.prune_children {
            // Clear stale cached styles under skipped subtrees (`display: none` or replaced elements
            // such as `<select>`, including shadow descendants).
            prune_cached_styles_under(host, entry.node, false);
        }
        host.styles.insert_element(entry.node, entry.style);
        match entry.before {
            Some(s) => { host.styles.note_counters_or_quotes(&s); host.styles.before.insert(entry.node, s); }
            None => { host.styles.before.remove(&entry.node); }
        }
        match entry.after {
            Some(s) => { host.styles.note_counters_or_quotes(&s); host.styles.after.insert(entry.node, s); }
            None => { host.styles.after.remove(&entry.node); }
        }
        match entry.marker {
            Some(s) => { host.styles.note_counters_or_quotes(&s); host.styles.marker.insert(entry.node, s); }
            None => { host.styles.marker.remove(&entry.node); }
        }
        styled_nodes.push(entry.node);
    }
    if !styled_nodes.is_empty() {
        host.sub.devtools.frame_accum.style_dirty_count =
            host.sub.devtools.frame_accum.style_dirty_count.saturating_add(styled_nodes.len() as u32);
        host.register_background_images_for(&styled_nodes);
        crate::tree_build::carousel::request_list_style_images_for(host, &styled_nodes);
        host.sync_document_fonts_if_unloaded();
    }
    let published = host.events_out.len();
    crate::svg_embed::sync_inline_svgs_incremental(host, &touched_svgs);
    crate::page::fe_image::publish_fe_images(host, published);
    if !host.dirty.layout {
        for r in layout_roots {
            if !host.dirty.local_layout_roots.contains(&r) {
                host.dirty.local_layout_roots.push(r);
            }
        }
    }
    true
}

/// Removes cached element, pseudo-element, and container styles (and, when `prune_owners`
/// is set on DOM detachment, generated-box owner entries) for `root` (when `include_root`)
/// and all of its shadow-including descendants.
pub(crate) fn prune_cached_styles(host: &mut WebHost, root: NodeId, include_root: bool, prune_owners: bool) {
    let mut stack: Vec<NodeId> = Vec::new();
    if include_root {
        stack.push(root);
    } else {
        if let Some(sr) = host.page.dom.shadow_root(root) {
            stack.push(sr);
        }
        for c in host.page.dom.children(root) {
            stack.push(c);
        }
    }
    let mut to_remove: Vec<NodeId> = Vec::new();
    while let Some(n) = stack.pop() {
        to_remove.push(n);
        if let Some(sr) = host.page.dom.shadow_root(n) {
            stack.push(sr);
        }
        for c in host.page.dom.children(n) {
            stack.push(c);
        }
    }
    for &d in &to_remove {
        host.styles.elements.remove(&d);
        host.styles.before.remove(&d);
        host.styles.after.remove(&d);
        host.styles.marker.remove(&d);
        host.styles.containers.remove(&d);
    }
    if prune_owners && !to_remove.is_empty() {
        host.dirty.detached_owners.extend(to_remove);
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
    let mut marker_colors: Vec<(usize, makepad_web_types::Color)> = Vec::new();
    let mut overflow_parents = HashSet::new();
    let tree = &mut host.paint_tree;
    for (node_id, paint_idx, new_style, text_or_deco_changed) in patches {
        if tree.nodes[*paint_idx].style.box_style.transform != new_style.box_style.transform {
            if let Some(p) = can_patch_transform_paint_only(tree, *paint_idx, new_style) {
                overflow_parents.insert(p);
            }
        }
        patch_paint_style(&mut tree.nodes[*paint_idx], new_style);
        patch_anonymous_children(tree, *paint_idx, new_style);
        if *text_or_deco_changed {
            text_targets.insert(*paint_idx);
            collect_blocks_for_text_patch(tree, *paint_idx, &mut text_blocks);
            if tree.nodes[*paint_idx].marker.is_some() {
                let col = host.styles.marker.get(node_id).map_or(new_style.inherited.color, |ms| ms.inherited.color);
                marker_colors.push((*paint_idx, col));
            }
        }
    }
    for p in overflow_parents {
        recompute_hidden_parent_overflow_rect(tree, p);
    }
    for (idx, col) in marker_colors {
        if let Some(m) = tree.nodes[idx].marker.as_mut() {
            m.color = col;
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
/// `bounds_roots` holds the `PaintableTree` indices whose visual overflow bounds
/// changed and need an incremental `PaintIndex` refresh.
pub(crate) fn commit_paint_only_updates(
    host: &mut WebHost,
    updates: &[(NodeId, usize, ComputedStyle, bool)],
    bounds_roots: &[usize],
) {
    for (node, _, style, _) in updates {
        if let Some(base) = host.base_styles.elements.get_mut(node) {
            *base = style.clone();
        }
        host.styles.insert_element(*node, style.clone());
    }
    patch_paint_nodes(host, updates);
    if !bounds_roots.is_empty() {
        host.paint_cache.refresh_index_subtrees(&host.paint_tree, bounds_roots);
    }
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

    #[test]
    fn a_restyle_beside_a_lam_alef_of_two_owners_needs_layout() {
        use makepad_web_layout::{compute_layout, LayoutInputNode as Node, LayoutNodeId};
        let style = |display, color| {
            let mut s = ComputedStyle::default();
            s.box_style.display = display;
            Arc::make_mut(&mut s.inherited).color = color;
            s
        };
        let (black, red) = (makepad_web_types::Color::BLACK, makepad_web_types::Color::rgb(255, 0, 0));
        let mut p = style(Display::Block, black);
        Arc::make_mut(&mut p.inherited).direction = makepad_web_css::Direction::Rtl;
        // `<p><span red>ل</span>ا <i>بب</i> <s>&#x301;</s><b>x</b></p>`: the red lam and the black
        // alef stay apart; turning the lam black would let them ligate.
        let root = Node::element(1, "p", p, vec![Node::element(2, "span", style(Display::Inline, red), vec![Node::text(3, "\u{644}")]),
            Node::text(4, "\u{627} "), Node::element(5, "i", style(Display::Inline, black), vec![Node::text(6, "\u{628}\u{628}")]),
            Node::text(7, " "), Node::element(8, "b", style(Display::Inline, black), vec![Node::text(9, "x")])]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        let at = |id| tree.index_of(LayoutNodeId(id)).unwrap();
        assert!(near_cross_owner_arabic(&tree, at(2)), "the red lam's box");
        assert!(near_cross_owner_arabic(&tree, at(1)), "the paragraph around both runs");
        assert!(!near_cross_owner_arabic(&tree, at(5)), "an Arabic word that meets other owners only across spaces");
        assert!(!near_cross_owner_arabic(&tree, at(8)), "Latin text");
        // A mark of another owner between a lam and an alef of one owner: restyling the mark's box
        // decides whether the pair ligates.
        let root = Node::element(1, "p", style(Display::Block, black), vec![Node::text(2, "\u{644}"),
            Node::element(3, "span", style(Display::Inline, red), vec![Node::text(4, "\u{301}")]), Node::text(5, "\u{627}")]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        assert!(near_cross_owner_arabic(&tree, tree.index_of(LayoutNodeId(3)).unwrap()), "the mark's box");
        // An empty box between a lam and an alef of one owner: its edges decide the pair too.
        let root = Node::element(1, "p", style(Display::Block, black), vec![Node::text(2, "\u{644}"),
            Node::element(3, "span", style(Display::Inline, black), vec![]), Node::text(4, "\u{627}"), Node::text(5, " x")]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        let empty = tree.index_of(LayoutNodeId(3)).unwrap();
        assert!(tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
            .any(|i| matches!(i, LineItem::InlineBox { node, .. } if *node == empty)), "the empty box is on the line");
        assert!(near_cross_owner_arabic(&tree, empty), "the empty box between them");
    }

    #[test]
    fn a_restyle_across_a_soft_wrap_between_a_lam_and_an_alef_needs_layout() {
        use makepad_web_layout::{compute_layout, LayoutInputNode as Node, LayoutNodeId};
        let style = |display, color| {
            let mut s = ComputedStyle::default();
            s.box_style.display = display;
            Arc::make_mut(&mut s.inherited).color = color;
            s
        };
        let (black, red) = (makepad_web_types::Color::BLACK, makepad_web_types::Color::rgb(255, 0, 0));
        // `<p dir=rtl style="width:1px; overflow-wrap:anywhere"><span red>ل</span>ا<b>x</b></p>`: each
        // letter on a line of its own; turning the lam black lets the pair ligate onto one line.
        let mut p = style(Display::Block, black);
        p.box_style.width = makepad_web_css::LengthOrAuto::px(1.0);
        let inh = Arc::make_mut(&mut p.inherited);
        (inh.direction, inh.overflow_wrap) = (makepad_web_css::Direction::Rtl, makepad_web_css::OverflowWrap::Anywhere);
        let root = Node::element(1, "p", p, vec![Node::element(2, "span", style(Display::Inline, red), vec![Node::text(3, "\u{644}")]),
            Node::text(4, "\u{627}"), Node::element(5, "b", style(Display::Inline, black), vec![Node::text(6, "x")])]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        let p = tree.index_of(LayoutNodeId(1)).unwrap();
        assert_eq!(tree.nodes[p].lines.len(), 3, "one letter per line");
        assert!(near_cross_owner_arabic(&tree, tree.index_of(LayoutNodeId(2)).unwrap()), "the red lam's box, across the wrap");
        assert!(!near_cross_owner_arabic(&tree, tree.index_of(LayoutNodeId(5)).unwrap()), "the Latin box after the alef");

        // `<p dir=rtl style="width:1px"><span red>ل&shy;</span>ا</p>`: the break shows a hyphen
        // after the lam, at the first line's logical end; the scan reads past it to the lam.
        let mut p = style(Display::Block, black);
        p.box_style.width = makepad_web_css::LengthOrAuto::px(1.0);
        Arc::make_mut(&mut p.inherited).direction = makepad_web_css::Direction::Rtl;
        let root = Node::element(1, "p", p, vec![Node::element(2, "span", style(Display::Inline, red), vec![Node::text(3, "\u{644}\u{AD}")]),
            Node::text(4, "\u{627}")]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        let lines = &tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()].lines;
        let hyphen = |l: &makepad_web_layout::LineBox| l.items.iter().any(|i| matches!(i, LineItem::Text(t) if t.text == "\u{2010}" || t.text == "-"));
        assert!(lines.len() == 2 && hyphen(&lines[0]), "the lam and a hyphen, then the alef");
        assert!(near_cross_owner_arabic(&tree, tree.index_of(LayoutNodeId(2)).unwrap()), "the red lam's box, past the hyphen");
    }
}
