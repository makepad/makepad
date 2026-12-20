#![forbid(unsafe_code)]
//! The transform changes a paint-only patch may apply in place: which `transform`, `translate`,
//! `rotate`, `scale` and `transform-origin` changes keep overflow and containing blocks exact,
//! including changes that restack a block.
//!
//! Layout folds a transformed box's coverage into its parent's overflow and from there into
//! every ancestor's (`paintable_emit`). A coverage that stays inside the parent's content box
//! (its padding box for an out-of-flow box) before and after the change moves none of it: the
//! parent's padding box always counts, travels with that coverage through every ancestor's
//! transform and clip, and so bounds whatever the coverage adds. Otherwise the parent and each
//! ancestor whose overflow that moves fold theirs anew from their children
//! ([`PaintableTree::refold_overflow`]), as layout does, up to the first one that keeps it
//! and passes no changed shape to a transform or clip.
//!
//! Cost: O(1) per patched box plus a walk over its ancestors (line clamps) and its siblings;
//! a transform that comes or goes, or leaves its parent's box, may also ask about its
//! element's subtree. Each ancestor folds once, at O(children) plus the subtrees of children
//! whose transforms or clips need the precise geometry of nested transforms.

pub(crate) use crate::tree_build::transform_props_differ;
use makepad_web_css::{forms_stacking_context, BoxStyle, ComputedStyle, Display, Float, Position};
use makepad_web_layout::{PaintContent, PaintableTree};
use makepad_web_types::{Point, Rect};
use std::collections::BTreeMap;
use std::sync::Arc;

/// How a transform patch keeps the laid-out overflow exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransformOverflow {
    /// The box's coverage stays inside its parent's box: no overflow changes.
    Contained,
    /// The overflow of this parent, and of each ancestor that moves with it, folds anew
    /// ([`refold_overflow_up`]) once the transform is in place.
    Refold(usize),
}

/// Copies the transform properties of `src` into `dst`.
pub(crate) fn copy_transform_props(dst: &mut BoxStyle, src: &BoxStyle) {
    let (f, g) = (dst.fx_mut(), &*src.fx);
    f.transform = g.transform.clone();
    f.translate = g.translate.clone();
    (f.rotate, f.scale) = (g.rotate, g.scale);
    f.transform_origin = g.transform_origin.clone();
}

/// Whether gaining or losing a transform also changes the box's paint group.
pub(crate) fn transform_restacks(tree: &PaintableTree, idx: usize, new: &ComputedStyle) -> bool {
    let n = &tree.nodes[idx];
    if Arc::ptr_eq(&n.style.box_style.fx, &new.box_style.fx) || n.style.has_transform() == new.has_transform() {
        return false;
    }
    let flex_or_grid = n.parent.is_some_and(|p| matches!(tree.nodes[p].style.box_style.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid));
    forms_stacking_context(&n.style, false, flex_or_grid) != forms_stacking_context(new, false, flex_or_grid)
}

/// Whether paint box `idx` can take `new`'s transform properties in place of its laid-out ones,
/// and how its overflow stays exact; `None` when only layout is exact.
///
/// Asked only about a transform that comes or goes: `out_of_flow_below` says whether an
/// absolutely positioned or fixed box sits under the box's element (when the transform would
/// make or unmake their containing block), and `keeps_transform` whether a transformed sibling
/// keeps its transform through the same patch.
pub(crate) fn transform_patch(
    tree: &PaintableTree,
    idx: usize,
    new: &ComputedStyle,
    out_of_flow_below: impl FnOnce() -> bool,
    keeps_transform: impl Fn(usize) -> bool,
) -> Option<TransformOverflow> {
    let node = &tree.nodes[idx];
    let (a, b) = (&node.style.box_style, &new.box_style);
    if !a.has_transform() && !b.has_transform() {
        return Some(TransformOverflow::Contained);
    }
    let p = node.parent?;
    let parent = &tree.nodes[p];
    let pb = &parent.style.box_style;
    if node.content == PaintContent::Inline || a.transform_style_preserve_3d() || b.transform_style_preserve_3d()
        || pb.has_perspective() || pb.transform_style_preserve_3d()
        || (a.has_transform() && tree.node_transform(idx).is_none())
        || (b.has_transform() && b.transform_matrix(node.border_box).is_none())
        || std::iter::successors(Some(p), |&i| tree.nodes[i].parent).any(|i| {
            let s = &tree.nodes[i].style.box_style;
            s.misc.line_clamp.is_some() || s.misc.std_line_clamp.is_some()
        })
    {
        return None;
    }
    let comes_or_goes = a.has_transform() != b.has_transform();
    if comes_or_goes {
        // A static style change can restack an in-flow block. Its descendants
        // must keep their containing blocks. Gaining or losing the last
        // transformed child also toggles the flow-height term in each
        // ancestor's overflow, up to a scroll or transform boundary.
        if !node.style.is_out_of_flow() && a.anim.is_none() && b.anim.is_none()
            && matches!(a.display, Display::Block | Display::FlowRoot | Display::Flex | Display::Grid)
            && node.content == PaintContent::Box && node.fragment_count <= 1 && node.inline_parent_id.is_none()
        {
            if out_of_flow_below() || pb.is_scroll_container() { return None; }
            for i in std::iter::successors(Some(p), |&k| tree.nodes[k].parent) {
                if !crate::relayout_local::overlay::ends_with_its_flow(tree, i) { return None; }
                if tree.nodes[i].style.box_style.is_scroll_container() || tree.node_transform(i).is_some() { break; }
            }
            return transform_overflow(tree, idx, new);
        }
        // An absolute leaf can gain or lose its own paint group in place. It has
        // no flow contribution or descendants to reattach to that group.
        let restacks = transform_restacks(tree, idx, new);
        if restacks && (a.position != Position::Absolute || a.display != Display::Block
            || node.content != PaintContent::Box || node.fragment_count > 1 || node.inline_parent_id.is_some()
            || !node.children.is_empty() || !node.lines.is_empty())
        {
            return None;
        }
        if (restacks || a.establishes_abs_cb() != b.establishes_abs_cb()) && out_of_flow_below() {
            return None;
        }
        // Layout counts a parent's flow height only while none of its children is transformed, and a
        // scroll container's in-flow child joins its overflow with its margins only untransformed.
        let other_transformed = parent.children.iter()
            .any(|&c| c != idx && !tree.is_viewport_fixed(c) && tree.node_transform(c).is_some() && keeps_transform(c));
        if !other_transformed || pb.is_scroll_container() {
            return None;
        }
    }
    match transform_overflow(tree, idx, new)? {
        TransformOverflow::Refold(_) if comes_or_goes => None,
        mode => Some(mode),
    }
}

/// How paint box `idx`'s overflow stays exact under `new`'s transform, for a patch
/// [`transform_patch`] allows: unchanged while its coverage stays inside its parent's box,
/// else folded anew from its parent up; `None` for an in-flow float, whose coverage layout
/// widens by its margins. O(1).
pub(crate) fn transform_overflow(tree: &PaintableTree, idx: usize, new: &ComputedStyle) -> Option<TransformOverflow> {
    let node = &tree.nodes[idx];
    if (!node.style.box_style.has_transform() && !new.box_style.has_transform()) || tree.is_viewport_fixed(idx) {
        return Some(TransformOverflow::Contained);
    }
    let p = node.parent?;
    let parent = &tree.nodes[p];
    let in_flow_float = !new.is_out_of_flow() && new.box_style.float != Float::None;
    let bound = if new.is_out_of_flow() { parent.padding_box } else { parent.content_box };
    let inside = |m: Option<[f32; 6]>| contains(bound, tree.coverage_under(idx, m));
    if in_flow_float {
        None
    } else if inside(tree.node_transform(idx)) && inside(new.box_style.transform_matrix(node.border_box)) {
        Some(TransformOverflow::Contained)
    } else {
        Some(TransformOverflow::Refold(p))
    }
}

pub(crate) fn contains(bound: Rect, r: Rect) -> bool {
    r.x >= bound.x && r.y >= bound.y && r.right() <= bound.right() && r.bottom() <= bound.bottom()
}

/// True when an ancestor from `a` up takes the transformed coverage that `a` holds as exact
/// shapes rather than as its bounds: under its own transform, or under a clip window wider
/// than its border box (where what a clip keeps of a shape is not the clip of its bounds).
/// A scroll container or a viewport-fixed box hands none of it on.
pub(crate) fn consumed_above(tree: &PaintableTree, mut a: usize) -> bool {
    loop {
        let n = &tree.nodes[a];
        if n.style.box_style.is_scroll_container() || tree.is_viewport_fixed(a) {
            return false;
        }
        let Some(up) = n.parent else { return false };
        let (clip_x, clip_y) = n.style.box_style.clip_axes();
        if tree.node_transform(a).is_some() || ((clip_x || clip_y) && !tree.clips_within_border_box(a)) {
            return true;
        }
        a = up;
    }
}

/// Folds anew, once every patch of a batch is in place, the overflow of the parent `b` of each
/// [`TransformOverflow::Refold`] patch and of each affected ancestor. Each box folds once,
/// after its children. Returns the slots whose overflow moved, or `None` when layout alone has
/// the inputs, a moving box is scrolled (layout clamps its offset
/// and queues scroll events), or a moving scroll container holds a sticky box in its overflow.
pub(crate) fn refold_overflow_up(tree: &mut PaintableTree, mut refolds: Vec<usize>) -> Option<Vec<usize>> {
    // The boxes to fold, deepest first, each with whether a child of it hands on a patched
    // box's transformed coverage.
    let mut pending = BTreeMap::new();
    for b in refolds.drain(..) {
        pending.insert(b, true);
    }
    while let Some((b, carried)) = pending.pop_last() {
        let overflow = tree.refold_overflow(b, carried)?;
        let node = &tree.nodes[b];
        if overflow == node.overflow_rect {
            // Equal bounds can still describe different shapes under a further rotation.
            if carried && consumed_above(tree, b) {
                pending.insert(node.parent?, true);
            }
            continue;
        }
        let scroll = node.style.box_style.is_scroll_container();
        let sticky_cb = |c: usize| {
            let n = &tree.nodes[c];
            n.style.box_style.position == Position::Sticky || n.id.is_none() || n.is_ib_wrapper()
        };
        if node.scroll_offset != Point::ZERO || (scroll && node.children.iter().any(|&c| sticky_cb(c))) {
            return None;
        }
        // A positioned child contributes no flow margins. While its old and new ink
        // fit in the parent's padding box, the parent already covers every point.
        let contained = node.style.is_out_of_flow() && tree.node_transform(b).is_none()
            && node.parent.is_some_and(|p| {
                let area = tree.nodes[p].padding_box;
                contains(area, node.border_box) && contains(area, node.overflow_rect) && contains(area, overflow)
            });
        tree.nodes[b].overflow_rect = overflow;
        refolds.push(b);
        if b == 0 || contained || (scroll && tree.clips_within_border_box(b)) || tree.is_viewport_fixed(b) {
            continue;
        }
        *pending.entry(tree.nodes[b].parent?).or_insert(false) |= carried && !scroll;
    }
    Some(refolds)
}
