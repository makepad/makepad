#![forbid(unsafe_code)]

//! `margin-trim` on block containers (CSS Box 4 §3.3).
//!
//! `block-start` trims the block-start margins that adjoin the container's
//! content-box start edge: the first in-flow block-level child's, every
//! self-collapsing child's before it, and the descendant margins that collapse
//! through those children's start edges. `block-end` does the same at the
//! end edge. A trimmed margin is used as zero, so it neither separates the
//! child from the edge nor collapses through the container.
//!
//! Propagation stops wherever margins stop collapsing (a border, padding, a
//! fixed or minimum height, a formatting context root): those margins never
//! reach the child's collapsed `mt` / `mb`, which is all this trims.

use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{Collapse, Frag};
use crate::sizing::BoxEdges;
use makepad_web_css::{Display, Float, MarginTrim};

/// The block edges a block container trims.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlockTrim {
    pub start: bool,
    pub end: bool,
}

/// What `margin-trim` asks of `b`'s block-level children. Only block
/// containers trim here; flex and grid containers trim their items' margins
/// in their own layout.
pub(crate) fn block_trim(b: &BoxNode<'_>) -> BlockTrim {
    if !matches!(b.kind, BoxKind::Block | BoxKind::Fieldset) {
        return BlockTrim::default();
    }
    let t = b.style.box_style.margin_trim();
    BlockTrim { start: t.trims(MarginTrim::BLOCK_START), end: t.trims(MarginTrim::BLOCK_END) }
}

/// The edges a child is laid out with: while nothing is placed yet its
/// block-start margin adjoins the trimmed start edge.
pub(crate) fn trim_edge(mut e: BoxEdges, trim: BlockTrim, at_top: bool) -> BoxEdges {
    if trim.start && at_top {
        e.margin.top = 0.0;
    }
    e
}

/// Drops the margins a laid-out child carries through its start edge (and,
/// when it collapses through itself, through its end edge too) while it
/// still adjoins the trimmed start edge.
pub(crate) fn trim_frag(f: &mut Frag<'_>, trim: BlockTrim, at_top: bool, original_top: f32) {
    if trim.start && at_top {
        f.margin.top = original_top;
        trim_leading(f);
    }
}

fn open_flow(f: &Frag<'_>) -> bool {
    let bs = &f.style.box_style;
    f.lines.is_empty() && matches!(bs.display, Display::Block | Display::ListItem)
        && !bs.is_scroll_container() && !bs.is_query_container()
        && !bs.has_layout_containment() && !bs.has_paint_containment()
        && crate::bfc::effective_clamp(bs).is_none()
        && bs.ext.as_deref().and_then(|e| e.display_css).is_none_or(|d| !d.contains("flow-root"))
}

// An ancestor can trim a margin already trimmed by a descendant container.
fn record(margin: &mut f32, trimmed: &mut f32) {
    if *margin != 0.0 { *trimmed = std::mem::take(margin); }
}

fn trim_leading(f: &mut Frag<'_>) {
    f.mt = Collapse::default();
    record(&mut f.margin.top, &mut f.trimmed_margins.top);
    if f.collapse_through {
        f.mb = Collapse::default();
        record(&mut f.margin.bottom, &mut f.trimmed_margins.bottom);
    }
    if f.border.top == 0.0 && f.padding.top == 0.0 && open_flow(f) {
        for child in f.children.iter_mut().filter(|c| c.style.box_style.float == Float::None) {
            trim_leading(child);
            if !child.collapse_through { break }
        }
    }
}

/// At the end edge: the margins still pending after the last in-flow child
/// are trimmed, and so are those of children that collapsed through the start
/// edge when nothing solid was placed (`all_through`). The self-collapsing
/// children that trail the last solid child sit at the end of the content.
pub(crate) fn trim_end(trim: BlockTrim, all_through: bool, pending: &mut Collapse, mt: &mut Collapse, y: f32, children: &mut [Frag<'_>]) {
    if !trim.end {
        return;
    }
    *pending = Collapse::default();
    if all_through {
        *mt = Collapse::default();
    }
    trim_trailing(children, y);
}

/// Moves the trailing self-collapsing children to `end_y` and drops the last
/// solid child's block-end margin, then follows that margin into the child
/// while it collapsed through the child's end edge (no border, padding or
/// formatting context root in between, and nothing below the grandchild).
fn trim_trailing(children: &mut [Frag<'_>], end_y: f32) {
    for f in children.iter_mut().rev() {
        if f.style.box_style.float != Float::None {
            continue;
        }
        if f.collapse_through {
            f.pos.y = end_y;
            f.mt = Collapse::default();
            f.mb = Collapse::default();
            record(&mut f.margin.top, &mut f.trimmed_margins.top);
            record(&mut f.margin.bottom, &mut f.trimmed_margins.bottom);
            trim_trailing(&mut f.children, 0.0);
            continue;
        }
        f.mb = Collapse::default();
        record(&mut f.margin.bottom, &mut f.trimmed_margins.bottom);
        let open_end = f.border.bottom == 0.0 && f.padding.bottom == 0.0
            && !f.definite_height && !f.mb_has_clearance && open_flow(f);
        let h = f.size.height;
        let last_bottom = f.children.iter().rev().find(|c| c.style.box_style.float == Float::None && !c.collapse_through).map(|c| c.pos.y + c.size.height);
        if open_end && last_bottom.is_none_or(|b| (b - h).abs() < crate::bfc::EPS) {
            trim_trailing(&mut f.children, h);
        }
        return;
    }
}
