#![forbid(unsafe_code)]

//! Stacking predicates and document paint order (CSS 2.1 Appendix E, Flexbox 1 §5.4):
//! which boxes form stacking contexts or are hoisted into one, their z-order keys, and
//! the `order`-modified document order that breaks z-index ties.

use makepad_web_css::{forms_stacking_context, Display, Position};
use makepad_web_layout::{PaintContent, PaintableTree};
use makepad_web_types::Rect;

/// Indices are into `PaintableTree::nodes`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Op {
    /// Everything but fixed boxes moves with the viewport's scroll offset.
    PushRootScroll,
    /// A fixed box: the viewport's scroll offset is undone.
    PushFixed,
    PushSticky(usize),
    /// Box `i`'s transform, or its plane in a 3D rendering context.
    PushTransform(usize),
    /// A 3D rendering context: the planes up to the matching `Pop` are depth-sorted together.
    PushScene3D,
    /// Clip to the padding box of a box that clips its overflow.
    PushClip(usize),
    /// Block-end-only content-edge clip for floats inside a `line-clamp` container (CSS Overflow 4 §5).
    PushLineClampFloatClip(usize),
    /// Move by the scroll offset of a box.
    PushScroll(usize),
    PushOpacity(usize),
    PushFilter(usize),
    /// Filter for an inline box, using the union of its fragments as filter bounds.
    PushInlineFilter { node: usize, bounds: Rect },
    PushClipPath(usize),
    /// Clip path for an inline box, resolved against `rect`.
    PushInlineClipPath { node: usize, rect: Rect },
    /// The mask of a box: its content up to the matching `Pop` is the masked group.
    PushMask(usize),
    /// A sliced mask for one fragment of a multi-line inline box (`box-decoration-break: slice`).
    PushInlineMask { node: usize, origin_box: Rect, clip_box: Rect },
    /// Adds another fragment's slice to the mask the `PushInlineMask` right before opened: the
    /// mask then covers content in every fragment it names (one mask over a whole group).
    ExtendInlineMask { node: usize, origin_box: Rect, clip_box: Rect },
    /// The compositing group of a box that blends with what is under it.
    PushBlend(usize),
    /// The isolated group of a stacking context that holds a blending box or backdrop root.
    PushIsolate,
    /// Marks the enclosing backdrop layer before a box with `backdrop-filter` opens its own effect layers.
    PushBackdropHost,
    /// Ends the innermost open `Push*`.
    Pop,
    /// Background, shadows and borders of a box.
    Decor(usize),
    TableEdges(usize),
    Scrollbars(usize),
    Outline { node: usize, rect: Rect },
    /// Background and borders of one line fragment of an inline box.
    InlineDecor { block: usize, line: usize, item: usize },
    Text { block: usize, line: usize, item: usize },
    Marker(usize),
    /// The content of a replaced box or form control.
    Content(usize),
}

/// Which sticky boxes get an [`Op::PushSticky`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StickyOps {
    /// Those displaced now.
    Displaced,
    /// Every one, at rest too: a scroll between two paints moves the box by its op.
    All,
}

pub(crate) fn is_viewport_fixed(tree: &PaintableTree, i: usize) -> bool {
    tree.is_viewport_fixed(i)
}

pub(crate) fn is_flex_or_grid(d: Display) -> bool {
    matches!(d, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
}

/// True when an inline box (`<span>`) carries graphical effects that require wrapping its fragments.
pub(crate) fn has_inline_effects(bs: &makepad_web_css::BoxStyle) -> bool {
    bs.fx.opacity < 1.0
        || bs.mask().is_some()
        || bs.fx.mix_blend_mode != makepad_web_types::BlendMode::Normal
        || bs.fx.clip_path != makepad_web_css::ClipPath::None
        || bs.legacy_clip().is_some()
        || !bs.fx.filter.is_empty()
        || crate::software::svg_defs_bridge::forms_context(bs)
}

/// Filter Effects 2 §3.1: properties that establish a Backdrop Root.
pub(crate) fn creates_backdrop_root(bs: &makepad_web_css::BoxStyle) -> bool {
    bs.fx.opacity < 1.0
        || !bs.fx.filter.is_empty()
        || crate::software::svg_defs_bridge::has_backdrop_filter(bs)
        || bs.fx.mix_blend_mode != makepad_web_types::BlendMode::Normal
        || crate::software::svg_defs_bridge::has_clip(bs)
        || crate::software::svg_defs_bridge::svg_filter(bs).is_some()
        || bs.mask().is_some()
        || bs.will_change_any(&["opacity", "filter", "backdrop-filter", "mix-blend-mode", "clip-path", "mask", "mask-image"])
}

pub(crate) fn is_context(tree: &PaintableTree, i: usize) -> bool {
    let n = &tree.nodes[i];
    let flex_or_grid = n.parent.is_some_and(|p| is_flex_or_grid(tree.nodes[p].style.box_style.display));
    let inline = n.content == PaintContent::Inline;
    i == 0 || forms_stacking_context(&n.style, inline, flex_or_grid) || (!inline && crate::software::svg_defs_bridge::forms_context(&n.style.box_style))
        || (!inline && (n.style.box_style.has_paint_containment() || crate::software::transform_3d::forms_context(tree, i)))
}

/// Whether an inline box paints at its own z-level (CSS 2.1 Appendix E): a sticky one, or a
/// relatively positioned one with a `z-index`, or one requesting a stacking context.
fn inline_has_z_level(bs: &makepad_web_css::BoxStyle) -> bool {
    bs.position == Position::Sticky || (bs.position == Position::Relative && bs.pos.z_index.is_some())
        || bs.will_change_inline_context()
}

pub(crate) fn is_hoisted_inline(tree: &PaintableTree, i: usize) -> bool {
    let n = &tree.nodes[i];
    n.content == PaintContent::Inline && inline_has_z_level(&n.style.box_style)
}

pub(crate) fn is_hoisted(tree: &PaintableTree, i: usize) -> bool {
    let n = &tree.nodes[i];
    if n.content == PaintContent::Inline {
        return inline_has_z_level(&n.style.box_style);
    }
    n.style.box_style.position != Position::Static || is_context(tree, i)
}

/// Whether box `i` renders in the top layer (CSS Position 4 §4): its used `overlay` is `auto`.
pub(crate) fn in_top_layer(tree: &PaintableTree, i: usize) -> bool {
    tree.nodes[i].style.box_style.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::Overlay)) == Some("auto")
}

/// The key a stacking context orders its hoisted boxes by before document order: their z-index
/// level, and the top layer above every level. Layout hoists top-layer boxes into the root, and
/// tree order stands in for top-layer order, which puts each `::backdrop` right below its box.
pub(crate) fn stack_key(tree: &PaintableTree, i: usize) -> (bool, i32) {
    (in_top_layer(tree, i), z_of(tree, i))
}

pub(crate) fn z_of(tree: &PaintableTree, i: usize) -> i32 {
    let n = &tree.nodes[i];
    // A top-layer box takes no z-index level: it is above all of them.
    if in_top_layer(tree, i) {
        return 0;
    }
    if is_hoisted_inline(tree, i) && n.style.box_style.position != Position::Static {
        return n.style.box_style.pos.z_index.unwrap_or(0);
    }
    let z_applies = n.style.box_style.position != Position::Static
        || n.parent.is_some_and(|p| is_flex_or_grid(tree.nodes[p].style.box_style.display));
    if z_applies && is_context(tree, i) {
        n.style.box_style.pos.z_index.unwrap_or(0)
    } else {
        0
    }
}

/// The rendered legend of a `<fieldset>` that clips its contents: it lies in the border,
/// outside the fieldset's own overflow clip (HTML §15.5.4), so it is taken before that clip.
pub(crate) fn unclipped_legend(tree: &PaintableTree, i: usize) -> Option<usize> {
    let n = &tree.nodes[i];
    let legend = *n.children.first()?;
    (n.fieldset_legend().is_some() && crate::painter_box::clips_contents(&n.style.box_style) && !is_hoisted(tree, legend))
        .then_some(legend)
}

pub(crate) fn is_float(tree: &PaintableTree, i: usize) -> bool {
    let n = &tree.nodes[i];
    n.style.box_style.float != makepad_web_css::Float::None && !n.style.is_out_of_flow()
        && n.parent.is_some_and(|p| !is_flex_or_grid(tree.nodes[p].style.box_style.display))
}

pub(crate) fn line_clamp_float_owner(tree: &PaintableTree, i: usize) -> Option<usize> {
    if !is_float(tree, i) {
        return None;
    }
    let mut cur = tree.nodes[i].parent;
    while let Some(a) = cur {
        let n = &tree.nodes[a];
        let bs = &n.style.box_style;
        if bs.standard_clamp().is_some() {
            return Some(a);
        }
        let continues_bfc = bs.float == makepad_web_css::Float::None
            && !n.style.is_out_of_flow()
            && matches!(bs.display, Display::Block | Display::ListItem)
            && !bs.is_scroll_container()
            && !bs.is_size_container()
            && bs.clamp_lines().is_none();
        if !continues_bfc {
            return None;
        }
        cur = n.parent;
    }
    None
}

fn collect_subtree(tree: &PaintableTree, i: usize, out: &mut Vec<usize>) {
    out.push(i);
    for &c in &tree.nodes[i].children {
        collect_subtree(tree, c, out);
    }
}

/// Computes `order`-modified document paint order for every node while preserving exact
/// `tree_order` everywhere outside reordered flex/grid item subtrees.
pub(crate) fn compute_paint_order(tree: &PaintableTree) -> Vec<u32> {
    let mut order: Vec<u32> = tree.nodes.iter().map(|n| n.tree_order).collect();
    // Bottom-up (children follow parents in `tree.nodes`) so nested flex/grid containers
    // reorder their inner item slots before an outer container permutes the whole item.
    for i in (0..tree.nodes.len()).rev() {
        if !is_flex_or_grid(tree.nodes[i].style.box_style.display)
            || !tree.nodes[i].children.iter().any(|&c| tree.nodes[c].style.box_style.pos.order != 0)
        {
            continue;
        }
        let mut items: Vec<usize> = tree.nodes[i]
            .children
            .iter()
            .copied()
            .filter(|&c| tree.nodes[c].content != PaintContent::Inline && !tree.nodes[c].style.is_out_of_flow())
            .collect();
        if items.len() < 2 || items.iter().all(|&c| tree.nodes[c].style.box_style.pos.order == 0) {
            continue;
        }
        let mut groups: Vec<(usize, Vec<usize>)> = items
            .drain(..)
            .map(|c| {
                let mut sub = Vec::new();
                collect_subtree(tree, c, &mut sub);
                sub.sort_by_key(|&n| order[n]);
                (c, sub)
            })
            .collect();
        let mut slots: Vec<u32> = groups.iter().flat_map(|(_, sub)| sub.iter().map(|&n| order[n])).collect();
        slots.sort_unstable();
        groups.sort_by_key(|&(c, _)| (tree.nodes[c].style.box_style.pos.order, order[c]));
        let mut s = slots.into_iter();
        for (_, sub) in groups {
            for n in sub {
                if let Some(slot) = s.next() {
                    order[n] = slot;
                }
            }
        }
    }
    order
}
