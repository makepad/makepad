#![forbid(unsafe_code)]

//! Headless CSS layout for the MakepadOS web browser.
//!
//! [`compute_layout`] takes a styled tree ([`LayoutInputNode`]) and a
//! viewport and returns a [`PaintableTree`]: every box with its border,
//! padding and content rectangles in document coordinates, its line boxes
//! and its scrollable overflow. Text is measured through the caller's
//! `TextMeasurer`, so the crate has no font, platform or GPU dependency.
//!
//! Block, inline, flex, grid and table formatting produce document-space
//! geometry. Scrolling, sticky offsets and transforms are resolved at paint time.

mod align_util;
mod bfc;
mod bfc_intrinsic;
mod bfc_floats;
mod bfc_wm;
mod bidi;
mod bidi_line;
mod sizing;
mod sizing_l4;
mod margin_trim;
mod measure_cache;
mod multicol;
mod multicol_frag;
mod multicol_balance;
mod multicol_abspos;
#[cfg(test)]
mod multicol_tests;
mod floats;
mod inline_segs;
mod inline_segs_measure;
mod inline_intrinsic;
mod box_tree;
mod box_tree_anon;
mod fieldset;
mod run_in;
mod first_letter;
mod flex;
mod flex_align;
mod grid;
mod grid_place;
mod grid_size;
mod grid_subgrid;
mod grid_wm;
mod table;
mod table_borders;
mod ifc;
mod ifc_line;
mod ifc_balance;
mod ifc_wrap;
mod line_break;
mod line_clamp;
mod line_clamp_prune;
mod line_ellipsis;
mod text_hang;
mod text_transform;
mod input;
mod paintable;
mod positioned;
pub mod profile;
mod sticky;
mod font_cache;
mod writing_flex_pos;

pub use bfc::style_establishes_bfc;
pub use input::{LayoutInputNode, LayoutNodeId, MarkerInput, NaturalDims, TableSpan};
pub use paintable::{CollapsedSeg, LineBox, LineItem, PaintContent, PaintNode, PaintableTree, TextFragment};
pub use profile::{LayoutContextKind, LayoutProfile, SlowLayoutElement};
pub use sticky::{clamp_sticky_offset, StickyClamp, StickyInsets, StickyScrollDep};

use makepad_web_types::{Point, Size, TextMeasurer};

/// Lays out the tree under `root` for a viewport of the given size.
///
/// Cost: one pass over the tree for block and inline content. A flex item
/// is laid out once more when it is stretched to a cross size its container
/// only learns from its items, and a column flex item once to measure its
/// content height.
pub fn compute_layout(
    root: &LayoutInputNode,
    viewport: Size,
    measurer: &mut dyn TextMeasurer,
) -> PaintableTree {
    layout_pass(root, viewport, measurer, None)
}

/// `compute_layout`, also timing the pass into `profile` when it is given: box-tree
/// construction, flattening, and the own time and box count of each formatting context, with
/// the slowest elements (see [`profile`]). With `None` this is `compute_layout`: no clock is
/// read. Profiling adds two clock reads and one stack push per box laid out.
pub fn compute_layout_profiled(
    root: &LayoutInputNode,
    viewport: Size,
    measurer: &mut dyn TextMeasurer,
    profile: Option<&mut LayoutProfile>,
) -> PaintableTree {
    let Some(profile) = profile else {
        return layout_pass(root, viewport, measurer, None);
    };
    let pass = profile::ProfiledPass::begin();
    let mut phases = [0u32; 2];
    let tree = layout_pass(root, viewport, measurer, Some(&mut phases));
    *profile = pass.finish();
    [profile.box_tree_us, profile.flatten_us] = phases;
    tree
}

/// One layout. `phases` takes the box-tree and flatten times of a profiled pass.
fn layout_pass(
    root: &LayoutInputNode,
    viewport: Size,
    measurer: &mut dyn TextMeasurer,
    mut phases: Option<&mut [u32; 2]>,
) -> PaintableTree {
    let started = phases.is_some().then(std::time::Instant::now);
    let root_box = box_tree::build_box_tree(root);
    if let (Some(phases), Some(started)) = (phases.as_deref_mut(), started) {
        phases[0] = profile::micros(started);
    }
    let Some(root_box) = root_box else {
        let mut tree = PaintableTree::empty(viewport);
        if let LayoutInputNode::Element { style, .. } = root {
            let color = style.box_style.background_color;
            if color.a > 0 {
                tree.canvas_background = color;
            }
        }
        return tree;
    };
    let mut ctx = bfc::Ctx { measurer, viewport, clamp: Default::default(), fonts: Default::default() };
    let mut frag = if root_box.is_out_of_flow() {
        let rtl = root_box.style.inherited.direction == makepad_web_css::Direction::Rtl;
        positioned::layout_abspos(&mut ctx, &root_box, viewport, rtl, Point::ZERO, None, false)
    } else if root_box.is_float() {
        let constraint = bfc::Constraint {
            cb_width: viewport.width,
            cb_height: Some(viewport.height),
            width: bfc::WidthMode::FitContent,
            forced_height: None,
            independent: true,
        };
        let mut f = bfc::layout_box(&mut ctx, &root_box, &constraint);
        let x = if root_box.style.box_style.float == makepad_web_css::Float::Right {
            viewport.width - f.size.width - f.margin.right
        } else {
            f.margin.left
        };
        f.pos = Point::new(x, f.margin.top);
        f
    } else {
        let constraint = bfc::Constraint {
            cb_width: viewport.width,
            cb_height: Some(viewport.height),
            width: bfc::WidthMode::Stretch,
            forced_height: None,
            independent: true,
        };
        let mut f = bfc::layout_box(&mut ctx, &root_box, &constraint);
        place_on_icb_block_start(&mut f, &root_box.style, viewport);
        f.pos = Point::new(f.margin.left, f.margin.top);
        f
    };
    positioned::finish_positioned(&mut ctx, &mut frag);
    let started = phases.is_some().then(std::time::Instant::now);
    let mut tree = paintable::flatten(frag, viewport, std::mem::take(&mut ctx.fonts).into_table());
    if let (Some(phases), Some(started)) = (phases, started) {
        phases[1] = profile::micros(started);
    }

    // The canvas takes the root's background (a colour or an image), or else the body's.
    let root_bg = tree.nodes.first().map(|n| (n.style.box_style.background_color, n.style.box_style.has_background_image()));
    if let Some((color, _image)) = root_bg.filter(|(c, i)| c.a > 0 || *i) {
        tree.canvas_background = color;
        tree.canvas_background_node = Some(0);
    } else if let Some((bid, bstyle)) = propagating_body_style(root) {
        let color = bstyle.box_style.background_color;
        let image = bstyle.box_style.has_background_image();
        if color.a > 0 || image {
            tree.canvas_background = color;
            tree.canvas_background_node = tree.index_of(bid);
        }
    }
    tree
}

/// The ICB inherits the root writing mode. In a right-to-left block flow its
/// right margin edge stays on the viewport, including when the root overflows.
fn place_on_icb_block_start(f: &mut paintable::Frag<'_>, style: &makepad_web_css::ComputedStyle, viewport: Size) {
    if style.inherited.writing_mode().is_block_rtl() {
        // Use the same percentage basis as the root constraint. An auto block margin is zero.
        f.margin.right = style.box_style.margin.right.resolve(viewport.width).unwrap_or(0.0);
        f.margin.left = viewport.width - f.size.width - f.margin.right;
    }
}

/// The first body child is the only candidate for canvas/viewport propagation.
fn propagating_body_style(root: &LayoutInputNode) -> Option<(LayoutNodeId, &makepad_web_css::ComputedStyle)> {
    use makepad_web_css::{BoxStyle, Display};
    let eligible = |s: &BoxStyle| !s.has_paint_containment() && !s.has_layout_containment();
    let LayoutInputNode::Element { tag, style, children, .. } = root else { return None };
    if !tag.eq_ignore_ascii_case("html") || !eligible(&style.box_style) { return None }
    let body = children.iter().find(|c| matches!(c, LayoutInputNode::Element { tag, .. } if tag.eq_ignore_ascii_case("body")))?;
    let LayoutInputNode::Element { id, style, .. } = body else { return None };
    (!matches!(style.box_style.display, Display::None | Display::Contents) && eligible(&style.box_style)).then_some((*id, style))
}

/// CSS Overflow 3 §3.2: if the root `html` has `overflow: visible` on both axes
/// (and is not `display: none` or a containment root), overflow on its first
/// `body` child element propagates to the viewport (when that `body` generates
/// a box) and `body`'s used overflow becomes `visible`.
pub(crate) fn propagated_body(root: &LayoutInputNode) -> Option<LayoutNodeId> {
    use makepad_web_css::{ContainerType, Display, Overflow};
    let LayoutInputNode::Element { style, .. } = root else { return None };
    let bs = &style.box_style;
    if bs.display == Display::None || bs.overflow_x != Overflow::Visible || bs.overflow_y != Overflow::Visible
        || bs.container_type != ContainerType::Normal { return None }
    let (id, body) = propagating_body_style(root)?;
    let bs = &body.box_style;
    (bs.container_type == ContainerType::Normal && (bs.overflow_x != Overflow::Visible || bs.overflow_y != Overflow::Visible))
        .then_some(id)
}
