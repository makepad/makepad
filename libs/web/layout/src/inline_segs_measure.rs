//! Inline segment measuring: the fonts of a block's inline items, and the `SegBuilder`
//! steps that close a measured word, a space (tab and full-width included) or a break.
#![forbid(unsafe_code)]

use crate::bfc::Ctx;
use crate::inline_segs::*;
use makepad_web_css::ComputedStyle;
use makepad_web_types::FontSpec;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct FontInfo {
    /// Shared with the layout's [`crate::font_cache::FontSpecCache`]; `font_id` is its id.
    pub(crate) font: Arc<FontSpec>,
    pub(crate) font_id: u32,
    pub(crate) autospace: autospace::AutoSpaceFlags,
    pub(crate) hang: crate::text_hang::Hang,
    pub(crate) ascent: f32,
    pub(crate) descent: f32,
    /// Ascent and descent with the half-leading of the line height added.
    pub(crate) above: f32,
    pub(crate) below: f32,
}

pub(crate) fn font_info(ctx: &mut Ctx, style: &ComputedStyle) -> FontInfo {
    let font_id = ctx.fonts.intern_style(style);
    let font = ctx.fonts.arc(font_id);
    let m = ctx.measurer.font_metrics(&font);
    let line = style.inherited.line_height_px(m.line_height);
    let half = (line - (m.ascent + m.descent)) / 2.0;
    FontInfo { font, font_id, autospace: autospace::parse_text_autospace(&style.box_style, &style.inherited),
        hang: crate::text_hang::Hang::from_style(style), ascent: m.ascent, descent: m.descent, above: m.ascent + half, below: m.descent + half }
}

impl SegBuilder {
    /// When a non-wrapping continuation preserves the remaining spaces, an
    /// inline's collapsed space in the middle of the sequence cannot end it.
    pub(crate) fn continue_preserved_spaces(&mut self) {
        for seg in self.out.segs.iter_mut().rev() {
            match seg.kind {
                SegKind::Space if !seg.after_zwsp => {
                    if !seg.preserved { seg.break_after = false; }
                }
                SegKind::Open | SegKind::Close | SegKind::Bidi => {}
                _ => break,
            }
        }
    }

    /// Only relax keep-all for paragraphs without an ordinary internal wrap
    /// opportunity. Otherwise even a narrow measure retains the word boundaries.
    pub(crate) fn resolve_keep_all_breaks(&mut self) {
        if self.keep_all_breaks.is_empty() { return; }
        let mut start = 0;
        let mut candidates = self.keep_all_breaks.iter().copied().peekable();
        for paragraph in self.out.segs.split_mut(|s| s.kind == SegKind::Break) {
            let end = start + paragraph.len();
            let last = paragraph.iter().rposition(|s| matches!(s.kind, SegKind::Word | SegKind::Atomic));
            let allow = last.is_some_and(|last| !paragraph[..last].iter().any(|s| s.break_after)
                && !paragraph[..=last].iter().any(|s| s.break_before));
            while let Some(i) = candidates.next_if(|&i| i < end) {
                if allow { paragraph[i - start].keep_all_fallback_after = true; }
            }
            start = end + 1;
        }
    }

    /// Keep a cursive run in the same face with its connections intact.
    pub(crate) fn untracked_font(&mut self, ctx: &mut Ctx, source: usize) -> usize {
        let mut info = self.out.fonts[source].clone();
        let f = &info.font;
        info.font_id = ctx.fonts.intern_parts(&f.families, f.size_px, f.weight, f.italic, 0.0, f.word_spacing);
        info.font = ctx.fonts.arc(info.font_id);
        let id = self.out.fonts.len();
        self.out.fonts.push(info);
        id
    }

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
            after_first_line: self.after_first_line,
            kind: SegKind::Word,
            item,
            start,
            end,
            width,
            font,
            break_before: false,
            break_after,
            ov_break_depth: 0,
            keep_all_fallback_after: false,
            overflow_min_break_after: false,
            preserved: false,
            hang_uncond: false,
            hang_cond: false,
            after_zwsp: false,
            split,
            tab_stop: 0.0,
            hyphen_start: 0, hyphen_end: 0,
            seg_break: false, continues_bidi_paragraph: false,
            expanded: false,
            intrinsic_hang: 0.0,
            autospace_before: 0.0,
            autospace_barrier_after: false,
        });
    }

    /// A forced line break: the next line's tab stops count from its start.
    pub(crate) fn push_break(&mut self, item: usize, font: usize, seg_break: bool) {
        self.drop_edge_separators();
        self.drop_terminal_hyphen();
        let mut s = Seg::marker(SegKind::Break, item, font);
        s.after_first_line = self.after_first_line;
        s.seg_break = seg_break;
        self.out.segs.push(s);
        (self.prev_space, self.line_x, self.prev, self.prev_char, self.prev_was_zwsp, self.pending_seg_break, self.capitalize, self.prev_hyphen) =
            (true, 0.0, None, None, false, None, true, false);
    }

    /// Discards immediately preceding collapsible white space before a `discard-before` box.
    pub(crate) fn discard_preceding_collapsible(&mut self) {
        let mut drop_idx = Vec::new();
        for (idx, seg) in self.out.segs.iter().enumerate().rev() {
            match seg.kind {
                SegKind::Space if !seg.preserved => drop_idx.push(idx),
                SegKind::Open | SegKind::Close | SegKind::OutOfFlow | SegKind::Bidi => {}
                _ => break,
            }
        }
        for idx in drop_idx {
            let s = &mut self.out.segs[idx];
            self.line_x -= s.width;
            s.start = s.end;
            s.width = 0.0;
            s.break_after = false;
        }
        self.pending_seg_break = None;
    }

    /// One space of `width`. A `split` of `SPLIT_TAB` keeps it a segment of its own.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_space(
        &mut self,
        item: usize,
        font: usize,
        width: f32,
        preserved: bool,
        is_pre_wrap: bool,
        is_break_spaces: bool,
        wraps: bool,
        split: u8,
        tab_stop: f32,
        after_zwsp: bool,
    ) {
        let at = self.out.buf.len();
        self.out.buf.push(' ');
        self.line_x += width;
        self.prev = None;
        self.prev_hyphen = false;
        let hang_cond = preserved && is_pre_wrap;
        if split == SPLIT_NONE && preserved && !is_break_spaces && !after_zwsp {
            if let Some(last) = self.out.segs.last_mut() {
                if last.kind == SegKind::Space
                    && last.preserved
                    && last.hang_cond == hang_cond
                    && !last.hang_uncond
                    && !last.after_zwsp
                    && last.font == font
                    && last.item == item
                    && last.end == at
                    && last.split == SPLIT_NONE
                {
                    last.end = self.out.buf.len();
                    last.width += width;
                    return;
                }
            }
        }
        self.out.segs.push(Seg {
            after_first_line: self.after_first_line,
            kind: SegKind::Space,
            item,
            start: at,
            end: self.out.buf.len(),
            width,
            font,
            break_before: false,
            break_after: wraps,
            ov_break_depth: 0,
            keep_all_fallback_after: false,
            overflow_min_break_after: false,
            preserved,
            hang_uncond: false,
            hang_cond,
            after_zwsp,
            split,
            tab_stop,
            hyphen_start: 0, hyphen_end: 0,
            seg_break: false, continues_bidi_paragraph: false,
            expanded: false,
            intrinsic_hang: 0.0,
            autospace_before: 0.0,
            autospace_barrier_after: false,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_fullwidth_space(
        &mut self,
        ctx: &mut Ctx,
        item: usize,
        font: usize,
        is_pre_wrap: bool,
        wraps: bool,
        preserved: bool,
        after_zwsp: bool,
    ) {
        let at = self.out.buf.len();
        self.out.buf.push('\u{3000}');
        let end = self.out.buf.len();
        let w = ctx.measurer.measure_width(&self.out.fonts[font].font, &self.out.buf[at..end]);
        self.line_x += w;
        self.prev = None;
        self.prev_hyphen = false;
        self.out.segs.push(Seg {
            after_first_line: self.after_first_line,
            kind: SegKind::Space,
            item,
            start: at,
            end,
            width: w,
            font,
            break_before: false,
            break_after: wraps,
            ov_break_depth: 0,
            keep_all_fallback_after: false,
            overflow_min_break_after: false,
            preserved,
            hang_uncond: false,
            hang_cond: preserved && is_pre_wrap,
            after_zwsp,
            split: SPLIT_NONE,
            tab_stop: 0.0,
            hyphen_start: 0, hyphen_end: 0,
            seg_break: false, continues_bidi_paragraph: false,
            expanded: false,
            intrinsic_hang: 0.0,
            autospace_before: 0.0,
            autospace_barrier_after: false,
        });
    }
}
