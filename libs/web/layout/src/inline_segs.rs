//! Inline segmentation: the inline items of a block cut into measured
//! segments between break opportunities, cached on the box.

use crate::bfc::{box_edges, outer_intrinsic_widths, Ctx};
use crate::box_tree::{BoxNode, InlineItem};
use crate::line_break::{break_class, BreakClass};
use makepad_web_css::{ComputedStyle, Hyphens, OverflowWrap, TextTransform, TextWrap, WhiteSpace, WordBreak};
use makepad_web_types::FontSpec;
use std::rc::Rc;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SegKind {
    Word,
    Space,
    Open,
    Close,
    Atomic,
    Float,
    Break,
    OutOfFlow,
}

/// No splitting inside a word.
pub(crate) const SPLIT_NONE: u8 = 0;
/// On a space: a tab. Its width is the distance to its stop, not its text's, so it ends its text run.
pub(crate) const SPLIT_TAB: u8 = 4;
/// A word too long for an empty line is split (`overflow-wrap`).
pub(crate) const SPLIT_OVERFLOW: u8 = 1;
/// A word is split wherever the line ends (`word-break: break-all`).
pub(crate) const SPLIT_ALL: u8 = 2;

pub(crate) struct Seg {
    pub(crate) kind: SegKind,
    /// Index of the inline item the segment comes from.
    pub(crate) item: usize,
    /// The text, as a range of `Segs::buf`.
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) width: f32,
    pub(crate) font: usize,
    pub(crate) break_before: bool,
    pub(crate) break_after: bool,
    /// White space that does not collapse.
    pub(crate) preserved: bool,
    pub(crate) split: u8,
    /// Past `end` when a soft hyphen follows the word: `buf[end..hyphen_end]`
    /// is the hyphen to show if the line breaks here (CSS Text 3 §6.1).
    pub(crate) hyphen_end: usize,
}

impl Seg {
    pub(crate) fn marker(kind: SegKind, item: usize, font: usize) -> Seg {
        Seg {
            kind,
            item,
            start: 0,
            end: 0,
            width: 0.0,
            font,
            break_before: false,
            break_after: false,
            preserved: false,
            split: SPLIT_NONE,
            hyphen_end: 0,
        }
    }
}

/// Whether lines may wrap at the break opportunities of `style`'s text.
pub(crate) fn wraps(style: &ComputedStyle) -> bool {
    style.inherited.white_space.wraps() && style.inherited.text_wrap != TextWrap::NoWrap
}

pub(crate) struct FontInfo {
    pub(crate) font: FontSpec,
    pub(crate) ascent: f32,
    pub(crate) descent: f32,
    /// Ascent and descent with the half-leading of the line height added.
    pub(crate) above: f32,
    pub(crate) below: f32,
}

pub(crate) fn font_info(ctx: &mut Ctx, style: &ComputedStyle) -> FontInfo {
    let font = style.inherited.font();
    let m = ctx.measurer.font_metrics(&font);
    let line = style.inherited.line_height_px(m.line_height);
    let half = (line - (m.ascent + m.descent)) / 2.0;
    FontInfo { font, ascent: m.ascent, descent: m.descent, above: m.ascent + half, below: m.descent + half }
}

/// The measured inline content of one block container.
pub(crate) struct Segs {
    pub(crate) segs: Vec<Seg>,
    /// The text of all words and spaces, after collapsing and transforms.
    pub(crate) buf: String,
    /// `fonts[0]` is the container's own font (the strut).
    pub(crate) fonts: Vec<FontInfo>,
}

pub(crate) struct SegBuilder {
    pub(crate) out: Segs,
    /// The last thing on the line is a collapsible space, or the line is
    /// empty: a collapsible space that follows is removed.
    pub(crate) prev_space: bool,
    /// The width of the words and spaces since the last forced break: where the next tab starts.
    pub(crate) line_x: f32,
    /// The class of the character before, when the next one continues its word.
    pub(crate) prev: Option<BreakClass>,
    /// Whether the innermost box that holds both that character and the next one wraps its lines.
    pub(crate) wraps_between: bool,
}

/// How far a tab at `x` reaches: to the first multiple of `stop` at least half a `ch` away (CSS
/// Text 3 §4.2). O(1) for any stop; a stop too small to count in `f32` leaves the half `ch`.
fn tab_advance(x: f32, stop: f32, half_ch: f32) -> f32 {
    let advance = ((x + half_ch) / stop).ceil() * stop - x;
    if advance.is_finite() { advance.max(0.0) } else { half_ch.max(0.0) }
}

impl SegBuilder {
    pub(crate) fn end_word(
        &mut self,
        ctx: &mut Ctx,
        word: &mut Option<usize>,
        item: usize,
        font: usize,
        break_after: bool,
        split: u8,
    ) {
        let Some(start) = word.take() else {
            return;
        };
        let end = self.out.buf.len();
        let width = ctx.measurer.measure_width(&self.out.fonts[font].font, &self.out.buf[start..end]);
        self.line_x += width;
        self.out.segs.push(Seg {
            kind: SegKind::Word,
            item,
            start,
            end,
            width,
            font,
            break_before: false,
            break_after,
            preserved: false,
            split,
            hyphen_end: 0,
        });
    }

    /// A forced line break: the next line's tab stops count from its start.
    pub(crate) fn push_break(&mut self, item: usize, font: usize) {
        self.out.segs.push(Seg::marker(SegKind::Break, item, font));
        (self.prev_space, self.line_x, self.prev) = (true, 0.0, None);
    }

    /// One space of `width`. A `split` of `SPLIT_TAB` keeps it a segment of its own.
    fn push_space(&mut self, item: usize, font: usize, width: f32, ws: WhiteSpace, wraps: bool, split: u8) {
        let at = self.out.buf.len();
        self.out.buf.push(' ');
        self.line_x += width;
        self.prev = None;
        let preserved = !ws.collapses_spaces();
        if split == SPLIT_NONE && preserved && ws != WhiteSpace::BreakSpaces {
            if let Some(last) = self.out.segs.last_mut() {
                if last.kind == SegKind::Space && last.preserved && last.item == item && last.end == at && last.split == SPLIT_NONE {
                    last.end = self.out.buf.len();
                    last.width += width;
                    return;
                }
            }
        }
        self.out.segs.push(Seg {
            kind: SegKind::Space,
            item,
            start: at,
            end: self.out.buf.len(),
            width,
            font,
            break_before: false,
            break_after: wraps,
            preserved,
            split,
            hyphen_end: 0,
        });
    }

    pub(crate) fn push_text(&mut self, ctx: &mut Ctx, item: usize, text: &str, style: &ComputedStyle, font: usize) {
        let inh = &style.inherited;
        let ws = inh.white_space;
        let (collapse, keep_newlines, wraps) = (ws.collapses_spaces(), ws.preserves_newlines(), wraps(style));
        let split = if inh.word_break == WordBreak::BreakAll {
            SPLIT_ALL
        } else if inh.word_break == WordBreak::BreakWord || inh.overflow_wrap != OverflowWrap::Normal {
            SPLIT_OVERFLOW
        } else {
            SPLIT_NONE
        };
        let space_width = ctx.measurer.measure_width(&self.out.fonts[font].font, " ");
        // The distance between tab stops; `None` gives a tab no width.
        let stop = inh.tab_size.stop(space_width);
        let mut word: Option<usize> = None;
        let keep_all = inh.word_break == WordBreak::KeepAll;
        let mut capitalize = true;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\n' && keep_newlines {
                self.end_word(ctx, &mut word, item, font, false, split);
                self.push_break(item, font);
                capitalize = true;
                continue;
            }
            if matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c') {
                self.end_word(ctx, &mut word, item, font, false, split);
                capitalize = true;
                if collapse {
                    if !self.prev_space {
                        self.push_space(item, font, space_width, ws, wraps, SPLIT_NONE);
                        self.prev_space = true;
                    }
                } else if ch != '\t' {
                    self.push_space(item, font, space_width, ws, wraps, SPLIT_NONE);
                } else if let Some(stop) = stop {
                    // One segment whatever the stop: a tab is never spelled out as spaces.
                    let half_ch = ctx.measurer.measure_width(&self.out.fonts[font].font, "0") / 2.0;
                    self.push_space(item, font, tab_advance(self.line_x, stop, half_ch), ws, wraps, SPLIT_TAB);
                }
                continue;
            }
            if ch == '\u{AD}' {
                // A soft hyphen is never measured or painted. Unless
                // `hyphens: none`, the word may end a line here, showing
                // U+2010 (or `-` in a font without it).
                if wraps && inh.hyphens != Hyphens::None && word.is_some() {
                    self.end_word(ctx, &mut word, item, font, false, split);
                    let wide = ctx.measurer.measure_width(&self.out.fonts[font].font, "\u{2010}") > 0.0;
                    self.out.buf.push(if wide { '\u{2010}' } else { '-' });
                    if let Some(seg) = self.out.segs.last_mut() {
                        seg.hyphen_end = self.out.buf.len();
                    }
                }
                continue;
            }
            if ch == '\u{200B}' {
                // A zero-width space: only a break opportunity.
                self.end_word(ctx, &mut word, item, font, wraps, split);
                self.prev = None;
                continue;
            }
            // Between two characters of a word, their line breaking classes decide (UAX #14).
            let class = if keep_all { break_class(ch).keep_all() } else { break_class(ch) };
            if self.wraps_between && self.prev.is_some_and(|prev| prev.breaks_before(class)) {
                if word.is_some() {
                    self.end_word(ctx, &mut word, item, font, true, split);
                } else if let Some(seg) = self.out.segs.iter_mut().rev().find(|s| s.kind != SegKind::Open) {
                    // The word before ended with its inline item: the break goes before the boxes that open here.
                    seg.break_after = true;
                }
            }
            (self.prev, self.wraps_between) = (Some(class), wraps);
            let start = *word.get_or_insert(self.out.buf.len());
            match inh.text_transform {
                TextTransform::Uppercase => self.out.buf.extend(ch.to_uppercase()),
                TextTransform::Lowercase => self.out.buf.extend(ch.to_lowercase()),
                TextTransform::Capitalize if capitalize => self.out.buf.extend(ch.to_uppercase()),
                _ => self.out.buf.push(ch),
            }
            capitalize = false;
            self.prev_space = false;
            let hyphen = ch == '-'
                && self.out.buf.len() - start > 1
                && chars.peek().is_some_and(|n| n.is_alphabetic());
            // `break-spaces` breaks after every preserved space; U+3000 is one that is not collapsed.
            if wraps && (hyphen || (ch == '\u{3000}' && ws == WhiteSpace::BreakSpaces)) {
                self.end_word(ctx, &mut word, item, font, true, split);
            }
        }
        self.end_word(ctx, &mut word, item, font, false, split);
    }
}

pub(crate) fn segments(ctx: &mut Ctx, b: &BoxNode<'_>) -> Rc<Segs> {
    if let Some(s) = b.segs.borrow().as_ref() {
        return s.clone();
    }
    let mut sb = SegBuilder {
        out: Segs { segs: Vec::new(), buf: String::new(), fonts: vec![font_info(ctx, &b.style)] },
        prev_space: true,
        line_x: 0.0,
        prev: None,
        wraps_between: false,
    };
    // The styles of the open inline boxes, with their fonts.
    let mut stack: Vec<(&Arc<ComputedStyle>, usize)> = vec![(&b.style, 0)];
    for (i, item) in b.inline.iter().enumerate() {
        let top = stack[stack.len() - 1];
        match item {
            InlineItem::Text { text, style, .. } => {
                let font = if Arc::ptr_eq(style, top.0) {
                    top.1
                } else {
                    sb.out.fonts.push(font_info(ctx, style));
                    sb.out.fonts.len() - 1
                };
                sb.push_text(ctx, i, text, style, font);
            }
            InlineItem::Open { style, .. } => {
                sb.out.fonts.push(font_info(ctx, style));
                let font = sb.out.fonts.len() - 1;
                stack.push((style, font));
                sb.out.segs.push(Seg::marker(SegKind::Open, i, font));
            }
            InlineItem::Close => {
                if stack.len() > 1 {
                    stack.pop();
                    sb.out.segs.push(Seg::marker(SegKind::Close, i, top.1));
                    sb.wraps_between = wraps(stack[stack.len() - 1].0);
                }
            }
            InlineItem::Atomic(_) => {
                let wraps = wraps(top.0);
                let mut seg = Seg::marker(SegKind::Atomic, i, top.1);
                seg.break_before = wraps;
                seg.break_after = wraps;
                sb.out.segs.push(seg);
                (sb.prev_space, sb.prev) = (false, None);
            }
            InlineItem::Float(_) => sb.out.segs.push(Seg::marker(SegKind::Float, i, top.1)),
            InlineItem::OutOfFlow(_) => sb.out.segs.push(Seg::marker(SegKind::OutOfFlow, i, top.1)),
            InlineItem::Break => sb.push_break(i, top.1),
        }
    }
    let segs = Rc::new(sb.out);
    *b.segs.borrow_mut() = Some(segs.clone());
    segs
}

/// Min-content and max-content widths of inline content.
pub(crate) fn intrinsic_inline(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    let segs = segments(ctx, b);
    let (mut min, mut max) = (0.0f32, 0.0f32);
    // Widths since the last break opportunity and since the last forced
    // break, each with its trailing collapsible space.
    let (mut chunk, mut chunk_space) = (0.0f32, 0.0f32);
    let (mut line, mut line_space) = (0.0f32, 0.0f32);
    // The right edge of each open inline box, counted where the box closes.
    let mut open_right: Vec<f32> = Vec::new();
    for seg in &segs.segs {
        if seg.kind == SegKind::Break {
            min = min.max(chunk - chunk_space);
            max = max.max(line - line_space);
            (chunk, chunk_space, line, line_space) = (0.0, 0.0, 0.0, 0.0);
            continue;
        }
        if seg.break_before {
            min = min.max(chunk - chunk_space);
            (chunk, chunk_space) = (0.0, 0.0);
        }
        let (lo, hi) = match (seg.kind, &b.inline[seg.item]) {
            (SegKind::Word | SegKind::Space, _) => (seg.width, seg.width),
            (SegKind::Open, InlineItem::Open { style, .. }) => {
                let e = box_edges(style, 0.0);
                open_right.push(e.margin.right + e.border.right + e.padding.right);
                let w = e.margin.left + e.border.left + e.padding.left;
                (w, w)
            }
            (SegKind::Close, _) => {
                let w = open_right.pop().unwrap_or(0.0);
                (w, w)
            }
            (SegKind::Float, InlineItem::Float(child)) | (SegKind::Atomic, InlineItem::Atomic(child)) => outer_intrinsic_widths(ctx, child),
            _ => continue,
        };
        chunk += lo;
        line += hi;
        if seg.kind == SegKind::Space && !seg.preserved {
            (chunk_space, line_space) = (lo, hi);
        } else if !matches!(seg.kind, SegKind::Open | SegKind::Close) {
            (chunk_space, line_space) = (0.0, 0.0);
        }
        if seg.hyphen_end > seg.end {
            let hyphen = &segs.buf[seg.end..seg.hyphen_end];
            min = min.max(chunk + ctx.measurer.measure_width(&segs.fonts[seg.font].font, hyphen));
            (chunk, chunk_space) = (0.0, 0.0);
        }
        if seg.break_after {
            min = min.max(chunk - chunk_space);
            (chunk, chunk_space) = (0.0, 0.0);
        }
    }
    (min.max(chunk - chunk_space), max.max(line - line_space))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_types::{FixedTextMeasurer, Size};

    #[test]
    fn cjk_words_and_preserved_spaces_wrap_at_their_own_breaks() {
        let lines = |text, ws, wb| {
            let mut style = ComputedStyle::default();
            let inh = Arc::make_mut(&mut style.inherited);
            inh.white_space = ws;
            inh.word_break = wb;
            inh.font_size = 10.0;
            let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, text)]);
            let tree = compute_layout(&root, Size::new(12.0, 100.0), &mut FixedTextMeasurer);
            tree.nodes[0].lines.iter().map(|line| {
                line.items.iter().filter_map(|item| match item {
                    LineItem::Text(t) => Some(t.text.as_str()),
                    _ => None,
                }).collect::<String>()
            }).collect::<Vec<_>>()
        };
        assert_eq!(lines("漢字文", WhiteSpace::Normal, WordBreak::Normal), ["漢字", "文"]);
        assert_eq!(lines("漢字文 四", WhiteSpace::Normal, WordBreak::KeepAll), ["漢字文", "四"]);
        assert_eq!(lines("漢字(文", WhiteSpace::Normal, WordBreak::Normal), ["漢字", "(文"], "no break after opening punctuation");
        assert_eq!(lines("漢字文、四", WhiteSpace::Normal, WordBreak::Normal), ["漢字", "文、", "四"], "none before closing punctuation");
        assert_eq!(lines("ab\u{2010}c d", WhiteSpace::Normal, WordBreak::Normal), ["ab\u{2010}", "c", "d"], "a break after a hyphen (BA)");
        assert_eq!(lines("ab\u{2011}c", WhiteSpace::Normal, WordBreak::Normal), ["ab\u{2011}c"], "none at a non-breaking hyphen (GL)");
        assert_eq!(lines("a\tb", WhiteSpace::BreakSpaces, WordBreak::Normal), ["a ", "b"],
            "a tab is one character: the line may break after it, never inside it");
        assert_eq!(lines("a   b", WhiteSpace::PreWrap, WordBreak::Normal), ["a   ", "b"]);
    }

    #[test]
    fn tab_size_sets_the_stop() {
        use makepad_web_css::TabSize;
        // The x of the `b` of "a\tb" in a 10px font, whose space is 6px wide.
        let after_tab = |tab_size, letter_spacing| {
            let mut style = ComputedStyle::default();
            let inh = Arc::make_mut(&mut style.inherited);
            (inh.white_space, inh.font_size, inh.tab_size, inh.letter_spacing) = (WhiteSpace::Pre, 10.0, tab_size, letter_spacing);
            let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, "a\tb")]);
            let tree = compute_layout(&root, Size::new(400.0, 100.0), &mut FixedTextMeasurer);
            let end = tree.nodes[0].lines[0].items.iter().filter_map(|item| match item {
                LineItem::Text(t) => Some(t.rect.right()),
                _ => None,
            }).fold(0.0, f32::max);
            end - (6.0 + letter_spacing)
        };
        assert_eq!(after_tab(TabSize::default(), 0.0), 48.0, "the initial stop is 8 spaces");
        assert_eq!(after_tab(TabSize::Spaces(4.0), 0.0), 24.0);
        assert_eq!(after_tab(TabSize::Px(13.0), 0.0), 13.0, "a length stop is exact");
        assert_eq!(after_tab(TabSize::Px(8.0), 0.0), 16.0, "a stop under half a ch away is skipped");
        assert_eq!(after_tab(TabSize::Px(0.0), 0.0), 6.0);
        assert_eq!(after_tab(TabSize::Spaces(0.0), 0.0), 6.0, "a zero stop gives the tab no width");
        assert_eq!(after_tab(TabSize::Spaces(2.0), 1.0), 14.0, "a spaced `a`, then one spaced space to the stop");
        assert_eq!(after_tab(TabSize::Spaces(2.5), 0.0), 15.0, "a fractional count is not rounded to whole spaces");
        assert_eq!(after_tab(TabSize::Px(1.0), 0.0), 9.0, "a stop under half a ch wide: the first one half a ch away");
        assert_eq!(after_tab(TabSize::Px(f32::MIN_POSITIVE), 0.0), 9.0);
    }

    #[test]
    fn a_tab_is_one_segment_whatever_its_stop() {
        use makepad_web_css::{TabSize, MAX_TAB_STOP};
        // Three lines of tabs in a `pre`: the stops, the segments and the text never grow with `tab-size`.
        let build = |tab_size, text: &str| {
            let mut style = ComputedStyle::default();
            let inh = Arc::make_mut(&mut style.inherited);
            (inh.white_space, inh.font_size, inh.tab_size) = (WhiteSpace::Pre, 10.0, tab_size);
            let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, text)]);
            let tree = compute_layout(&root, Size::new(400.0, 100.0), &mut FixedTextMeasurer);
            tree.nodes[0].lines.iter().map(|line| {
                let text: String = line.items.iter().filter_map(|item| match item {
                    LineItem::Text(t) => Some(t.text.as_str()),
                    _ => None,
                }).collect();
                let right = line.items.iter().filter_map(|item| match item {
                    LineItem::Text(t) => Some(t.rect.right()),
                    _ => None,
                }).fold(0.0, f32::max);
                (text, right)
            }).collect::<Vec<_>>()
        };
        for huge in [1e30, f32::MAX] {
            let lines = build(TabSize::Spaces(huge), "a\tb\n\t\tc");
            assert_eq!(lines[0], ("a b".to_string(), MAX_TAB_STOP + 6.0), "tab-size {huge}: one space of text, clamped");
            assert_eq!(lines[1], ("  c".to_string(), 2.0 * MAX_TAB_STOP + 6.0), "each tab reaches the next stop");
        }
        let lines = build(TabSize::Spaces(4.0), "ab\tc\nd\te");
        assert_eq!((lines[0].1, lines[1].1), (30.0, 30.0), "stops count from the start of each line");
    }
}
