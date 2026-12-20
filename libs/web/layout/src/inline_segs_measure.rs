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
    pub(crate) trim: crate::text_hang::SpacingTrim,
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
    let strut = style.inherited.ext.as_ref().and_then(|e| e.font_metrics.as_ref())
        .map_or(m, |metrics| metrics.apply(font.size_px, m));
    let line = style.inherited.line_height_px(strut.line_height);
    let half = (line - (strut.ascent + strut.descent)) / 2.0;
    FontInfo { font, font_id, autospace: autospace::parse_text_autospace(&style.box_style, &style.inherited),
        trim: crate::text_hang::SpacingTrim::from_style(style),
        hang: crate::text_hang::Hang::from_style(style), ascent: m.ascent, descent: m.descent, above: strut.ascent + half, below: strut.descent + half }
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

    /// A variant run keeps the line strut of its source font.
    pub(crate) fn variant_font(&mut self, ctx: &mut Ctx, source: usize, small_caps: bool) -> usize {
        let mut info = self.out.fonts[source].clone();
        let f = &info.font;
        let (size, tracking) = if small_caps { (f.size_px * 0.8, f.letter_spacing) } else { (f.size_px, 0.0) };
        info.font_id = ctx.fonts.intern_parts(&f.families, size, f.weight, f.italic, tracking, f.word_spacing);
        info.font = ctx.fonts.arc(info.font_id);
        if small_caps {
            let metrics = ctx.measurer.font_metrics(&info.font);
            (info.ascent, info.descent) = (metrics.ascent, metrics.descent);
        }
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
        let (font_spec, text) = (&self.out.fonts[font].font, &self.out.buf[start..end]);
        let width = match self.combine {
            Some(combine) => crate::text_combine::measure(&mut *ctx.measurer, font_spec, text, combine),
            None => ctx.measurer.measure_width(font_spec, text),
        };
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
            trimmed: false,
            trim_at_wrap: None,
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
            trimmed: false,
            trim_at_wrap: None,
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
            trimmed: false,
            trim_at_wrap: None,
        });
    }
}
