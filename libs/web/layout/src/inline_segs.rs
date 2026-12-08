//! Inline segmentation: the inline items of a block cut into measured
//! segments between break opportunities, cached on the box.
#![forbid(unsafe_code)]

#[path = "text_autospace.rs"]
pub(crate) mod autospace;

use crate::bfc::Ctx;
use crate::box_tree::{BoxNode, InlineItem};
pub(crate) use crate::inline_intrinsic::{intrinsic_inline, intrinsic_inline_with_height};
pub(crate) use crate::inline_segs_measure::{font_info, FontInfo};
use crate::line_break::{
    break_class_opts, is_cjk_seg_break_punct, is_default_ignorable, is_forced_break_char,
    is_other_space_separator, is_segment_break_removable, is_word_separator, is_zero_width_format,
    next_grapheme_end, BreakClass,
};
use crate::text_transform::{
    apply_text_transform, has_full_width, white_space_trim_flags, TRIM_AFTER,
    TRIM_BEFORE, TRIM_INNER,
};
use makepad_web_css::{ComputedStyle, Hyphens, OverflowWrap, TextWrap, WhiteSpace, WordBreak};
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
    Bidi,
}

/// No splitting inside a word.
pub(crate) const SPLIT_NONE: u8 = 0;
/// A word too long for an empty line is split (`overflow-wrap: break-word`; does not affect min-content).
pub(crate) const SPLIT_OVERFLOW: u8 = 1;
/// A word too long for an empty line is split AND affects min-content (`overflow-wrap: anywhere`, `word-break: break-word`).
pub(crate) const SPLIT_OVERFLOW_MIN: u8 = 3;
/// On a space: a tab. Its width is the distance to its stop, not its text's, so it ends its text run.
pub(crate) const SPLIT_TAB: u8 = 4;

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
    /// An overflow-only break opportunity after this segment, by rank: `0` for none, `1` for
    /// LCA `overflow-wrap: break-word|anywhere` or `word-break: break-word` between
    /// `white-space: nowrap` spans, `d` for a break inside `d` nested `wrap-inside: avoid`
    /// boxes. A line takes the lowest rank that fits.
    pub(crate) ov_break_depth: u8,
    /// True when `ov_break_depth` also participates in min-content sizing (`anywhere`/`break-word`).
    pub(crate) overflow_min_break_after: bool,
    /// White space that does not collapse.
    pub(crate) preserved: bool,
    /// Space that hangs unconditionally at line ends (other space separators under non-pre/non-break-spaces).
    pub(crate) hang_uncond: bool,
    /// Space that hangs unconditionally on soft wraps and conditionally on forced/last line ends (`pre-wrap`).
    pub(crate) hang_cond: bool,
    /// True when a preserved space immediately follows a `\u{200B}` soft break opportunity.
    pub(crate) after_zwsp: bool,
    pub(crate) split: u8,
    /// Tab stop distance when `split == SPLIT_TAB` (0.0 otherwise).
    pub(crate) tab_stop: f32,
    /// End of the soft-hyphen replacement in the text buffer, or zero when absent.
    /// An empty replacement ends at `end` and still provides a discretionary break.
    pub(crate) hyphen_end: usize,
    /// True when `kind == SegKind::Break` came from a text segment break (`\n`), not `<br>`.
    pub(crate) seg_break: bool,
    /// A separator synthesized by word-space-transform at a discretionary break.
    pub(crate) expanded: bool,
    /// Glyph advance excluded from intrinsic sizing, restored when placing the run.
    pub(crate) intrinsic_hang: f32,
    pub(crate) autospace_before: f32,
    pub(crate) autospace_barrier_after: bool,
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
            ov_break_depth: 0,
            overflow_min_break_after: false,
            preserved: false,
            hang_uncond: false,
            hang_cond: false,
            after_zwsp: false,
            split: SPLIT_NONE,
            tab_stop: 0.0,
            hyphen_end: 0,
            seg_break: false,
            expanded: false,
            intrinsic_hang: 0.0,
            autospace_before: 0.0,
            autospace_barrier_after: false,
        }
    }
}

/// Whether lines may wrap at the break opportunities of `style`'s text.
pub(crate) fn wraps(style: &ComputedStyle) -> bool {
    style.inherited.white_space.wraps() && style.inherited.text_wrap != TextWrap::NoWrap
}

/// The measured inline content of one block container.
pub(crate) struct Segs {
    pub(crate) segs: Vec<Seg>,
    /// The text of all words and spaces, after collapsing and transforms.
    pub(crate) buf: String,
    /// `fonts[0]` is the container's own font (the strut).
    pub(crate) fonts: Vec<FontInfo>,
    /// True if any bidi control character or strong RTL character appeared in the block.
    pub(crate) has_bidi: bool,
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
    /// Last non-whitespace, non-default-ignorable character seen (for CSS Text 3 §4.1.2).
    pub(crate) prev_char: Option<char>,
    /// True when the last non-collapsible-space character was U+200B (ZWSP).
    pub(crate) prev_was_zwsp: bool,
    /// Index of a collapsible space segment produced by a `\n`/`\r` and the char before it.
    pub(crate) pending_seg_break: Option<(usize, char)>,
    /// Non-zero while discarding leading white space inside an inline `white-space-trim: discard-inner`.
    pub(crate) trim_inner_leading: usize,
    /// True at a word boundary for CSS Text 3 `text-transform: capitalize` across inline items.
    pub(crate) capitalize: bool,
    /// True when the immediately preceding character was a non-leading ASCII hyphen `-`.
    pub(crate) prev_hyphen: bool,
}

/// How far a tab at `x` reaches: to the first multiple of `stop` at least half a `ch` away (CSS
/// Text 3 §4.2). O(1) for any stop; a stop too small to count in `f32` leaves the half `ch`.
pub(crate) fn tab_advance(x: f32, stop: f32, half_ch: f32) -> f32 {
    let advance = ((x + half_ch) / stop).ceil() * stop - x;
    if advance.is_finite() { advance.max(0.0) } else { half_ch.max(0.0) }
}

fn is_joining_script(c: char) -> bool {
    matches!(
        c as u32,
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0x0900..=0x0DFF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFC
    )
}

impl SegBuilder {
    pub(crate) fn push_text(
        &mut self,
        ctx: &mut Ctx,
        item: usize,
        text: &str,
        style: &ComputedStyle,
        font: usize,
        lca_style: &ComputedStyle,
    ) -> bool {
        let mut encoded = [0; 4];
        let text = crate::text_transform::math_auto(style, text)
            .map_or(text, |ch| ch.encode_utf8(&mut encoded));
        let inh = &style.inherited;
        let ws = inh.white_space;
        let wsc = inh
            .ext
            .as_deref()
            .and_then(|e| e.extra(makepad_web_css::PropId::WhiteSpaceCollapse));
        let discard_ws = wsc == Some("discard");
        let collapse = match wsc {
            Some("collapse" | "preserve-breaks") => true,
            Some("preserve" | "break-spaces" | "discard") => false,
            _ => ws.collapses_spaces(),
        };
        let keep_newlines = match wsc {
            Some("preserve" | "preserve-breaks" | "break-spaces") => true,
            Some("collapse" | "discard") => false,
            _ => ws.preserves_newlines(),
        };
        let is_break_spaces = wsc == Some("break-spaces") || (wsc.is_none() && ws == WhiteSpace::BreakSpaces);
        let wraps_own = wraps(style);
        let is_pre_wrap = wraps_own && (wsc == Some("preserve") || (wsc.is_none() && ws == WhiteSpace::PreWrap));
        let split = if !wraps_own {
            SPLIT_NONE
        } else if inh.word_break == WordBreak::BreakWord || inh.overflow_wrap == OverflowWrap::Anywhere {
            SPLIT_OVERFLOW_MIN
        } else if inh.overflow_wrap == OverflowWrap::BreakWord {
            SPLIT_OVERFLOW
        } else {
            SPLIT_NONE
        };
        let space_width = ctx.measurer.measure_width(&self.out.fonts[font].font, " ");
        // CSS Text 3 §4.2: numeric `tab-size` multiplies the block container's space advance.
        let block_space_w = ctx.measurer.measure_width(&self.out.fonts[0].font, " ");
        let stop = inh.tab_size.stop(block_space_w);
        let mut word: Option<usize> = None;
        let keep_all = inh.word_break == WordBreak::KeepAll;
        let break_all = wraps_own && inh.word_break == WordBreak::BreakAll;
        let sa_fallback = inh.ext.as_deref().and_then(|e| e.word_break_css) != Some("manual");
        let full_width = has_full_width(style);
        use makepad_web_css::PropId;
        let mode = crate::text_hang::property(style, PropId::LineBreak);
        let anywhere = wraps_own && mode == Some("anywhere");

        let mut saw_content = false;
        let mut first_boundary = true;
        let mut pos = 0usize;
        while pos < text.len() {
            let mut cl_end = next_grapheme_end(text, pos);
            // Collapse CSS spaces before processing neighboring joining controls.
            if text.as_bytes()[pos] == b' ' && text[pos + 1..cl_end].starts_with(['\u{200c}', '\u{200d}']) {
                cl_end = pos + 1;
            }
            let cluster = &text[pos..cl_end];
            let first = cluster.chars().next().unwrap();
            let single = cl_end - pos == first.len_utf8();
            pos = cl_end;

            if single && first == '\n' && keep_newlines {
                self.end_word(ctx, &mut word, item, font, false, split);
                if collapse { self.discard_preceding_collapsible(); }
                if self.trim_inner_leading == 0 {
                    self.push_break(item, font, true);
                }
                self.capitalize = true;
                self.prev_was_zwsp = false;
                first_boundary = false;
                continue;
            }
            if single && is_forced_break_char(first) {
                self.end_word(ctx, &mut word, item, font, false, split);
                if self.trim_inner_leading == 0 {
                    self.push_break(item, font, false);
                }
                self.capitalize = true;
                self.prev_was_zwsp = false;
                first_boundary = false;
                continue;
            }
            if single && matches!(first, ' ' | '\t' | '\n' | '\r') {
                self.end_word(ctx, &mut word, item, font, false, split);
                self.capitalize = true;
                if discard_ws || self.trim_inner_leading > 0 {
                    continue;
                }
                if !collapse && (anywhere || self.prev == Some(BreakClass::ATOMIC))
                    && wraps(if first_boundary { lca_style } else { style }) {
                    if let Some(seg) = self.out.segs.iter_mut().rev().find(|s| !matches!(s.kind, SegKind::Open | SegKind::Bidi)) {
                        seg.break_after = true;
                    }
                }
                if collapse {
                    let is_seg_break = matches!(first, '\n' | '\r');
                    if is_seg_break && self.prev_was_zwsp {
                        // CSS Text 3 §4.1.2: segment break immediately after ZWSP (ignoring
                        // collapsible spaces) is removed, keeping only the ZWSP break opportunity.
                        self.discard_preceding_collapsible();
                        if wraps_own {
                            if let Some(seg) = self.out.segs.iter_mut().rev().find(|s| !matches!(s.kind, SegKind::Open | SegKind::Bidi)) {
                                seg.break_after = true;
                            }
                        }
                        self.prev_space = true;
                        continue;
                    }
                    if !self.prev_space {
                        if full_width && first == ' ' {
                            self.push_fullwidth_space(ctx, item, font, is_pre_wrap, wraps_own, false, false);
                        } else {
                            self.push_space(item, font, space_width, false, is_pre_wrap, is_break_spaces || anywhere, wraps_own, SPLIT_NONE, 0.0, false);
                        }
                        self.prev_space = true;
                        if is_seg_break {
                            if let Some(before) = self.prev_char {
                                self.pending_seg_break = Some((self.out.segs.len() - 1, before));
                            }
                        }
                    } else {
                        // Keep an empty collapsed space inside an inline box containing ONLY
                        // collapsed whitespace so its fragment stays on the preceding line
                        // without opening a styled inline box early before its real content.
                        if self.out.segs.last().is_some_and(|s| s.kind == SegKind::Open)
                            && text[pos..].chars().all(|c| matches!(c, ' ' | '\t' | '\n' | '\r'))
                        {
                            let at = self.out.buf.len();
                            self.out.segs.push(Seg {
                                start: at, end: at, break_after: wraps_own,
                                ..Seg::marker(SegKind::Space, item, font)
                            });
                        }
                        if wraps_own {
                            for seg in self.out.segs.iter_mut().rev() {
                                match seg.kind {
                                    SegKind::OutOfFlow => {
                                        seg.break_after = true;
                                        break;
                                    }
                                    SegKind::Open | SegKind::Close | SegKind::Bidi => {}
                                    _ => break,
                                }
                            }
                        }
                        let mut prev_space_idx = None;
                        for (idx, seg) in self.out.segs.iter().enumerate().rev() {
                            match seg.kind {
                                SegKind::Space if !seg.preserved => {
                                    prev_space_idx = Some(idx);
                                    break;
                                }
                                SegKind::Open | SegKind::Close | SegKind::Bidi => {}
                                _ => break,
                            }
                        }
                        if let Some(idx) = prev_space_idx {
                            if wraps_own {
                                self.out.segs[idx].break_after = true;
                            }
                            if is_seg_break && self.pending_seg_break.is_none() {
                                if let Some(before) = self.prev_char {
                                    self.pending_seg_break = Some((idx, before));
                                }
                            }
                        }
                    }
                } else if first != '\t' {
                    let az = self.prev_was_zwsp;
                    if full_width && first == ' ' {
                        self.push_fullwidth_space(ctx, item, font, is_pre_wrap, wraps_own, true, az);
                    } else {
                        self.push_space(item, font, space_width, true, is_pre_wrap, is_break_spaces || anywhere, wraps_own, SPLIT_NONE, 0.0, az);
                    }
                    self.prev_space = false;
                    self.prev_was_zwsp = false;
                    self.pending_seg_break = None;
                    self.trim_inner_leading = 0;
                    saw_content = true;
                    first_boundary = false;
                } else if let Some(stop) = stop {
                    let half_ch = ctx.measurer.measure_width(&self.out.fonts[0].font, "0") / 2.0;
                    let az = self.prev_was_zwsp;
                    self.push_space(item, font, tab_advance(self.line_x, stop, half_ch), true, is_pre_wrap, is_break_spaces, wraps_own, SPLIT_TAB, stop, az);
                    self.prev_space = false;
                    self.prev_was_zwsp = false;
                    self.pending_seg_break = None;
                    self.trim_inner_leading = 0;
                    saw_content = true;
                    first_boundary = false;
                }
                continue;
            }
            if single && first == '\u{AD}' {
                self.prev_hyphen = false;
                if wraps_own && inh.hyphens != Hyphens::None && (word.is_some() || !self.prev_space) {
                    self.soft_hyphen(ctx, &mut word, item, font, split, style);
                }
                continue;
            }
            if single && first == '\u{200B}' {
                if let Some((idx, _)) = self.pending_seg_break.take() {
                    let s = &mut self.out.segs[idx];
                    self.line_x -= s.width;
                    s.start = s.end;
                    s.width = 0.0;
                    s.break_after = wraps_own;
                } else if word.is_some() {
                    self.end_word(ctx, &mut word, item, font, wraps_own, split);
                } else if wraps_own {
                    if let Some(seg) = self.out.segs.iter_mut().rev().find(|s| !matches!(s.kind, SegKind::Open | SegKind::Bidi)) {
                        seg.break_after = true;
                    }
                }
                if let Some(s) = self.out.segs.last_mut() {
                    s.autospace_barrier_after = true;
                }
                self.prev_space = self.expand_separator(ctx, style, item, font, collapse, full_width);
                self.prev = None;
                self.prev_was_zwsp = true;
                self.prev_hyphen = false;
                continue;
            }
            if single && crate::bidi::is_bidi_control(first) {
                self.end_word(ctx, &mut word, item, font, false, split);
                let mut m = Seg::marker(SegKind::Bidi, item, font);
                m.start = first as usize;
                self.out.segs.push(m);
                self.out.has_bidi = true;
                continue;
            }
            let joining = self.prev_char.is_some_and(is_joining_script)
                || text[pos..].chars().next().is_some_and(is_joining_script);
            if cluster.chars().all(|c| {
                is_zero_width_format(c) || (matches!(c, '\u{200C}' | '\u{200D}') && !joining)
            }) {
                if !anywhere && cluster.chars().any(|c| matches!(c, '\u{2060}' | '\u{FEFF}' | '\u{200D}')) {
                    self.prev = Some(break_class_opts('\u{2060}', sa_fallback));
                    self.prev_hyphen = false;
                }
                self.prev_space = false;
                continue;
            }

            // CSS Text 3 §4.1.2: remove collapsible segment break between East Asian
            // F/W/H (non-Hangul) characters or adjacent to CJK punctuation.
            if !is_default_ignorable(first) {
                if let Some((idx, before)) = self.pending_seg_break.take() {
                    let remove = (is_segment_break_removable(before) && is_segment_break_removable(first))
                        || is_cjk_seg_break_punct(before)
                        || is_cjk_seg_break_punct(first);
                    if remove {
                        let s = &mut self.out.segs[idx];
                        self.line_x -= s.width;
                        s.start = s.end;
                        s.width = 0.0;
                        s.break_after = false;
                        let before_raw = break_class_opts(before, sa_fallback);
                        let bc = if keep_all {
                            before_raw.keep_all_for(before)
                        } else if break_all {
                            before_raw.break_all()
                        } else {
                            before_raw
                        };
                        self.prev = Some(bc);
                    }
                }
            }

            // Soft wrap classes are taken from the transformed text. For
            // example, fullwidth Latin letters break like other ideographs.
            let rendered = if full_width { crate::text_transform::to_fullwidth(first) } else { first };
            // The DOM language does not reach layout yet: `lang` is `None`.
            let raw_class = crate::line_break::tailored_class(rendered, mode, None, sa_fallback);
            let class = if keep_all && !anywhere {
                raw_class.keep_all_for(rendered)
            } else if break_all {
                raw_class.break_all()
            } else {
                raw_class
            };
            let boundary_style = if first_boundary { lca_style } else { style };
            let can_wrap = wraps(boundary_style);
            if let Some(prev) = self.prev {
                let boundary_mode = if first_boundary { crate::text_hang::property(boundary_style, PropId::LineBreak) } else { mode };
                if can_wrap && (boundary_mode == Some("anywhere") || prev.loose_hyphen_before(boundary_mode, rendered)
                    || prev.breaks_before(class) || (self.prev_hyphen && first.is_alphabetic())) {
                    if word.is_some() {
                        self.end_word(ctx, &mut word, item, font, true, split);
                    } else if let Some(seg) = self.out.segs.iter_mut().rev().find(|s| !matches!(s.kind, SegKind::Open | SegKind::Bidi)) {
                        seg.break_after = true;
                    }
                } else if first_boundary
                    && can_wrap
                    && (boundary_style.inherited.overflow_wrap != OverflowWrap::Normal
                        || boundary_style.inherited.word_break == WordBreak::BreakWord)
                {
                    let ov_min = boundary_style.inherited.overflow_wrap == OverflowWrap::Anywhere
                        || boundary_style.inherited.word_break == WordBreak::BreakWord;
                    if let Some(seg) = self.out.segs.iter_mut().rev().find(|s| !matches!(s.kind, SegKind::Open | SegKind::Bidi)) {
                        if !wraps_own {
                            seg.ov_break_depth = 1;
                        }
                        if ov_min {
                            seg.overflow_min_break_after = true;
                        }
                    }
                }
            }

            if single && is_other_space_separator(first) {
                self.end_word(ctx, &mut word, item, font, false, split);
                let at = self.out.buf.len();
                self.out.buf.push(first);
                let end = self.out.buf.len();
                let w = ctx.measurer.measure_width(&self.out.fonts[font].font, &self.out.buf[at..end]);
                self.line_x += w;
                self.out.segs.push(Seg {
                    kind: SegKind::Space,
                    item,
                    start: at,
                    end,
                    width: w,
                    font,
                    break_before: false,
                    break_after: wraps_own && is_break_spaces && !class.is_no_atomic(),
                    ov_break_depth: 0,
                    overflow_min_break_after: false,
                    preserved: true,
                    hang_uncond: collapse,
                    hang_cond: is_pre_wrap,
                    after_zwsp: self.prev_was_zwsp,
                    split: SPLIT_NONE,
                    tab_stop: 0.0,
                    hyphen_end: 0,
                    seg_break: false,
                    expanded: false,
                    intrinsic_hang: 0.0,
                    autospace_before: 0.0,
                    autospace_barrier_after: false,
                });
                self.prev = Some(class);
                self.prev_char = Some(first);
                self.prev_space = false;
                self.prev_was_zwsp = false;
                self.prev_hyphen = false;
                self.trim_inner_leading = 0;
                self.capitalize = true;
                saw_content = true;
                first_boundary = false;
                continue;
            }

            if single && first != ' ' && is_word_separator(first) {
                self.end_word(ctx, &mut word, item, font, false, split);
                let mut sep_word = Some(self.out.buf.len());
                apply_text_transform(&mut self.out.buf, first, style, &mut self.capitalize);
                self.end_word(ctx, &mut sep_word, item, font, anywhere && wraps_own, split);
                self.prev = Some(class);
                self.prev_char = Some(first);
                self.prev_space = false;
                self.prev_was_zwsp = false;
                self.prev_hyphen = false;
                self.trim_inner_leading = 0;
                saw_content = true;
                first_boundary = false;
                continue;
            }

            let trail_class = if !single {
                let last = cluster.chars().last().unwrap();
                let lc = crate::line_break::tailored_class(last, mode, None, sa_fallback);
                // LB9 attaches combining marks to the base class. LB8a still
                // suppresses a break immediately after a joiner.
                if last == '\u{200D}' { lc } else { class.with_atomic_rule(lc) }
            } else {
                class
            };
            // A suppressed wrap opportunity can still separate two shaped runs.
            if let Some(prev) = self.prev_char.filter(|&c| !c.is_ascii() || !rendered.is_ascii()) {
                let f = &self.out.fonts[font];
                if word.is_some() && autospace::pair_autospace_px(autospace::classify_char(prev),
                    autospace::classify_char(rendered), f.autospace, f.font.size_px) > 0.0 {
                    self.end_word(ctx, &mut word, item, font, false, split);
                }
            }
            let had_prev = self.prev.is_some_and(|p| p != BreakClass::ATOMIC);
            self.prev = Some(trail_class);
            // A combining mark that starts a text node (`a<span>&#x301;</span>`) extends
            // the base before it: the base stays the character autospace and segment
            // break transformation look at.
            if !is_default_ignorable(first) && !crate::line_break::is_grapheme_extend(first) {
                self.prev_char = Some(first);
            }
            let _start = *word.get_or_insert(self.out.buf.len());
            for ch in cluster.chars() {
                if is_zero_width_format(ch) || (matches!(ch, '\u{200C}' | '\u{200D}')
                    && !is_joining_script(first) && !crate::line_break::is_extended_pictographic(first) && !joining) {
                    continue;
                }
                if crate::bidi::is_strong_rtl(ch) {
                    self.out.has_bidi = true;
                }
                apply_text_transform(&mut self.out.buf, ch, style, &mut self.capitalize);
            }
            self.prev_space = false;
            self.prev_was_zwsp = false;
            self.prev_hyphen = single && first == '-' && had_prev;
            self.trim_inner_leading = 0;
            saw_content = true;
            first_boundary = false;
        }
        self.end_word(ctx, &mut word, item, font, false, split);
        saw_content
    }
}

pub(crate) fn segments(ctx: &mut Ctx, b: &BoxNode<'_>) -> Rc<Segs> {
    if let Some(s) = b.segs.borrow().as_ref() {
        return s.clone();
    }
    let mut sb = SegBuilder {
        out: Segs { segs: Vec::new(), buf: String::new(), fonts: vec![font_info(ctx, &b.style)], has_bidi: false },
        prev_space: true,
        line_x: 0.0,
        prev: None,
        prev_char: None,
        prev_was_zwsp: false,
        pending_seg_break: None,
        trim_inner_leading: 0,
        capitalize: true,
        prev_hyphen: false,
    };
    // The styles of the open inline boxes, with their fonts, white-space-trim flags,
    // `Open` segment index, and saved `prev_space` before entering `discard-inner`.
    let mut stack: Vec<(&Arc<ComputedStyle>, usize, u8, usize, bool)> = vec![(&b.style, 0, 0, 0, true)];
    // Shallowest stack index crossed since the previous real content item (exact LCA).
    let mut lca_depth: usize = 0;
    let sigmas = crate::text_transform::contextual_sigmas(&b.inline);
    for (i, item) in b.inline.iter().enumerate() {
        let top = (stack[stack.len() - 1].0, stack[stack.len() - 1].1);
        match item {
            InlineItem::Text { text, style, .. } => {
                let font = if Arc::ptr_eq(style, top.0) {
                    top.1
                } else {
                    sb.out.fonts.push(font_info(ctx, style));
                    sb.out.fonts.len() - 1
                };
                let lca_style = stack[lca_depth.min(stack.len() - 1)].0;
                let text = sigmas.get(i).and_then(Option::as_deref).unwrap_or(text);
                if sb.push_text(ctx, i, text, style, font, lca_style) {
                    lca_depth = stack.len() - 1;
                }
            }
            InlineItem::Open { style, .. } => {
                let trim = white_space_trim_flags(style);
                if trim & TRIM_BEFORE != 0 {
                    sb.discard_preceding_collapsible();
                }
                let saved_prev_space = sb.prev_space;
                if trim & TRIM_INNER != 0 {
                    sb.trim_inner_leading += 1;
                }
                sb.out.fonts.push(font_info(ctx, style));
                let font = sb.out.fonts.len() - 1;
                let open_idx = sb.out.segs.len();
                stack.push((style, font, trim, open_idx, saved_prev_space));
                sb.out.segs.push(Seg::marker(SegKind::Open, i, font));
            }
            InlineItem::Close => {
                if stack.len() > 1 {
                    let (_, closed_font, trim, open_idx, saved_prev_space) = stack.pop().unwrap();
                    if trim & TRIM_INNER != 0 {
                        let mut had_content = false;
                        for seg in &sb.out.segs[open_idx + 1..] {
                            match seg.kind {
                                SegKind::Word | SegKind::Atomic | SegKind::Float => {
                                    had_content = true;
                                    break;
                                }
                                SegKind::Break if !seg.seg_break => {
                                    had_content = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        if had_content {
                            let mut idx = sb.out.segs.len();
                            while idx > open_idx + 1 {
                                idx -= 1;
                                match sb.out.segs[idx].kind {
                                    SegKind::Space
                                        if sb.out.buf[sb.out.segs[idx].start..sb.out.segs[idx].end]
                                            .bytes()
                                            .all(|b| matches!(b, b' ' | b'\t')) =>
                                    {
                                        sb.line_x -= sb.out.segs[idx].width;
                                        sb.out.segs.remove(idx);
                                    }
                                    SegKind::Break if sb.out.segs[idx].seg_break => {
                                        sb.out.segs.remove(idx);
                                    }
                                    SegKind::Open | SegKind::Close | SegKind::OutOfFlow | SegKind::Bidi => {}
                                    _ => break,
                                }
                            }
                            sb.prev_space = false;
                        } else {
                            sb.prev_space = saved_prev_space;
                        }
                        sb.trim_inner_leading = sb.trim_inner_leading.saturating_sub(1);
                    }
                    sb.out.segs.push(Seg::marker(SegKind::Close, i, closed_font));
                    lca_depth = lca_depth.min(stack.len() - 1);
                    if trim & TRIM_AFTER != 0 {
                        sb.prev_space = true;
                    }
                }
            }
            InlineItem::Atomic(child) => {
                let trim = if matches!(child.kind, crate::box_tree::BoxKind::Block) {
                    white_space_trim_flags(&child.style)
                } else {
                    0
                };
                if trim & TRIM_BEFORE != 0 {
                    sb.discard_preceding_collapsible();
                }
                let lca_style = stack[lca_depth.min(stack.len() - 1)].0;
                let mut seg = Seg::marker(SegKind::Atomic, i, top.1);
                if wraps(lca_style) && sb.prev.is_some_and(|prev| prev.breaks_before(BreakClass::ATOMIC)
                    || crate::text_hang::property(lca_style, makepad_web_css::PropId::LineBreak) == Some("anywhere")) {
                    seg.break_before = true;
                }
                sb.out.segs.push(seg);
                sb.prev_space = trim & TRIM_AFTER != 0;
                sb.prev = Some(BreakClass::ATOMIC);
                sb.prev_char = None;
                sb.prev_was_zwsp = false;
                sb.prev_hyphen = false;
                sb.pending_seg_break = None;
                sb.trim_inner_leading = 0;
                sb.capitalize = true;
                lca_depth = stack.len() - 1;
            }
            InlineItem::Float(_) => sb.out.segs.push(Seg::marker(SegKind::Float, i, top.1)),
            InlineItem::OutOfFlow(_) => sb.out.segs.push(Seg::marker(SegKind::OutOfFlow, i, top.1)),
            InlineItem::Break(_) => {
                sb.trim_inner_leading = 0;
                sb.push_break(i, top.1, false);
                lca_depth = stack.len() - 1;
            }
        }
    }
    if white_space_trim_flags(&b.style) & TRIM_INNER != 0 {
        let is_content = |s: &Seg| {
            matches!(s.kind, SegKind::Word | SegKind::Atomic | SegKind::Float)
                || (s.kind == SegKind::Break && !s.seg_break)
        };
        let is_ws_or_seg = |s: &Seg| {
            (s.kind == SegKind::Space
                && sb.out.buf[s.start..s.end].bytes().all(|b| matches!(b, b' ' | b'\t')))
                || (s.kind == SegKind::Break && s.seg_break)
        };
        let first_content = sb.out.segs.iter().position(is_content);
        match first_content {
            None => sb.out.segs.retain(|s| !is_ws_or_seg(s)),
            Some(fc) => {
                let last_content = sb.out.segs.iter().rposition(is_content).unwrap_or(fc);
                let lead_cut = sb.out.segs[..fc].iter().rposition(|s| s.kind == SegKind::Break && s.seg_break);
                let trail_cut = sb.out.segs[last_content + 1..]
                    .iter()
                    .position(|s| s.kind == SegKind::Break && s.seg_break)
                    .map(|p| last_content + 1 + p);
                let mut idx = 0usize;
                sb.out.segs.retain(|s| {
                    let cur = idx;
                    idx += 1;
                    if let Some(lc) = lead_cut {
                        if cur <= lc && is_ws_or_seg(s) {
                            return false;
                        }
                    }
                    if let Some(tc) = trail_cut {
                        if cur >= tc && is_ws_or_seg(s) {
                            return false;
                        }
                    }
                    true
                });
            }
        }
    }
    sb.drop_edge_separators();
    sb.drop_terminal_hyphen();
    crate::text_hang::defer_avoided_breaks(&mut sb.out, b);
    autospace::measure(&mut sb.out);
    crate::text_hang::measure_intrinsic_hanging(ctx, &mut sb.out, b);
    let segs = Rc::new(sb.out);
    *b.segs.borrow_mut() = Some(segs.clone());
    segs
}
