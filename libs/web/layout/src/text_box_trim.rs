#![forbid(unsafe_code)]

//! `text-box-trim` (CSS Inline 3 §5): the half-leading above the first formatted line and
//! below the last one comes off the box, down to the edge `text-box-edge` names.
//!
//! It runs on the finished fragment of a horizontal box: the line shrinks, what follows it
//! inside the box moves up, and each box on the way to the line loses that much height.
//! A vertical box holding lines itself is trimmed before they become columns ([`vertical`]).
//! The heights of `cap` and `ex` edges come with the computed style.

use crate::bfc::Ctx;
use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::paintable::{Frag, FragItem, FragLine, PaintContent};
use makepad_web_css::{Clear, ComputedStyle, Display, Float, PropId};

pub(crate) fn apply<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, mut frag: Frag<'a>) -> Frag<'a> {
    let (start, end) = sides(&b.style);
    if !(start || end) { return frag }
    if matches!(b.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table | BoxKind::Replaced(_))
        || b.style.inherited.writing_mode().is_vertical()
    {
        return frag;
    }
    // Alignment uses the trimmed subject and the height left after min/max constraints.
    let alignment = |f: &Frag<'_>| {
        let height = f.size.height - f.border.vertical() - f.padding.vertical();
        crate::align_util::block_align_content_offset(&b.style.box_style, height, f.flow_height)
    };
    let aligned = matches!(b.kind, BoxKind::Block | BoxKind::TableCaption)
        && crate::align_util::has_block_align_content(&b.style.box_style) && !crate::multicol::is_multicol(b);
    let old_offset = aligned.then(|| alignment(&frag));
    // `::first-line` restyles the root inline box of the first line.
    let first_line = crate::ifc::first_line::effective_first_line_style(b);
    if start { trim_edge(ctx, &mut frag, false, true, first_line.as_deref()); }
    if end && !ends_in_clearing_br(b) { trim_edge(ctx, &mut frag, true, true, None); }
    if let Some(old) = old_offset {
        let dy = alignment(&frag) - old;
        if dy != 0.0 {
            shift_baselines(&mut frag, dy);
            for line in &mut frag.lines {
                line.rect.y += dy;
                shift_ink(line, dy);
            }
            for child in &mut frag.children { child.pos.y += dy; }
            for abs in &mut frag.abs {
                abs.static_pos.y += dy;
                if let Some(align) = &mut abs.static_align { align.rect.y += dy; }
            }
        }
    }
    frag
}

/// The block-size `text-box-trim` takes off the (block-start, block-end) of a vertical box,
/// whose `lines` are still in line-breaker coordinates. The line-over side starts the block
/// only where columns run right to left.
pub(crate) fn vertical(ctx: &mut Ctx, b: &BoxNode<'_>, lines: &[FragLine]) -> (f32, f32) {
    let (start, end) = sides(&b.style);
    let (Some(first), Some(last)) = (lines.first(), lines.last()) else { return (0.0, 0.0) };
    if !(start || end) { return (0.0, 0.0) }
    let under_first = !b.style.inherited.writing_mode().is_block_rtl();
    let first_line = crate::ifc::first_line::effective_first_line_style(b);
    let first_style = first_line.as_deref().unwrap_or(&b.style);
    (if start { excess(ctx, first_style, first, under_first) } else { 0.0 },
     if end && !ends_in_clearing_br(b) { excess(ctx, &b.style, last, !under_first) } else { 0.0 })
}

/// The edges `text-box-trim` takes off a box styled `style`: (block-start, block-end).
pub(crate) fn sides(style: &ComputedStyle) -> (bool, bool) {
    match style.box_style.ext.as_deref().and_then(|e| e.extra(PropId::TextBoxTrim)) {
        Some("trim-start") => (true, false),
        Some("trim-end") => (false, true),
        Some("trim-both") => (true, true),
        _ => (false, false),
    }
}

/// Whether the last line ends in a `<br clear>`: what follows stays clear of the
/// floats, so the box keeps its block-end edge.
fn ends_in_clearing_br(b: &BoxNode<'_>) -> bool {
    let last = b.inline.iter().rev().find(|item| match item {
        InlineItem::Text { text, .. } => !text.trim().is_empty(),
        InlineItem::Close => false,
        _ => true,
    });
    matches!(last, Some(InlineItem::Break(clear)) if *clear != Clear::None)
}

pub(crate) fn edges(ctx: &mut Ctx, style: &ComputedStyle) -> (f32, f32) {
    let metrics = ctx.measurer.font_metrics(&style.inherited.font());
    style.text_box_edges(metrics.ascent, metrics.descent)
}

/// The half-leading outside the edge of `line`, set in a block container styled `style`.
fn excess(ctx: &mut Ctx, style: &ComputedStyle, line: &FragLine, end: bool) -> f32 {
    let (over, under) = edges(ctx, style);
    if end {
        line.rect.y + line.rect.height - line.baseline - under
    } else {
        line.baseline - over - line.rect.y
    }
}

/// Whether the first (last) formatted line of a box can be inside its child `c`.
fn holds_lines(c: &Frag<'_>) -> bool {
    let bs = &c.style.box_style;
    c.content == PaintContent::Box && !c.style.is_out_of_flow() && bs.float == Float::None
        && !matches!(bs.display, Display::Flex | Display::Grid | Display::Table | Display::InlineBlock
            | Display::InlineFlex | Display::InlineGrid | Display::InlineTable)
}

/// Trims the first (`end`: last) formatted line of `f`. `None` when `f` holds no line; else
/// the height taken out of `f`'s content, zero when padding or a border stands in the way.
fn trim_edge(ctx: &mut Ctx, f: &mut Frag<'_>, end: bool, root: bool, first_line: Option<&ComputedStyle>) -> Option<f32> {
    let edge = |f: &Frag<'_>| if end { f.padding.bottom + f.border.bottom } else { f.padding.top + f.border.top };
    let blocked = !root && edge(f) != 0.0;
    let taken = if !f.lines.is_empty() {
        let index = if end { f.lines.len() - 1 } else { 0 };
        let mut amount = if blocked { 0.0 } else { excess(ctx, first_line.unwrap_or(&f.style), &f.lines[index], end) };
        // The room a raised initial letter takes above the first line is trimmed too.
        let mut lift = 0.0;
        if !end && !blocked {
            let height = f.lines[index].rect.height;
            lift = f.children.iter().map(|c| c.style.initial_letter_raise(height)).fold(0.0, f32::max);
            amount += lift;
        }
        if amount != 0.0 {
            // Floats in this inline formatting context follow the lines they
            // were placed on. A float after a final break follows its end edge.
            let bottom = f.lines[index].rect.bottom();
            for float in f.children.iter_mut().filter(|c| c.style.box_style.float != Float::None) {
                if !end || float.pos.y - float.margin.top >= bottom - crate::bfc::EPS {
                    float.pos.y -= amount;
                }
            }
            trim_line(f, index, amount, lift, end);
        }
        amount
    } else {
        let count = f.children.len();
        let mut found = None;
        for k in 0..count {
            let i = if end { count - 1 - k } else { k };
            let c = &f.children[i];
            if !holds_lines(c) || c.id.is_none() && c.size.height == 0.0 { continue }
            // An empty box before the first formatted line keeps the box from trimming.
            found = trim_edge(ctx, &mut f.children[i], end, false, first_line)
                .map(|amount| (i, if blocked { 0.0 } else { amount }));
            break;
        }
        let (child, amount) = found?;
        if amount != 0.0 {
            // What follows the trimmed line moves up with it.
            let from = f.children[child].pos.y;
            for (i, c) in f.children.iter_mut().enumerate() {
                if i != child && c.pos.y > from { c.pos.y -= amount }
            }
        }
        amount
    };
    if taken != 0.0 {
        // The flow extent contributes to scrollable overflow even at a fixed height.
        f.flow_height -= taken;
        if f.style.box_style.height.is_auto() {
            let limits = &f.style.box_style.limits;
            if limits.min_height.is_auto() && limits.max_height.is_auto() {
                f.size.height -= taken;
            } else {
                let edges = f.padding.top + f.padding.bottom + f.border.top + f.border.bottom;
                let (min, max) = crate::bfc::min_max(&limits.min_height, &limits.max_height, None, edges, limits.box_sizing);
                f.size.height = crate::bfc::clamp(f.flow_height, min, max) + edges;
            }
        }
        if !end { shift_baselines(f, -taken); }
    }
    Some(taken)
}

/// Outside markers follow the first line baseline, including one in a descendant.
fn shift_baselines(f: &mut Frag<'_>, dy: f32) {
    f.first_baseline = f.first_baseline.map(|v| v + dy);
    f.last_baseline = f.last_baseline.map(|v| v + dy);
    if let Some(m) = &mut f.marker { m.rect.y += dy; }
    if let Some((_, rect)) = &mut f.marker_image { rect.y += dy; }
}

fn shift_ink(line: &mut FragLine, dy: f32) {
    line.baseline += dy;
    for item in &mut line.items {
        match item {
            FragItem::Text(t) => t.rect.y += dy,
            FragItem::InlineBox { rect, .. } => rect.y += dy,
            FragItem::Atomic { .. } => {}
        }
    }
}

/// Takes `amount` off the start or end of line `index`. A raised initial
/// letter moves the line up by `lift` instead of shrinking it by that much.
fn trim_line(f: &mut Frag<'_>, index: usize, amount: f32, lift: f32, end: bool) {
    f.lines[index].rect.y -= lift;
    f.lines[index].rect.height -= amount - lift;
    if end { return }
    // A wrapping inline has one child and a piece on every affected line.
    let mut moved = vec![false; f.children.len()];
    for (i, line) in f.lines.iter_mut().enumerate().skip(index) {
        if i != index { line.rect.y -= amount; }
        shift_ink(line, -amount);
        for item in &line.items {
            if let FragItem::InlineBox { child, .. } | FragItem::Atomic { child } = item {
                if !moved[*child] {
                    moved[*child] = true;
                    f.children[*child].pos.y -= amount;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_layout, LayoutInputNode};
    use makepad_web_css::{LengthOrAuto, LineHeight, Overflow, WhiteSpace};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    #[test]
    fn floats_follow_trimmed_lines_and_the_final_break() {
        let mut block = ComputedStyle::default().anonymous_block();
        let inherited = Arc::make_mut(&mut block.inherited);
        inherited.font_size = 20.;
        inherited.line_height = LineHeight::Px(40.);
        inherited.white_space = WhiteSpace::Pre;
        block.box_style.ext.get_or_insert_with(Default::default)
            .set_extra(PropId::TextBoxTrim, Some("trim-both".into()));
        let floated = |id, side, top| {
            let mut item = ComputedStyle::default().anonymous_block();
            item.box_style.float = side;
            item.box_style.width = LengthOrAuto::px(10.);
            item.box_style.height = LengthOrAuto::px(10.);
            item.box_style.margin.top = LengthOrAuto::px(top);
            LayoutInputNode::element(id, "div", item, vec![])
        };
        let input = LayoutInputNode::element(0, "div", block, vec![
            floated(1, Float::Left, 10.), LayoutInputNode::text(2, "a\nb\n"), floated(3, Float::Right, -10.),
        ]);
        let tree = compute_layout(&input, Size::new(200., 100.), &mut FixedTextMeasurer);
        let root = tree.root().unwrap();
        assert_eq!(root.border_box.height, 60.);
        assert_eq!(tree.border_box(crate::LayoutNodeId(1)).unwrap().y, root.content_box.y);
        assert_eq!(tree.border_box(crate::LayoutNodeId(3)).unwrap().bottom(), root.content_box.bottom());
    }

    #[test]
    fn alignment_and_outside_marker_follow_the_trimmed_first_line() {
        let mut block = ComputedStyle::default().anonymous_block();
        let inherited = Arc::make_mut(&mut block.inherited);
        inherited.font_size = 20.;
        inherited.line_height = LineHeight::Px(40.);
        block.box_style.display = Display::ListItem;
        block.box_style.height = LengthOrAuto::px(60.);
        let ext = block.box_style.ext.get_or_insert_with(Default::default);
        ext.set_extra(PropId::TextBoxTrim, Some("trim-both".into()));
        ext.set_extra(PropId::AlignContent, Some("end".into()));
        let mut input = LayoutInputNode::element(0, "li", block, vec![LayoutInputNode::text(1, "x")]);
        if let LayoutInputNode::Element { marker, .. } = &mut input {
            *marker = Some(Box::new(crate::input::MarkerInput { text: "a".into(), style: None, from_content: true }));
        }
        let tree = compute_layout(&input, Size::new(200., 100.), &mut FixedTextMeasurer);
        let node = tree.root().unwrap();
        assert_eq!(node.lines[0].rect.y, 40.);
        assert_eq!(node.marker().unwrap().rect.y, 40.);
    }

    #[test]
    fn height_clamp_counts_end_trim_once_on_the_last_retained_line() {
        for nested in [false, true] {
            let mut block = ComputedStyle::default().anonymous_block();
            let inherited = Arc::make_mut(&mut block.inherited);
            inherited.font_size = 20.;
            inherited.line_height = LineHeight::Px(40.);
            inherited.white_space = WhiteSpace::Pre;
            let mut inner = block.clone();
            let trim = if nested { &mut inner } else { &mut block };
            trim.box_style.ext.get_or_insert_with(Default::default)
                .set_extra(PropId::TextBoxTrim, Some("trim-end".into()));
            block.box_style.misc_mut().std_line_clamp = Some(makepad_web_css::LineClamp {
                lines: None, ellipsis: Some("…".into()),
            });
            block.box_style.limits_mut().max_height = LengthOrAuto::px(115.);
            let text = LayoutInputNode::text(2, "a\nb\nc\nd\ne");
            let child = if nested { LayoutInputNode::element(1, "div", inner, vec![text]) } else { text };
            let input = LayoutInputNode::element(0, "div", block, vec![child]);
            let tree = compute_layout(&input, Size::new(200., 200.), &mut FixedTextMeasurer);
            let node = tree.find(crate::LayoutNodeId(u32::from(nested))).unwrap();
            assert_eq!(node.lines.len(), 3);
            assert_eq!(node.lines[2].rect.height, 30.);
            assert_eq!(tree.root().unwrap().border_box.height, 110.);
        }
    }

    #[test]
    fn vertical_trim_projects_from_the_trimmed_start_edge() {
        for mode in ["vertical-rl", "vertical-lr"] {
            let mut block = ComputedStyle::default().anonymous_block();
            let inherited = Arc::make_mut(&mut block.inherited);
            inherited.font_size = 20.;
            inherited.line_height = LineHeight::Px(40.);
            Arc::make_mut(inherited.ext.get_or_insert_with(Default::default))
                .set_extra(PropId::WritingMode, Some(mode.into()));
            block.box_style.height = LengthOrAuto::px(100.);
            block.box_style.width = LengthOrAuto::px(80.);
            for (trim, offset) in [("trim-start", -10.), ("trim-end", 0.), ("trim-both", -10.)] {
                block.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::TextBoxTrim, Some(trim.into()));
                let input = LayoutInputNode::element(0, "div", block.clone(), vec![LayoutInputNode::text(1, "x")]);
                let tree = compute_layout(&input, Size::new(300., 200.), &mut FixedTextMeasurer);
                let node = tree.root().unwrap();
                let column = node.lines[0].rect;
                let start = if mode == "vertical-rl" { node.content_box.right() - column.right() } else { column.x - node.content_box.x };
                assert_eq!(start, offset, "{mode} {trim}");
            }
        }
    }

    #[test]
    fn fixed_height_retains_its_scrollport_and_trims_overflow() {
        let mut block = ComputedStyle::default().anonymous_block();
        let inherited = Arc::make_mut(&mut block.inherited);
        inherited.font_size = 20.;
        inherited.line_height = LineHeight::Px(40.);
        inherited.white_space = WhiteSpace::Pre;
        block.box_style.height = LengthOrAuto::px(60.);
        block.box_style.overflow_y = Overflow::Hidden;
        block.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::TextBoxTrim, Some("trim-both".into()));
        let input = LayoutInputNode::element(0, "div", block, vec![LayoutInputNode::text(1, "x\ny\nz")]);
        let tree = compute_layout(&input, Size::new(300., 200.), &mut FixedTextMeasurer);
        let node = tree.root().unwrap();
        assert_eq!(node.border_box.height, 60.);
        assert_eq!(node.scroll_size().height, 100.);
        assert_eq!(node.max_scroll().y, 40.);
    }
}
