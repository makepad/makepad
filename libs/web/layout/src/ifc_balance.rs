//! `text-wrap: balance` (CSS Text 4): the lines of a short block are
//! evened out by wrapping at the narrowest width that keeps their count.
//!
//! Cost: `STEPS` more inline layouts of a block that asks for it, plus one
//! at the width found; a block that does not ask pays one comparison.

#![forbid(unsafe_code)]

use crate::bfc::{layout_block_children, Ctx, FloatContext, Inner, EPS};
use crate::box_tree::BoxNode;
use crate::ifc::{layout_inline_at_para_wraps, layout_inline_at_wrap};
use crate::line_clamp::{apply_line_clamp, clamped_tree_words, clamped_words, count_tree_lines};
use crate::line_ellipsis::block_ellipsize;
use crate::paintable::{Collapse, Frag, FragItem, FragLine};
use makepad_web_css::{ComputedStyle, LineClamp, TextWrap};
use makepad_web_types::{Point, Rect};

/// A longer block wraps as usual, which CSS Text 4 allows a UA to do.
const MAX_LINES: usize = 10;
/// Halvings of the width: the result is within a thousandth of it.
const STEPS: usize = 10;

/// Whether a block laid out into `lines` lines is balanced: it asks for
/// it and has two to `MAX_LINES` lines.
pub(crate) fn applies(b: &BoxNode<'_>, lines: usize) -> bool {
    b.style.inherited.text_wrap == TextWrap::Balance && (2..=MAX_LINES).contains(&lines)
}

/// The smallest width up to `full` (to within `full / 2^STEPS`) at which
/// `keeps` still holds. `keeps` must hold at `full` and be monotonic: a
/// wider wrap width never adds a line.
pub(crate) fn narrowest(full: f32, mut keeps: impl FnMut(f32) -> bool) -> f32 {
    let (mut lo, mut hi) = (0.0, full);
    for _ in 0..STEPS {
        let mid = (lo + hi) / 2.0;
        if keeps(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

/// Used horizontal span of the items on `line` (invariant under text-align).
pub(super) fn line_span_width(line: &FragLine, children: &[Frag<'_>]) -> f32 {
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    for item in &line.items {
        let (a, b) = match item {
            FragItem::Text(t) => (t.rect.x, t.rect.right()),
            FragItem::InlineBox { rect, .. } => (rect.x, rect.right()),
            FragItem::Atomic { child } => {
                let f = &children[*child];
                (f.pos.x - f.margin.left, f.pos.x + f.size.width + f.margin.right)
            }
        };
        lo = lo.min(a);
        hi = hi.max(b);
    }
    if hi > lo { hi - lo } else { 0.0 }
}

/// Balances an inline formatting context (per forced-break segment per CSS Text 4 §4.3)
/// without introducing new emergency `overflow-wrap` splits.
#[allow(clippy::too_many_arguments)]
pub(crate) fn balance_inline<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    floats: &mut FloatContext,
    init_floats: &FloatContext,
    origin: Point,
    inner: &Inner<'a>,
    para_lines: &[usize],
) -> Option<Inner<'a>> {
    let orig_splits = inner.balance_splits;
    if para_lines.len() <= 1 {
        let count = inner.lines.len();
        if !applies(b, count) {
            return None;
        }
        let wrap = narrowest(content_w, |w| {
            let mut pf = init_floats.clone();
            let probe = layout_inline_at_wrap(ctx, b, content_w, definite_h, &mut pf, origin, w);
            probe.lines.len() == count && probe.balance_splits <= orig_splits
        });
        if wrap < content_w {
            *floats = init_floats.clone();
            return Some(layout_inline_at_wrap(ctx, b, content_w, definite_h, floats, origin, wrap));
        }
        return None;
    }
    // CSS Text 4 §4.3: segments separated by forced line breaks are balanced independently.
    let mut wraps = vec![f32::INFINITY; para_lines.len()];
    let mut changed = false;
    for (pi, &pcount) in para_lines.iter().enumerate() {
        if !(2..=MAX_LINES).contains(&pcount) {
            continue;
        }
        let w = narrowest(content_w, |mid| {
            let mut trial = wraps.clone();
            trial[pi] = mid;
            let mut pf = init_floats.clone();
            let (probe, pl) = layout_inline_at_para_wraps(ctx, b, content_w, definite_h, &mut pf, origin, &trial);
            pl.get(pi).copied() == Some(pcount) && probe.balance_splits <= orig_splits
        });
        if w < content_w {
            wraps[pi] = w;
            changed = true;
        }
    }
    if changed {
        *floats = init_floats.clone();
        Some(layout_inline_at_para_wraps(ctx, b, content_w, definite_h, floats, origin, &wraps).0)
    } else {
        None
    }
}

fn shift_inner_into_frag<'a>(frag: &mut Frag<'a>, mut inner: Inner<'a>) {
    let ox = frag.border.left + frag.padding.left;
    let oy = frag.border.top + frag.padding.top;
    let moved = |r: Rect| Rect::new(r.x + ox, r.y + oy, r.width, r.height);
    for child in &mut inner.children {
        child.pos = Point::new(child.pos.x + ox, child.pos.y + oy);
    }
    for line in &mut inner.lines {
        line.rect = moved(line.rect);
        line.baseline += oy;
        for item in &mut line.items {
            match item {
                FragItem::Text(t) => t.rect = moved(t.rect),
                FragItem::InlineBox { rect, .. } => *rect = moved(*rect),
                FragItem::Atomic { .. } => {}
            }
        }
    }
    frag.lines = inner.lines;
    frag.children = inner.children;
    frag.first_baseline = inner.first_baseline.map(|v| v + oy);
    frag.last_baseline = inner.last_baseline.map(|v| v + oy);
}

/// Applies `text-wrap: balance` after `line-clamp` (CSS Overflow 4 §5 & CSS Text 4 §4.3),
/// accounting for the block-ellipsis width on both direct and nested balanced paragraphs.
#[allow(clippy::too_many_arguments)]
pub(crate) fn balance_after_clamp<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    style: &ComputedStyle,
    inner: &mut Inner<'a>,
    content_w: f32,
    child_cb_h: Option<f32>,
    collapse_top: bool,
    include_bottom_margin: bool,
    block_mt_base: (f32, Collapse, usize),
    floats: &mut FloatContext,
    init_floats: FloatContext,
    bfc_origin: Point,
    clamp: &LineClamp,
    limit: f32,
    was_clamped: bool,
) {
    if b.inline_content {
        let count = inner.lines.len();
        if !applies(b, count) {
            return;
        }
        let orig_splits = inner.balance_splits;
        let kept = clamped_words(&inner.lines);
        let has_ellipsis = was_clamped && clamp.ellipsis.is_some();
        let count_clamp = LineClamp { lines: Some(count as u32), ellipsis: clamp.ellipsis.clone() };
        let wrap = narrowest(content_w, |w| {
            let mut pf = init_floats.clone();
            let mut probe = layout_inline_at_wrap(ctx, b, content_w, child_cb_h, &mut pf, bfc_origin, w);
            if probe.balance_splits > orig_splits {
                return false;
            }
            if was_clamped {
                if apply_line_clamp(ctx, &mut probe, style, content_w, &count_clamp, f32::INFINITY).is_none() {
                    return false;
                }
                if probe.lines.len() != count || clamped_words(&probe.lines) != kept {
                    return false;
                }
                if has_ellipsis {
                    if let Some(last) = probe.lines.last() {
                        if line_span_width(last, &probe.children) > w + EPS {
                            return false;
                        }
                    }
                }
                true
            } else {
                probe.lines.len() == count
            }
        });
        if wrap < content_w {
            *floats = init_floats;
            *inner = layout_inline_at_wrap(ctx, b, content_w, child_cb_h, floats, bfc_origin, wrap);
            if was_clamped {
                if let Some(h) = apply_line_clamp(ctx, inner, style, content_w, &count_clamp, f32::INFINITY) {
                    inner.height = h;
                }
            }
            if limit.is_finite() {
                if let Some(h) = apply_line_clamp(ctx, inner, style, content_w, clamp, limit) {
                    inner.height = h;
                }
            }
        }
        return;
    }

    if was_clamped && !limit.is_finite() && init_floats.shelves.is_empty() {
        // Balance surviving direct inline-content block children that have `text-wrap: balance`,
        // taking any block-ellipsis placed on the clamped paragraph's last line into account.
        let flow_boxes: Vec<&BoxNode<'a>> = b.children.iter().filter(|ch| !ch.is_out_of_flow()).collect();
        let mut bi = 0usize;
        for frag in &mut inner.children {
            if frag.style.is_out_of_flow() {
                continue;
            }
            let Some(&ch_box) = flow_boxes.get(bi) else { break };
            bi += 1;
            let c_count = frag.lines.len();
            if !ch_box.inline_content || !applies(ch_box, c_count) {
                continue;
            }
            let ch_w = (frag.size.width - frag.border.horizontal() - frag.padding.horizontal()).max(0.0);
            if ch_w <= 0.0 {
                continue;
            }
            let has_ell = frag.lines.last().is_some_and(|l| {
                matches!(l.items.last(), Some(FragItem::Text(t)) if t.node.is_none() && t.owner.is_none())
            });
            let c_kept = clamped_words(&frag.lines);
            let count_clamp = LineClamp { lines: Some(c_count as u32), ellipsis: clamp.ellipsis.clone() };
            let mut empty_f = FloatContext::default();
            let orig_probe = layout_inline_at_wrap(ctx, ch_box, ch_w, None, &mut empty_f, Point::ZERO, f32::INFINITY);
            let orig_splits = orig_probe.balance_splits;
            let wrap = narrowest(ch_w, |w| {
                let mut pf = FloatContext::default();
                let mut probe = layout_inline_at_wrap(ctx, ch_box, ch_w, None, &mut pf, Point::ZERO, w);
                if probe.balance_splits > orig_splits {
                    return false;
                }
                if !has_ell {
                    return probe.lines.len() == c_count;
                }
                if probe.lines.len() > c_count {
                    if apply_line_clamp(ctx, &mut probe, style, ch_w, &count_clamp, f32::INFINITY).is_none() {
                        return false;
                    }
                } else if probe.lines.len() == c_count {
                    if let Some(ell) = clamp.ellipsis.as_deref() {
                        let (line, preceding) = probe.lines.split_last_mut().unwrap();
                        block_ellipsize(ctx, style, line, &mut probe.children, &[], preceding, ell);
                    }
                } else {
                    return false;
                }
                probe.lines.len() == c_count
                    && clamped_words(&probe.lines) == c_kept
                    && probe.lines.last().is_none_or(|l| line_span_width(l, &probe.children) <= w + EPS)
            });
            if wrap < ch_w {
                let mut pf = FloatContext::default();
                let mut balanced = layout_inline_at_wrap(ctx, ch_box, ch_w, None, &mut pf, Point::ZERO, wrap);
                if has_ell {
                    if balanced.lines.len() > c_count {
                        apply_line_clamp(ctx, &mut balanced, style, ch_w, &count_clamp, f32::INFINITY);
                    } else if balanced.lines.len() == c_count {
                        if let Some(ell) = clamp.ellipsis.as_deref() {
                            let (line, preceding) = balanced.lines.split_last_mut().unwrap();
                            block_ellipsize(ctx, style, line, &mut balanced.children, &[], preceding, ell);
                        }
                    }
                }
                shift_inner_into_frag(frag, balanced);
            }
        }
        return;
    }

    if !was_clamped || limit.is_finite() {
        let kept_all = clamped_tree_words(&inner.lines, &inner.children);
        let mut pf = init_floats.clone();
        let mut probe = layout_block_children(
            ctx, b, content_w, child_cb_h, collapse_top, include_bottom_margin, block_mt_base, &mut pf, bfc_origin,
        );
        let line_count = count_tree_lines(&inner.lines, &inner.children);
        let probe_lines = count_tree_lines(&probe.lines, &probe.children);
        let accept = if !was_clamped {
            probe_lines == line_count
        } else {
            let count_clamp = LineClamp { lines: Some(line_count as u32), ellipsis: clamp.ellipsis.clone() };
            let mut check = layout_block_children(
                ctx, b, content_w, child_cb_h, collapse_top, include_bottom_margin, block_mt_base, &mut init_floats.clone(), bfc_origin,
            );
            apply_line_clamp(ctx, &mut check, style, content_w, &count_clamp, f32::INFINITY);
            clamped_tree_words(&check.lines, &check.children) == kept_all
        };
        if accept {
            if let Some(h) = apply_line_clamp(ctx, &mut probe, style, content_w, clamp, limit) {
                probe.height = h;
            }
            *floats = pf;
            *inner = probe;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{ComputedStyle, Display, Hyphens, TextAlign, TextWrap};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    /// The lines of `text` in a block `width` wide, as `(x, text)`; glyphs
    /// are 6px wide.
    fn lines(width: f32, text: &str, set: impl Fn(&mut makepad_web_css::InheritedStyle)) -> Vec<(f32, String)> {
        let mut style = ComputedStyle::default();
        style.box_style.display = Display::Block;
        let inh = Arc::make_mut(&mut style.inherited);
        inh.font_size = 10.0;
        set(inh);
        let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, text)]);
        let tree = compute_layout(&root, Size::new(width, 100.0), &mut FixedTextMeasurer);
        let text_of = |l: &crate::LineBox| l.items.iter().find_map(|i| match i {
            LineItem::Text(t) => Some((t.rect.x, t.text.clone())),
            _ => None,
        });
        tree.nodes[0].lines.iter().filter_map(text_of).collect()
    }

    #[test]
    fn balance_evens_lines_and_soft_hyphens_break_only_where_the_hyphen_fits() {
        let own = |v: &[(f32, &str)]| v.iter().map(|(x, t)| (*x, t.to_string())).collect::<Vec<_>>();
        // 60px holds ten glyphs: greedy wrapping leaves a lone word.
        assert_eq!(lines(60.0, "aa bb cc dd", |_| {}), own(&[(0.0, "aa bb cc"), (0.0, "dd")]), "greedy");
        assert_eq!(lines(60.0, "aa bb cc dd", |i| i.text_wrap = TextWrap::Balance), own(&[(0.0, "aa bb"), (0.0, "cc dd")]), "balanced");
        let right = |i: &mut makepad_web_css::InheritedStyle| (i.text_wrap, i.text_align) = (TextWrap::Balance, TextAlign::Right);
        assert_eq!(lines(60.0, "aa bb cc dd", right), own(&[(30.0, "aa bb"), (30.0, "cc dd")]), "balanced lines align in the full width");
        assert_eq!(lines(60.0, "aa bb", |i| i.text_wrap = TextWrap::Balance), own(&[(0.0, "aa bb")]), "one line is left alone");
        assert_eq!(lines(30.0, "aa bb cc", |i| i.text_wrap = TextWrap::NoWrap), own(&[(0.0, "aa bb cc")]), "nowrap");
        // 30px holds five glyphs.
        assert_eq!(lines(60.0, "aaaa\u{AD}bbbb", |_| {}), own(&[(0.0, "aaaabbbb")]), "an unused soft hyphen is not shown");
        assert_eq!(lines(30.0, "aaaa\u{AD}bbbb", |_| {}), own(&[(0.0, "aaaa\u{2010}"), (0.0, "bbbb")]), "a break shows the hyphen");
        assert_eq!(lines(30.0, "a aaa\u{AD}bb", |_| {}), own(&[(0.0, "a"), (0.0, "aaabb")]), "no break where the hyphen does not fit");
        assert_eq!(lines(30.0, "aaaaa\u{AD}bbb", |_| {}), own(&[(0.0, "aaaaa\u{2010}"), (0.0, "bbb")]), "an empty line breaks at the first one");
        assert_eq!(lines(30.0, "aaaa\u{AD}bbbb", |i| i.hyphens = Hyphens::None), own(&[(0.0, "aaaabbbb")]), "hyphens: none");
    }
}
