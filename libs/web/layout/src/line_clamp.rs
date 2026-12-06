//! Line clamps: `line-clamp` and the legacy `-webkit-line-clamp` (CSS Overflow 4 §5).
//!
//! A clamp cuts a block after its Nth line, or after the last line that fits its height. The block is laid out in full first; then one walk counts
//! the line boxes of its in-flow block content, and a second ends line N with an ellipsis and
//! removes the lines after it. The block's automatic height becomes the bottom of line N.
//! Cost: two walks of the block's lines and in-flow blocks, and one ellipsis.

use crate::bfc::{Ctx, Inner};
use crate::ifc::ellipsize_with;
use crate::inline_segs::font_info;
use crate::paintable::{Frag, FragLine};
use makepad_web_css::{ComputedStyle, Display, Float, LineClamp};

/// True for a child whose lines continue its parent's: an in-flow block container.
fn continues(f: &Frag<'_>) -> bool {
    let bs = &f.style.box_style;
    bs.float == Float::None && !f.style.is_out_of_flow() && matches!(bs.display, Display::Block | Display::ListItem | Display::FlowRoot)
}

fn count(lines: &[FragLine], children: &[Frag<'_>]) -> usize {
    if !lines.is_empty() {
        return lines.len();
    }
    children.iter().filter(|c| continues(c)).map(|c| count(&c.lines, &c.children)).sum()
}

/// The bottom padding and border of a box: what its last line must leave room for.
fn tail_of(f: &Frag<'_>) -> f32 {
    f.padding.bottom + f.border.bottom
}

/// How many lines end at or above `limit`, measured from the top of the clamping block's
/// content. `tail` is the bottom padding and border of the boxes around the lines, which
/// must fit below the last line kept.
fn fitting(lines: &[FragLine], children: &[Frag<'_>], top: f32, tail: f32, limit: f32) -> usize {
    if !lines.is_empty() {
        return lines.iter().filter(|l| top + l.rect.bottom() + tail <= limit + 0.01).count();
    }
    children.iter().filter(|c| continues(c)).map(|c| fitting(&c.lines, &c.children, top + c.pos.y, tail + tail_of(c), limit)).sum()
}

struct Cut<'e> {
    /// What ends the clamped line; `None` leaves it as it is.
    ellipsis: Option<&'e str>,
    /// Lines still to keep, the clamped one included.
    keep: usize,
    /// The bottom of the clamped line and of the boxes around it, from the top of the
    /// clamping block's content.
    bottom: Option<f32>,
}

impl Cut<'_> {
    /// `top` is where the y of `lines` and `children` starts in the clamping block, `tail` the
    /// bottom padding and border of the boxes around them, and `content` the left edge and
    /// width of the box they are the content of.
    #[allow(clippy::too_many_arguments)]
    fn walk(&mut self, ctx: &mut Ctx, style: &ComputedStyle, lines: &mut Vec<FragLine>, children: &mut [Frag<'_>], top: f32, tail: f32, content: (f32, f32)) {
        if !lines.is_empty() {
            if self.bottom.is_some() {
                lines.clear();
            } else if lines.len() < self.keep {
                self.keep -= lines.len();
            } else {
                lines.truncate(self.keep);
                let line = &mut lines[self.keep - 1];
                if let Some(ellipsis) = self.ellipsis.filter(|e| !e.is_empty()) {
                    let avail = (content.0 + content.1 - line.rect.x).min(line.rect.width);
                    let font = font_info(ctx, style);
                    ellipsize_with(ctx, &mut line.items, line.baseline, (line.rect.x, avail), &font, style.inherited.color, children, ellipsis);
                }
                self.bottom = Some(top + line.rect.bottom() + tail);
            }
            return;
        }
        for child in children.iter_mut().filter(|c| continues(c)) {
            if self.bottom.is_some() {
                // After the clamp point a box shows nothing and takes no room.
                child.lines.clear();
                child.children.clear();
                child.marker = None;
                (child.size.height, child.padding, child.border) = (0.0, Default::default(), Default::default());
                continue;
            }
            let content = (child.border.left + child.padding.left, child.size.width - child.border.horizontal() - child.padding.horizontal());
            let (inner_top, inner_tail) = (top + child.pos.y, tail + tail_of(child));
            let Frag { style, lines, children, .. } = child;
            self.walk(ctx, style, lines, children, inner_top, inner_tail, content);
            if let Some(bottom) = self.bottom {
                // The box that holds the clamp point ends where its last line does.
                child.size.height = (bottom - tail - inner_top).max(0.0);
            }
        }
    }
}

/// Clamps the laid-out content of a block `content_w` wide to the lines `clamp` allows; `limit`
/// is the content height an `auto` clamp fills. Returns the new content height, or `None` when
/// every line stays.
pub(crate) fn apply_line_clamp(ctx: &mut Ctx, inner: &mut Inner<'_>, style: &ComputedStyle, content_w: f32, clamp: &LineClamp, limit: f32) -> Option<f32> {
    let total = count(&inner.lines, &inner.children);
    let n = match clamp.lines {
        Some(n) => n as usize,
        // The line that would overflow, and every line after it, goes; one line always stays.
        None if limit.is_finite() => fitting(&inner.lines, &inner.children, 0.0, 0.0, limit).max(1),
        None => return None,
    };
    if n == 0 || total <= n {
        return None;
    }
    let mut cut = Cut { ellipsis: clamp.ellipsis.as_deref(), keep: n, bottom: None };
    cut.walk(ctx, style, &mut inner.lines, &mut inner.children, 0.0, 0.0, (0.0, content_w));
    cut.bottom
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree};
    use makepad_web_css::{ComputedStyle, Display, LengthOrAuto};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    /// A 30px wide block of 10px text (five characters to a line, 12px lines) clamped to `n`.
    fn clamped(n: Option<u32>, children: Vec<LayoutInputNode>) -> PaintableTree {
        let mut style = ComputedStyle::default();
        let bs = &mut style.box_style;
        (bs.display, bs.width, bs.legacy_box, bs.box_orient_vertical, bs.line_clamp) = (Display::FlowRoot, LengthOrAuto::px(30.0), true, true, n);
        Arc::make_mut(&mut style.inherited).font_size = 10.0;
        compute_layout(&LayoutInputNode::element(1, "div", style, children), Size::new(200.0, 200.0), &mut FixedTextMeasurer)
    }

    fn lines(tree: &PaintableTree, id: u32) -> Vec<String> {
        tree.nodes[tree.index_of(LayoutNodeId(id)).unwrap()].lines.iter().map(|line| line.items.iter().filter_map(|item| match item {
            LineItem::Text(t) => Some(t.text.as_str()),
            _ => None,
        }).collect()).collect()
    }

    #[test]
    fn clamp_truncates_at_line_n_with_ellipsis() {
        let text = || vec![LayoutInputNode::text(2, "aaaa bbbb cccc dddd")];
        let tree = clamped(Some(2), text());
        assert_eq!(lines(&tree, 1), ["aaaa", "bbbb\u{2026}"], "line 2 ends with the ellipsis, later lines are gone");
        assert_eq!(tree.nodes[0].border_box.height, 24.0, "the automatic height is the bottom of line 2");
        let tight = clamped(Some(1), vec![LayoutInputNode::text(2, "aaaaa bbbb")]);
        assert_eq!(lines(&tight, 1), ["aaaa\u{2026}"], "a full line gives up text for the ellipsis");
        for n in [None, Some(4), Some(9)] {
            let tree = clamped(n, text());
            assert_eq!((lines(&tree, 1).len(), tree.nodes[0].border_box.height), (4, 48.0), "{n:?} lines fit: nothing is cut");
            assert!(!lines(&tree, 1).concat().contains('\u{2026}'));
        }
        // The lines of in-flow blocks count in order; a float's lines do not.
        let para = |id, text, float| {
            let mut style = ComputedStyle::default();
            (style.box_style.display, style.box_style.float) = (Display::Block, float);
            Arc::make_mut(&mut style.inherited).font_size = 10.0;
            LayoutInputNode::element(id, "p", style, vec![LayoutInputNode::text(id + 1, text)])
        };
        use makepad_web_css::Float;
        let tree = clamped(Some(3), vec![para(2, "aaaa bbbb", Float::None), para(4, "f", Float::Left), para(6, "cccc dddd", Float::None),
            para(8, "eeee", Float::None)]);
        assert_eq!((lines(&tree, 2), lines(&tree, 6), lines(&tree, 8)), (vec!["aaaa".to_string(), "bbbb".into()], vec!["ccc\u{2026}".to_string()], vec![]),
            "line 3 is beside the float, so the ellipsis fits in what the float leaves");
        assert_eq!(lines(&tree, 4), ["f"], "the float keeps its line");
        assert_eq!(tree.nodes[0].border_box.height, 36.0);
    }

    #[test]
    fn standard_clamp_counts_lines_or_fills_the_height() {
        use makepad_web_css::LineClamp;
        let run = |lines: Option<u32>, ellipsis: Option<&str>, max_height: Option<f32>| {
            let mut style = ComputedStyle::default();
            let bs = &mut style.box_style;
            (bs.display, bs.width) = (Display::FlowRoot, LengthOrAuto::px(30.0));
            bs.std_line_clamp = Some(LineClamp { lines, ellipsis: ellipsis.map(Arc::from) });
            if let Some(h) = max_height {
                bs.max_height = LengthOrAuto::px(h);
            }
            Arc::make_mut(&mut style.inherited).font_size = 10.0;
            let text = vec![LayoutInputNode::text(2, "aaaa bbbb cccc dddd")];
            compute_layout(&LayoutInputNode::element(1, "div", style, text), Size::new(200.0, 200.0), &mut FixedTextMeasurer)
        };
        let tree = run(Some(2), Some("\u{2026}"), None);
        assert_eq!((lines(&tree, 1), tree.nodes[0].border_box.height), (vec!["aaaa".to_string(), "bbbb\u{2026}".into()], 24.0), "no legacy box needed");
        assert_eq!(lines(&run(Some(2), None, None), 1), ["aaaa", "bbbb"], "no-ellipsis cuts without a mark");
        assert_eq!(lines(&run(Some(1), Some("+"), None), 1), ["aaaa+"], "a block ellipsis string ends the line");
        let auto = run(None, Some("\u{2026}"), Some(40.0));
        assert_eq!((lines(&auto, 1).len(), auto.nodes[0].border_box.height), (3, 36.0), "auto keeps the three lines that fit in 40px");
        assert_eq!(lines(&run(None, Some("\u{2026}"), None), 1).len(), 4, "auto without a height limit keeps every line");
    }

    #[test]
    fn clamp_needs_the_legacy_box() {
        let text = || vec![LayoutInputNode::text(2, "aaaa bbbb cccc dddd")];
        for (legacy_box, vertical) in [(false, true), (true, false), (false, false)] {
            let mut style = ComputedStyle::default();
            let bs = &mut style.box_style;
            (bs.display, bs.width, bs.legacy_box, bs.box_orient_vertical, bs.line_clamp) = (Display::FlowRoot, LengthOrAuto::px(30.0), legacy_box, vertical, Some(2));
            Arc::make_mut(&mut style.inherited).font_size = 10.0;
            let tree = compute_layout(&LayoutInputNode::element(1, "div", style, text()), Size::new(200.0, 200.0), &mut FixedTextMeasurer);
            assert_eq!(lines(&tree, 1).len(), 4, "legacy box {legacy_box}, vertical {vertical}: no clamp");
        }
    }
}
