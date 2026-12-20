#![forbid(unsafe_code)]
//! Line clamps: `line-clamp` and the legacy `-webkit-line-clamp` (CSS Overflow 4 §5).
//!
//! A clamp cuts a block after its Nth line, or at the last clamp point that fits its height.
//! The block is laid out in full first; then one walk locates the clamp point and a second
//! ellipsizes the final line (when immediately followed by the clamp point) and hides content
//! after it, preserving out-of-flow descendants whose containing blocks precede the clamp point.

use crate::bfc::{Ctx, Inner};
use crate::line_ellipsis::block_ellipsize_tabbed;
use crate::line_clamp_prune::*;
use crate::paintable::{AbsPending, Collapse, Frag, FragItem, FragLine};
use makepad_web_css::{ComputedStyle, Float, LineClamp, Overflow, Position};
use std::sync::Arc;

/// Pass 1 for `line-clamp: auto` (CSS Overflow 4 §5): finds the last clamp point
/// whose resulting container height does not exceed `limit`.
struct AutoFinder {
    limit: f32,
    next_tok: usize,
    last_fit: Option<usize>,
    ellipsis_tok: Option<(usize, f32)>,
    overflowed: bool,
}

impl AutoFinder {
    fn walk(
        &mut self,
        ctx: &mut Ctx,
        lines: &[FragLine],
        children: &[Frag<'_>],
        trim_end: Option<&ComputedStyle>,
        top: f32,
        tail_bp: f32,
        tail_mb: Collapse,
    ) {
        if self.overflowed {
            return;
        }
        if !lines.is_empty() {
            // Each candidate is the *last* line if chosen. Its end trim
            // affects only that candidate, never the positions of later lines.
            let under = trim_end.map(|style| crate::text_box_trim::edges(ctx, style).1);
            for l in lines {
                let tok = self.next_tok;
                self.next_tok += 1;
                let bottom = under.map_or(l.rect.bottom(), |u| l.baseline + u);
                if top + bottom + tail_bp + tail_mb.value() <= self.limit + 0.01 {
                    self.last_fit = Some(tok);
                    self.ellipsis_tok = Some((tok, l.rect.bottom() - bottom));
                } else {
                    self.overflowed = true;
                    return;
                }
            }
            return;
        }
        let mut prev_end_y = top;
        let mut prev_mb = Collapse::default();
        for c in children {
            if c.style.is_out_of_flow() || c.style.box_style.float != Float::None {
                continue;
            }
            let tok = self.next_tok;
            self.next_tok += 1;
            let (c_tail_bp, c_tail_mb, outer_mb) = child_tail(c, tail_bp, tail_mb);
            let c_top = top + c.pos.y;
            if c.collapse_through {
                let joined = prev_mb.join(c.mt).join(c.mb);
                if prev_end_y + tail_bp + joined.join(tail_mb).value() > self.limit + 0.01 {
                    self.overflowed = true;
                    return;
                }
                prev_mb = joined;
                let (sub_max, _) = if continues(c) {
                    scan_fitting_subtree(&c.lines, &c.children, &mut self.next_tok)
                } else {
                    (None, None)
                };
                self.last_fit = Some(sub_max.unwrap_or(tok));
                self.ellipsis_tok = None;
                continue;
            }
            if !continues(c) {
                if c_top + c.size.height + tail_bp + outer_mb.value() > self.limit + 0.01 {
                    self.overflowed = true;
                    return;
                }
                prev_end_y = c_top + c.size.height;
                prev_mb = Collapse::of(c.margin.bottom);
                self.last_fit = Some(tok);
                self.ellipsis_tok = None;
                continue;
            }
            // If this entire continuing block (with its own height/max-height) already
            // fits within `limit`, keep it whole without clamping inside its overflow.
            if c_top + c.size.height + tail_bp + outer_mb.value() <= self.limit + 0.01 {
                let (sub_max, sub_line) = scan_fitting_subtree(&c.lines, &c.children, &mut self.next_tok);
                prev_end_y = c_top + c.size.height;
                prev_mb = Collapse::of(c.margin.bottom);
                self.last_fit = Some(sub_max.unwrap_or(tok));
                self.ellipsis_tok = sub_line.map(|tok| (tok, 0.0));
                continue;
            }
            if c_top + min_box_height(c) + tail_bp + outer_mb.value() > self.limit + 0.01 {
                self.overflowed = true;
                return;
            }
            let trim = crate::text_box_trim::sides(&c.style).1
                || (trim_end.is_some() && c.padding.bottom == 0.0 && c.border.bottom == 0.0);
            self.walk(ctx, &c.lines, &c.children, trim.then_some(&c.style), c_top, c_tail_bp, c_tail_mb);
            if self.overflowed {
                return;
            }
            prev_end_y = c_top + c.size.height;
            prev_mb = Collapse::of(c.margin.bottom);
        }
    }
}

/// Pass 2 for `line-clamp: auto`: keeps tokens `<= last_fit`, ellipsizes `ellipsis_tok`,
/// hides everything after, and shrinks partially clamped auto-height blocks.
struct AutoCut<'e> {
    ellipsis: Option<&'e str>,
    /// The last tab-ending run of each of the walk's top lines (see [`apply_line_clamp_tabbed`]).
    last_tabs: Option<&'e [Option<usize>]>,
    last_fit: Option<usize>,
    ellipsis_tok: Option<(usize, f32)>,
    next_tok: usize,
    past_clamp: bool,
    bottom: f32,
}

impl AutoCut<'_> {
    #[allow(clippy::too_many_arguments)]
    fn walk<'a>(
        &mut self,
        ctx: &mut Ctx,
        style: &ComputedStyle,
        lines: &mut Vec<FragLine>,
        children: &mut [Frag<'a>],
        abs: &mut Vec<AbsPending<'a>>,
        top: f32,
        tail_bp: f32,
        tail_mb: Collapse,
    ) -> bool {
        let keep_tok = |last_fit: Option<usize>, t: usize| last_fit.is_some_and(|lf| t <= lf);
        let last_tabs = self.last_tabs.take();
        if !lines.is_empty() {
            let mut keep_count = 0usize;
            let mut end_trim = None;
            for _ in lines.iter() {
                let tok = self.next_tok;
                self.next_tok += 1;
                if keep_tok(self.last_fit, tok) {
                    keep_count += 1;
                    if let Some((_, trim)) = self.ellipsis_tok.filter(|(t, _)| *t == tok) {
                        end_trim = Some(trim);
                    }
                }
            }
            if keep_count == 0 {
                self.past_clamp = true;
                lines.clear();
                hide_ifc_overflow(lines, children, abs, None);
                return true;
            }
            let partial = keep_count < lines.len();
            if partial {
                self.past_clamp = true;
            }
            let dropped = lines.split_off(keep_count);
            if let Some(trim) = end_trim {
                lines[keep_count - 1].rect.height -= trim;
                if let Some(ellipsis) = self.ellipsis.filter(|e| !e.is_empty()) {
                    let (line, preceding) = lines.split_last_mut().unwrap();
                    let last_tab = last_tabs.and_then(|t| t.get(preceding.len()).copied().flatten());
                    block_ellipsize_tabbed(ctx, style, line, children, &dropped, preceding, ellipsis, last_tab);
                }
            }
            let line_bottom = lines[keep_count - 1].rect.bottom();
            if partial || end_trim.is_some() {
                hide_ifc_overflow(lines, children, abs, Some(line_bottom));
            }
            self.bottom = self.bottom.max(top + line_bottom + tail_bp + tail_mb.value());
            return partial || end_trim.is_some_and(|trim| trim != 0.0);
        }
        let mut any_hidden = false;
        let mut last_end_y = top;
        let mut last_mb = Collapse::default();
        for child in children.iter_mut() {
            if child.style.is_out_of_flow() {
                continue;
            }
            if child.style.box_style.float != Float::None {
                if self.past_clamp {
                    hide_child_into(child, abs);
                }
                continue;
            }
            let tok = self.next_tok;
            self.next_tok += 1;
            if !keep_tok(self.last_fit, tok) {
                self.past_clamp = true;
                hide_child_into(child, abs);
                any_hidden = true;
                continue;
            }
            let (c_tail_bp, c_tail_mb, outer_mb) = child_tail(child, tail_bp, tail_mb);
            let inner_top = top + child.pos.y;
            if child.collapse_through {
                last_mb = last_mb.join(child.mt).join(child.mb);
                self.bottom = self.bottom.max(last_end_y + tail_bp + last_mb.join(tail_mb).value());
                if continues(child) {
                    let Frag { style, lines, children, abs: c_abs, .. } = child;
                    self.walk(ctx, style, lines, children, c_abs, inner_top, c_tail_bp, c_tail_mb);
                }
                continue;
            }
            if !continues(child) {
                last_end_y = inner_top + child.size.height;
                last_mb = Collapse::of(child.margin.bottom);
                self.bottom = self.bottom.max(last_end_y + tail_bp + outer_mb.value());
                continue;
            }
            let prev_bottom = self.bottom;
            self.bottom = 0.0;
            let Frag { style, lines, children, abs: c_abs, .. } = child;
            let child_clamped = self.walk(ctx, style, lines, children, c_abs, inner_top, c_tail_bp, c_tail_mb);
            let sub_bottom = self.bottom;
            if child_clamped {
                any_hidden = true;
                let new_h = (sub_bottom - tail_bp - outer_mb.value() - inner_top).max(min_box_height(child));
                child.size.height = if child.definite_height { child.size.height } else { new_h };
                child.flow_height = (child.size.height - child.padding.vertical() - child.border.vertical()).max(0.0);
                last_end_y = inner_top + child.size.height;
                last_mb = Collapse::of(child.margin.bottom);
                self.bottom = prev_bottom.max(sub_bottom).max(last_end_y + tail_bp + outer_mb.value());
            } else {
                last_end_y = inner_top + child.size.height;
                last_mb = Collapse::of(child.margin.bottom);
                self.bottom = prev_bottom.max(last_end_y + tail_bp + outer_mb.value());
            }
        }
        any_hidden
    }
}

/// Line-count clamping (`line-clamp: <integer>` / `-webkit-line-clamp`).
struct LineCut<'e> {
    ellipsis: Option<&'e str>,
    /// The last tab-ending run of each of the walk's top lines (see [`apply_line_clamp_tabbed`]).
    last_tabs: Option<&'e [Option<usize>]>,
    keep: usize,
    content_w: f32,
    bottom: Option<f32>,
}

impl LineCut<'_> {
    #[allow(clippy::too_many_arguments)]
    fn walk<'a>(
        &mut self,
        ctx: &mut Ctx,
        style: &ComputedStyle,
        lines: &mut Vec<FragLine>,
        children: &mut [Frag<'a>],
        abs: &mut Vec<AbsPending<'a>>,
        top: f32,
        tail_bp: f32,
        tail_mb: Collapse,
    ) {
        let last_tabs = self.last_tabs.take();
        if !lines.is_empty() {
            if self.bottom.is_some() || self.keep == 0 {
                lines.clear();
                hide_ifc_overflow(lines, children, abs, None);
                if self.bottom.is_none() {
                    self.bottom = Some(0.0);
                }
            } else if lines.len() < self.keep {
                self.keep -= lines.len();
            } else {
                let prev_end = (self.keep >= 2).then(|| lines[self.keep - 2].rect.bottom());
                let dropped = lines.split_off(self.keep);
                let (line, preceding) = lines.split_last_mut().unwrap();
                if let Some(ellipsis) = self.ellipsis.filter(|e| !e.is_empty()) {
                    let last_tab = last_tabs.and_then(|t| t.get(preceding.len()).copied().flatten());
                    block_ellipsize_tabbed(ctx, style, line, children, &dropped, preceding, ellipsis, last_tab);
                    if let Some(py) = prev_end {
                        crate::line_ellipsis::pull_ellipsis_beside_floats(line, children, py, self.content_w);
                    }
                }
                let line_bottom = line.rect.bottom();
                hide_ifc_overflow(lines, children, abs, Some(line_bottom));
                self.bottom = Some(top + line_bottom + tail_bp + tail_mb.value());
            }
            return;
        }
        for child in children.iter_mut() {
            if child.style.is_out_of_flow() {
                continue;
            }
            if self.bottom.is_some() || self.keep == 0 {
                hide_child_into(child, abs);
                if self.bottom.is_none() {
                    self.bottom = Some(0.0);
                }
                continue;
            }
            let (c_tail_bp, c_tail_mb, outer_mb) = child_tail(child, tail_bp, tail_mb);
            let inner_top = top + child.pos.y;
            if child.style.box_style.float != Float::None || !continues(child) {
                continue;
            }
            let prev_bottom = self.bottom;
            let Frag { style, lines, children, abs: c_abs, .. } = child;
            self.walk(ctx, style, lines, children, c_abs, inner_top, c_tail_bp, c_tail_mb);
            if prev_bottom.is_none() {
                if let Some(bottom) = self.bottom {
                    if child.definite_height {
                        let kept = inner_top + child.size.height + tail_bp + outer_mb.value();
                        self.bottom = Some(bottom.max(kept));
                    } else {
                        let min_h = min_box_height(child);
                        child.size.height = (bottom - tail_bp - outer_mb.value() - inner_top).max(min_h);
                        child.flow_height = (child.size.height - child.padding.vertical() - child.border.vertical()).max(0.0);
                        let actual = inner_top + child.size.height + tail_bp + outer_mb.value();
                        self.bottom = Some(bottom.max(actual));
                    }
                }
            }
        }
    }
}

/// Concatenates the non-whitespace words of `lines` so post-clamp `text-wrap: balance`
/// can verify that narrowing the wrap width preserves the exact clamped content.
pub(crate) fn clamped_words(lines: &[FragLine]) -> String {
    let mut out = String::new();
    for line in lines {
        for item in &line.items {
            if let FragItem::Text(t) = item {
                for w in t.text.split_whitespace() {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(w);
                }
            }
        }
    }
    out
}

pub(crate) fn clamped_tree_words(lines: &[FragLine], children: &[Frag<'_>]) -> String {
    let mut out = clamped_words(lines);
    for c in children {
        if c.style.is_out_of_flow() || c.style.box_style.float != Float::None {
            continue;
        }
        if continues(c) {
            let sub = clamped_tree_words(&c.lines, &c.children);
            if !sub.is_empty() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&sub);
            }
        }
    }
    out
}

pub(crate) fn count_tree_lines(lines: &[FragLine], children: &[Frag<'_>]) -> usize {
    if !lines.is_empty() {
        return lines.len();
    }
    children
        .iter()
        .filter(|c| !c.style.is_out_of_flow() && c.style.box_style.float == Float::None && continues(c))
        .map(|c| count_tree_lines(&c.lines, &c.children))
        .sum()
}

fn find_baselines(lines: &[FragLine], children: &[Frag<'_>]) -> (Option<f32>, Option<f32>) {
    if !lines.is_empty() {
        return (lines.first().map(|l| l.baseline), lines.last().map(|l| l.baseline));
    }
    let (mut first, mut last) = (None, None);
    for c in children {
        if c.style.is_out_of_flow() || c.style.box_style.float != Float::None {
            continue;
        }
        let (cf, cl) = if continues(c) {
            let (sf, sl) = find_baselines(&c.lines, &c.children);
            (sf.map(|v| c.pos.y + c.border.top + c.padding.top + v), sl.map(|v| c.pos.y + c.border.top + c.padding.top + v))
        } else if c.size.height > 0.0 || c.first_baseline.is_some() {
            (c.first_baseline.map(|v| c.pos.y + v), c.last_baseline.map(|v| c.pos.y + v))
        } else {
            (None, None)
        };
        if first.is_none() {
            first = cf;
        }
        if cl.is_some() {
            last = cl;
        }
    }
    (first, last)
}

fn rel_dy(style: &ComputedStyle, cb_h: Option<f32>) -> f32 {
    let bs = &style.box_style;
    if bs.position != Position::Relative {
        return 0.0;
    }
    match (bs.pos.inset.top.resolve_opt(cb_h), bs.pos.inset.bottom.resolve_opt(cb_h)) {
        (Some(t), _) => t,
        (None, Some(b)) => -b,
        (None, None) => 0.0,
    }
}

/// CSS Overflow 4 §5.4: floats remaining visible inside a `line-clamp` container
/// are visually clipped to the container's block-end content edge (and clipped
/// portions do not contribute to scrollable overflow), while other edges stay unclipped.
pub(crate) fn clip_floats_at_block_end<'a>(
    children: &mut [Frag<'a>],
    abs: &mut Vec<AbsPending<'a>>,
    offset_y: f32,
    clip_y: f32,
    cb_h: Option<f32>,
) {
    for c in children.iter_mut() {
        // The painter clips in container coordinates. Preserve a transformed box's reference geometry.
        if c.style.is_out_of_flow() || c.style.box_style.has_transform() {
            continue;
        }
        let dy = rel_dy(&c.style, cb_h);
        if c.style.box_style.float != Float::None {
            if c.size.width <= 0.0 && c.size.height <= 0.0 && c.children.is_empty() && c.lines.is_empty() {
                continue;
            }
            let float_top = offset_y + c.pos.y + dy;
            if float_top >= clip_y - 0.01 {
                hide_child_into(c, abs);
                continue;
            }
            let avail = (clip_y - float_top).max(0.0);
            if c.size.height > avail + 0.01 {
                let over = c.size.height - avail;
                let padding_trim = (over - c.border.bottom).max(0.0).min(c.padding.bottom);
                if c.border.bottom > 0.0 {
                    let trim = over.min(c.border.bottom);
                    c.border.bottom -= trim;
                    Arc::make_mut(&mut c.style).box_style.border_width.bottom = c.border.bottom;
                }
                c.padding.bottom -= padding_trim;
                c.size.height = avail;
                c.flow_height = (avail - c.border.vertical() - c.padding.vertical()).max(0.0);
                c.margin.bottom = 0.0;
                Arc::make_mut(&mut c.style).box_style.overflow_y = Overflow::Clip;
            } else {
                let rem = (avail - c.size.height).max(0.0);
                if c.margin.bottom > rem {
                    c.margin.bottom = rem;
                }
                if c.flow_height > avail - c.border.top - c.padding.top + 0.01 {
                    c.flow_height = (avail - c.border.vertical() - c.padding.vertical()).max(0.0);
                    Arc::make_mut(&mut c.style).box_style.overflow_y = Overflow::Clip;
                }
            }
            continue;
        }
        if continues(c) {
            let child_off = offset_y + c.pos.y + dy;
            let child_cb_h = c.definite_height.then(|| (c.size.height - c.border.vertical() - c.padding.vertical()).max(0.0));
            let Frag { children: gc, abs: gabs, .. } = c;
            clip_floats_at_block_end(gc, gabs, child_off, clip_y, child_cb_h);
        }
    }
}

/// Clamps the laid-out content of a block `content_w` wide to the lines `clamp` allows; `limit`
/// is the content height an `auto` clamp fills. Returns the new content height, or `None` when
/// every line stays.
pub(crate) fn apply_line_clamp(ctx: &mut Ctx, inner: &mut Inner<'_>, style: &ComputedStyle, content_w: f32,
    clamp: &LineClamp, limit: f32) -> Option<f32> {
    apply_line_clamp_tabbed(ctx, inner, style, content_w, clamp, limit, None)
}

/// [`apply_line_clamp`] where `last_tabs` gives, for each of `inner`'s own lines, the index of its
/// last run ending in a tab stop: a justified block ellipsis expands only the separators after it.
pub(crate) fn apply_line_clamp_tabbed(
    ctx: &mut Ctx,
    inner: &mut Inner<'_>,
    style: &ComputedStyle,
    content_w: f32,
    clamp: &LineClamp,
    limit: f32,
    last_tabs: Option<&[Option<usize>]>,
) -> Option<f32> {
    let mut count_height = None;
    if let Some(n) = clamp.lines {
        let n = n as usize;
        let mut rem = n;
        count_height = if has_content_after(&inner.lines, &inner.children, &mut rem) {
            let mut cut = LineCut { ellipsis: clamp.ellipsis.as_deref(), last_tabs, keep: n, content_w, bottom: None };
            cut.walk(ctx, style, &mut inner.lines, &mut inner.children, &mut inner.abs, 0.0, 0.0, Collapse::default());
            if cut.bottom.is_some() {
                (inner.first_baseline, inner.last_baseline) = find_baselines(&inner.lines, &inner.children);
            }
            cut.bottom
        } else { None };
        // With an explicit auto and a count, the earlier of the two wins. The legacy box uses only its line count.
        let fills_block = style.box_style.line_clamp_auto()
            || style.box_style.ext.as_deref().and_then(|ext| ext.extra(makepad_web_css::PropId::MaxLines))
                .is_some_and(|s| s.split_ascii_whitespace().any(|kw| kw == "auto"));
        if !fills_block || style.box_style.misc.legacy_box || !limit.is_finite() || count_height.unwrap_or(inner.height) <= limit + crate::bfc::EPS {
            return count_height;
        }
    }
    if !limit.is_finite() { return None; }
    let mut finder = AutoFinder {
        limit,
        next_tok: 0,
        last_fit: None,
        ellipsis_tok: None,
        overflowed: false,
    };
    let trim_end = crate::text_box_trim::sides(style).1 && !style.inherited.writing_mode().is_vertical();
    finder.walk(ctx, &inner.lines, &inner.children, trim_end.then_some(style), 0.0, 0.0, Collapse::default());
    if !finder.overflowed {
        return count_height;
    }
    let mut cut = AutoCut {
        ellipsis: clamp.ellipsis.as_deref(),
        last_tabs,
        last_fit: finder.last_fit,
        ellipsis_tok: finder.ellipsis_tok,
        next_tok: 0,
        past_clamp: finder.last_fit.is_none(),
        bottom: 0.0,
    };
    cut.walk(
        ctx,
        style,
        &mut inner.lines,
        &mut inner.children,
        &mut inner.abs,
        0.0,
        0.0,
        Collapse::default(),
    );
    (inner.first_baseline, inner.last_baseline) = find_baselines(&inner.lines, &inner.children);
    Some(cut.bottom)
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
        (bs.display, bs.width, bs.misc_mut().legacy_box, bs.misc_mut().box_orient_vertical, bs.misc_mut().line_clamp) = (Display::FlowRoot, LengthOrAuto::px(30.0), true, true, n);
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
        assert_eq!(lines(&tight, 1), ["\u{2026}"], "an unbreakable full line is displaced for the ellipsis");
        let words = clamped(Some(1), vec![LayoutInputNode::text(2, "aa bb cc")]);
        assert_eq!(lines(&words, 1), ["aa\u{2026}"], "displacement cuts at a soft wrap opportunity");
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
        assert_eq!((lines(&tree, 2), lines(&tree, 6), lines(&tree, 8)), (vec!["aaaa".to_string(), "bbbb".into()], vec!["\u{2026}".to_string()], vec![]),
            "line 3 is beside the float, so the unbreakable word is displaced by the ellipsis");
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
            bs.misc_mut().std_line_clamp = Some(LineClamp { lines, ellipsis: ellipsis.map(Arc::from) });
            if let Some(h) = max_height {
                bs.limits_mut().max_height = LengthOrAuto::px(h);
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
        // `N auto`: whichever comes first, line N or the last line that fits.
        for (count, kept) in [(4, 3), (2, 2)] {
            let mut style = ComputedStyle::default();
            let bs = &mut style.box_style;
            (bs.display, bs.width) = (Display::FlowRoot, LengthOrAuto::px(30.0));
            (bs.misc_mut().std_line_clamp, bs.misc_mut().std_line_clamp_auto) = (Some(LineClamp { lines: Some(count), ellipsis: None }), true);
            bs.limits_mut().max_height = LengthOrAuto::px(40.0);
            Arc::make_mut(&mut style.inherited).font_size = 10.0;
            let text = vec![LayoutInputNode::text(2, "aaaa bbbb cccc dddd")];
            let tree = compute_layout(&LayoutInputNode::element(1, "div", style, text), Size::new(200.0, 200.0), &mut FixedTextMeasurer);
            assert_eq!(lines(&tree, 1).len(), kept, "line-clamp: {count} auto in 40px");
        }
    }

    #[test]
    fn line_clamp_vertical_writing_mode_and_block_ellipsis_string() {
        use makepad_web_css::{style_ext::InheritedExt, LineClamp, PropId};
        let run = |ellipsis: &str, vertical: bool| {
            let mut style = ComputedStyle::default();
            let bs = &mut style.box_style;
            (bs.display, bs.width) = (Display::FlowRoot, LengthOrAuto::px(30.0));
            bs.misc_mut().std_line_clamp = Some(LineClamp { lines: Some(2), ellipsis: Some(Arc::from(ellipsis)) });
            // A vertical box breaks its lines along its height, so it gets the same 30px line length.
            if vertical { bs.height = LengthOrAuto::px(30.0); }
            let inh = Arc::make_mut(&mut style.inherited);
            inh.font_size = 10.0;
            if vertical {
                let mut ext = InheritedExt::default();
                ext.set_extra(PropId::WritingMode, Some("vertical-rl".into()));
                inh.ext = Some(Arc::new(ext));
            }
            let text = vec![LayoutInputNode::text(2, "aaaa bbbb cccc dddd")];
            compute_layout(&LayoutInputNode::element(1, "div", style, text), Size::new(200.0, 200.0), &mut FixedTextMeasurer)
        };
        // A custom block-ellipsis string ends the last kept line, displacing content at a
        // soft wrap opportunity when it does not fit beside it.
        assert_eq!(lines(&run("+", false), 1), ["aaaa", "bbbb+"]);
        assert_eq!(lines(&run("[more]", false), 1), ["aaaa", "[more]"], "a wide string displaces the whole last line");
        // The clamp is a count of line boxes along the block axis whatever the writing mode:
        // the vertical container keeps two of its four columns and ends the second with the string.
        let vertical = lines(&run("+", true), 1);
        assert_eq!(vertical.len(), 2, "vertical-rl: two line boxes kept");
        assert!(vertical[1].ends_with('+'), "vertical-rl: the block ellipsis ends the last kept line");
    }

    #[test]
    fn clamp_needs_the_legacy_box() {
        let text = || vec![LayoutInputNode::text(2, "aaaa bbbb cccc dddd")];
        for (legacy_box, vertical) in [(false, true), (true, false), (false, false)] {
            let mut style = ComputedStyle::default();
            let bs = &mut style.box_style;
            (bs.display, bs.width, bs.misc_mut().legacy_box, bs.misc_mut().box_orient_vertical, bs.misc_mut().line_clamp) = (Display::FlowRoot, LengthOrAuto::px(30.0), legacy_box, vertical, Some(2));
            Arc::make_mut(&mut style.inherited).font_size = 10.0;
            let tree = compute_layout(&LayoutInputNode::element(1, "div", style, text()), Size::new(200.0, 200.0), &mut FixedTextMeasurer);
            assert_eq!(lines(&tree, 1).len(), 4, "legacy box {legacy_box}, vertical {vertical}: no clamp");
        }
    }

    #[test]
    fn ellipsis_fits_text_and_inline_fragments_in_the_container_font() {
        use makepad_web_css::{Overflow, TextOverflow, WhiteSpace};
        use makepad_web_types::Color;
        let layout = |width, overflow, text_overflow| {
            let mut style = ComputedStyle::default();
            style.box_style.display = Display::Block;
            style.box_style.overflow_x = overflow;
            style.box_style.misc_mut().text_overflow = text_overflow;
            let inh = Arc::make_mut(&mut style.inherited);
            inh.white_space = WhiteSpace::NoWrap;
            inh.font_size = 10.0;
            inh.color = Color::WHITE;
            let mut span = ComputedStyle::default();
            let inh = Arc::make_mut(&mut span.inherited);
            inh.font_size = 20.0;
            inh.white_space = WhiteSpace::NoWrap;
            let span = LayoutInputNode::element(2, "span", span, vec![LayoutInputNode::text(3, "é猫🦀Z")]);
            let root = LayoutInputNode::element(1, "div", style, vec![span]);
            compute_layout(&root, Size::new(width, 100.0), &mut FixedTextMeasurer)
        };
        for overflow in [Overflow::Clip, Overflow::Hidden, Overflow::Auto, Overflow::Scroll] {
            let tree = layout(43.0, overflow, TextOverflow::Ellipsis);
            let [LineItem::InlineBox { rect, .. }, LineItem::Text(text), LineItem::Text(mark)] =
                tree.nodes[0].lines[0].items.as_slice() else { panic!("expected a span, a prefix and an ellipsis") };
            assert_eq!(text.text, "é猫🦀");
            assert_eq!(text.rect.right(), 36.0);
            assert_eq!(rect.right(), text.rect.right());
            assert_eq!(tree.border_box(LayoutNodeId(2)).map(|r| r.width), Some(48.0));
            assert_eq!((mark.text.as_str(), mark.rect.x, mark.rect.width), ("…", 36.0, 6.0));
            assert_eq!((tree.fragment_font(mark).size_px, mark.color, tree.nodes[mark.owner].id), (10.0, Color::WHITE, Some(LayoutNodeId(2))));
            assert_eq!(tree.nodes[0].scroll_size().width, 48.0, "ellipsizing preserves layout overflow");
        }
        let narrow = layout(3.0, Overflow::Hidden, TextOverflow::Ellipsis);
        assert!(matches!(narrow.nodes[0].lines[0].items.as_slice(),
            [LineItem::InlineBox { .. }, LineItem::Text(c), LineItem::Text(e)]
            if c.text == "é" && e.text == "…"),
            "first grapheme on a line is clipped rather than ellipsed (CSS Overflow 4 §4.1)");
        for (width, overflow, text_overflow) in [
            (43.0, Overflow::Visible, TextOverflow::Ellipsis),
            (43.0, Overflow::Hidden, TextOverflow::Clip),
            (48.0, Overflow::Hidden, TextOverflow::Ellipsis),
        ] {
            let tree = layout(width, overflow, text_overflow);
            assert!(matches!(tree.nodes[0].lines[0].items.as_slice(),
                [LineItem::InlineBox { .. }, LineItem::Text(t)] if t.text == "é猫🦀Z"));
        }
    }

    #[test]
    fn ellipsis_replaces_a_straddling_atomic_inline_and_the_rest_of_its_line() {
        use makepad_web_css::{Overflow, TextOverflow, WhiteSpace};
        let mut style = ComputedStyle::default();
        style.box_style.overflow_x = Overflow::Hidden;
        style.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
        Arc::make_mut(&mut style.inherited).white_space = WhiteSpace::NoWrap;
        let mut atomic = ComputedStyle::default();
        atomic.box_style.display = Display::InlineBlock;
        atomic.box_style.width = LengthOrAuto::px(30.0);
        let root = LayoutInputNode::element(1, "div", style, vec![
            LayoutInputNode::text(2, "a"),
            LayoutInputNode::element(3, "span", atomic, vec![]),
            LayoutInputNode::text(4, "b"),
        ]);
        let tree = compute_layout(&root, Size::new(25.0, 100.0), &mut FixedTextMeasurer);
        assert!(matches!(tree.nodes[0].lines[0].items.as_slice(), [LineItem::Text(a), LineItem::Text(e)]
            if a.text == "a" && e.text == "…" && e.rect.x == a.rect.right()));
    }
}
