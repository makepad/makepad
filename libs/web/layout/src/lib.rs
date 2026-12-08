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

mod bfc;
mod sizing;
mod floats;
mod inline_segs;
mod box_tree;
mod first_letter;
mod flex;
mod grid;
mod grid_place;
mod table;
mod table_borders;
mod ifc;
mod ifc_balance;
mod line_break;
mod line_clamp;
mod input;
mod paintable;
mod positioned;

pub use input::{LayoutInputNode, LayoutNodeId, MarkerInput, TableSpan};
pub use paintable::{CollapsedSeg, LineBox, LineItem, PaintContent, PaintNode, PaintableTree, TextFragment};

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
    let Some(root_box) = box_tree::build_box_tree(root) else {
        return PaintableTree::empty(viewport);
    };
    let mut ctx = bfc::Ctx { measurer, viewport };
    let constraint = bfc::Constraint {
        cb_width: viewport.width,
        cb_height: Some(viewport.height),
        width: bfc::WidthMode::Stretch,
        forced_height: None,
        independent: true,
    };
    let mut frag = bfc::layout_box(&mut ctx, &root_box, &constraint);
    frag.pos = Point::new(frag.margin.left, frag.margin.top);
    positioned::finish_positioned(&mut ctx, &mut frag);
    let mut tree = paintable::flatten(frag, viewport);

    // The canvas takes the root's background (a colour or an image), or else the body's.
    let body = match root {
        LayoutInputNode::Element { children, .. } => children.iter().find_map(|c| match c {
            LayoutInputNode::Element { id, tag, .. } if tag.eq_ignore_ascii_case("body") => tree.index_of(*id),
            _ => None,
        }),
        LayoutInputNode::Text { .. } => None,
    };
    for index in [Some(0), body].into_iter().flatten() {
        let Some((color, image)) = tree.nodes.get(index).map(|n| {
            let bs = &n.style.box_style;
            (bs.background_color, bs.has_background_image())
        }) else {
            continue;
        };
        if color.a > 0 || image {
            tree.canvas_background = color;
            tree.canvas_background_node = Some(index);
            break;
        }
    }
    tree
}
