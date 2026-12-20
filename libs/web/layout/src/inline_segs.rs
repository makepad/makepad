#![forbid(unsafe_code)]
//! Inline segmentation: the inline items of a block cut into measured
//! segments between break opportunities, cached on the box.

#[path = "text_autospace.rs"]
pub(crate) mod autospace;
#[path = "inline_segs_join.rs"]
mod join;
pub(crate) use join::{join_at, joins_transparently, ligature_edges, measure_range, shapes_cursively, shaping_input, stands_upright, visit_joins, JoinEdges, JoiningPlan};

use crate::bfc::Ctx;
use crate::box_tree::{BoxNode, InlineItem};
pub(crate) use crate::inline_intrinsic::{intrinsic_inline, intrinsic_inline_with_height};
pub(crate) use crate::inline_segs_measure::{font_info, FontInfo};
use crate::line_break::{
    break_class_opts, is_default_ignorable, is_forced_break_char,
    is_other_space_separator, is_word_separator, is_zero_width_format,
    next_grapheme_end, BreakClass,
};
use crate::text_transform::{
    apply_text_transform, RunTransform, white_space_trim_flags, TRIM_AFTER,
    TRIM_BEFORE, TRIM_INNER,
};
use makepad_web_css::{ComputedStyle, Hyphens, OverflowWrap, TextWrap, WhiteSpace, WordBreak};
use crate::text_combine::Combine;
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

#[derive(Clone)]
pub(crate) struct Seg {
    pub(crate) kind: SegKind,
    /// A continuation in normal style after the first formatted line.
    pub(crate) after_first_line: bool,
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
    pub(crate) hyphen_start: usize,
    pub(crate) hyphen_end: usize,
    /// True when `kind == SegKind::Break` came from a text segment break (`\n`), not `<br>`.
    pub(crate) seg_break: bool,
    /// A Unicode line separator ends a line inside the same bidi paragraph.
    pub(crate) continues_bidi_paragraph: bool,
    /// A separator synthesized by word-space-transform at a discretionary break.
    pub(crate) expanded: bool,
    /// Glyph advance excluded from intrinsic sizing, restored when placing the run.
    pub(crate) intrinsic_hang: f32,
    pub(crate) autospace_before: f32,
    pub(crate) autospace_barrier_after: bool,
    /// Fullwidth punctuation whose advance excludes its blank half.
    pub(crate) trimmed: bool,
    /// Whether an opening glyph is trimmed if it starts a soft-wrapped line.
    pub(crate) trim_at_wrap: Option<bool>,
}

impl Seg {
    pub(crate) fn marker(kind: SegKind, item: usize, font: usize) -> Seg {
        Seg {
            kind,
            after_first_line: false,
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
            hyphen_start: 0, hyphen_end: 0,
            seg_break: false, continues_bidi_paragraph: false,
            expanded: false,
            intrinsic_hang: 0.0,
            autospace_before: 0.0,
            autospace_barrier_after: false,
            trimmed: false,
            trim_at_wrap: None,
        }
    }
}

/// Whether lines may wrap at the break opportunities of `style`'s text.
pub(crate) fn wraps(style: &ComputedStyle) -> bool {
    style.inherited.white_space.wraps() && style.inherited.text_wrap != TextWrap::NoWrap
}

/// The measured inline content of one block container.
pub(crate) struct Segs {
    pub(crate) source_marks: Option<Vec<(usize, usize, usize)>>,
    pub(crate) first_line_hyphenated: bool,
    pub(crate) first_line_fonts: Option<Vec<(usize, usize)>>,
    pub(crate) segs: Vec<Seg>,
    /// The text of all words and spaces, after collapsing and transforms.
    pub(crate) buf: String,
    /// `fonts[0]` is the container's own font (the strut).
    pub(crate) fonts: Vec<FontInfo>,
    /// True if any bidi control character or strong RTL character appeared in the block.
    pub(crate) has_bidi: bool,
    /// Cursive joins across segments, for every contextual width query of `buf`.
    pub(crate) joining: JoiningPlan,
}

pub(crate) struct SegBuilder {
    pub(crate) after_first_line: bool,
    pub(crate) markers: String,
    pub(crate) has_discretionary_breaks: bool,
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
    /// The first scalar of the following text across box edges (keeps a lone joiner).
    pub(crate) next_char: Option<char>,
    /// How the text being pushed combines upright, for measuring its words.
    pub(crate) combine: Option<Combine>,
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
    fn marker(&self, kind: SegKind, item: usize, font: usize) -> Seg {
        Seg { after_first_line: self.after_first_line, ..Seg::marker(kind, item, font) }
    }

    pub(crate) fn push_text(
        &mut self,
        ctx: &mut Ctx,
        item: usize,
        text: &str,
        style: &ComputedStyle,
        font: usize,
        lca_style: &ComputedStyle,
        opportunities: &[usize], source_offset: usize,
    ) -> bool {
        self.combine = crate::text_combine::of(style);
        let first_seg = self.out.segs.len();
        let source_len = text.len();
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
        let keep_newlines = !style.box_style.ext.as_ref().is_some_and(|e| e.inlinify_children) && match wsc {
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
        let block_space_w = if font == 0 || (text.starts_with([' ', '\t']) && lca_style.is_initial_letter()) {
            space_width
        } else {
            ctx.measurer.measure_width(&self.out.fonts[0].font, " ")
        };
        let stop = inh.tab_size.stop(block_space_w);
        let mut word: Option<usize> = None;
        let keep_all = inh.word_break == WordBreak::KeepAll;
        let break_all = wraps_own && inh.word_break == WordBreak::BreakAll;
        let sa_fallback = inh.ext.as_deref().and_then(|e| e.word_break_css) != Some("manual");
        let run = RunTransform::for_style(style);
        let full_width = run.full_width;
        use makepad_web_css::PropId;
        let mode = crate::text_hang::property(style, PropId::LineBreak);
        let anywhere = wraps_own && mode == Some("anywhere");

        use crate::text_transform::lang::{Locale, transform};
        // Synthesize caps on generic fallback faces. A named face can provide
        // its own caps, which the measurer cannot yet query.
        let caps = inh.ext.as_deref().filter(|e| e.extra(PropId::FontSynthesisSmallCaps) != Some("none"))
            .and_then(|e| e.extra(PropId::FontVariantCaps));
        let all_caps = matches!(caps, Some("all-small-caps" | "all-petite-caps"));
        let small_caps = (all_caps || matches!(caps, Some("small-caps" | "petite-caps")))
            && inh.font_family.first().is_none_or(|f| makepad_web_css::is_generic_font_family(f));
        let locale = Locale::for_style(style, small_caps);
        let mut dutch_j = false;
        let mut breaks = opportunities.iter().copied().filter(|&p| p > source_offset).map(|p| p - source_offset).peekable();
        let mut saw_content = false;
        let mut first_boundary = true;
        let base_font = font;
        let has_tracking = self.out.fonts[font].font.letter_spacing != 0.0;
        let mut cursive_font = None;
        let mut caps_font = None;
        let mut font = font;
        // `text-combine-upright: all` sets the element's text as one composition, the white
        // space at its ends removed; text that is all white space collapses as usual.
        let mut pos = 0usize;
        if self.combine == Some(Combine::All) {
            let body = if collapse { text.trim_matches([' ', '\t', '\n', '\r']) } else { text };
            if !body.is_empty() {
                self.push_composition(item, font, body, run, wraps(lca_style), sa_fallback);
                saw_content = true;
                pos = text.len();
            }
        }
        while pos < text.len() {
            if let Some(marks) = &mut self.out.source_marks { marks.push((item, self.out.buf.len(), pos)); }
            if breaks.next_if_eq(&pos).is_some() && wraps_own {
                self.soft_hyphen(ctx, &mut word, item, font, split, style);
            }
            let mut cl_end = next_grapheme_end(text, pos);
            // Collapse CSS spaces before processing neighboring joining controls.
            if text.as_bytes()[pos] == b' ' && text[pos + 1..cl_end].starts_with(['\u{200c}', '\u{200d}']) {
                cl_end = pos + 1;
            }
            let cluster = &text[pos..cl_end];
            let first = cluster.chars().next().unwrap();
            let single = cl_end - pos == first.len_utf8();
            pos = cl_end;
            let mut run = run;
            if has_tracking || small_caps {
                use makepad_web_css::TextTransform;
                let shrink = small_caps && (first.is_lowercase() || first.is_uppercase()) && (all_caps || match run.case {
                    TextTransform::Uppercase => false,
                    TextTransform::Lowercase => true,
                    TextTransform::Capitalize if self.capitalize => false,
                    _ => first.is_lowercase(),
                });
                let next_font = if shrink {
                    run.case = TextTransform::Uppercase;
                    *caps_font.get_or_insert_with(|| self.variant_font(ctx, base_font, true))
                } else if has_tracking && crate::text_transform::is_cursive(first) {
                    *cursive_font.get_or_insert_with(|| self.variant_font(ctx, base_font, false))
                } else {
                    base_font
                };
                if font != next_font {
                    self.end_word(ctx, &mut word, item, font, false, split);
                    font = next_font;
                }
            }

            if single && first == '\n' && keep_newlines {
                self.end_word(ctx, &mut word, item, font, false, split);
                if collapse { self.discard_preceding_collapsible(); }
                if self.trim_inner_leading == 0 {
                    self.push_break(item, font, true);
                    if self.out.source_marks.is_some() { self.out.segs.last_mut().unwrap().end = pos; }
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
                    self.out.segs.last_mut().unwrap().continues_bidi_paragraph = first == '\u{2028}';
                    if self.out.source_marks.is_some() { self.out.segs.last_mut().unwrap().end = pos; }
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
                if first_boundary && self.prev_space && !collapse && !wraps_own && !wraps(lca_style) {
                    self.continue_preserved_spaces();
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
                || text[pos..].chars().next().or(self.next_char).is_some_and(is_joining_script);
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
                    let remove = crate::line_break::remove_segment_break(before, first, inh.lang());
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
            let raw_class = crate::line_break::tailored_class(rendered, mode, inh.lang(), sa_fallback);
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
                    after_first_line: self.after_first_line,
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
                    hyphen_start: 0, hyphen_end: 0,
                    seg_break: false, continues_bidi_paragraph: false,
                    expanded: false,
                    intrinsic_hang: 0.0,
                    autospace_before: 0.0,
                    autospace_barrier_after: false,
                    trimmed: false,
                    trim_at_wrap: None,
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
                apply_text_transform(&mut self.out.buf, first, run, &mut self.capitalize);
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
                let lc = crate::line_break::tailored_class(last, mode, inh.lang(), sa_fallback);
                // LB9 attaches combining marks to the base class. LB8a still
                // suppresses a break immediately after a joiner.
                if last == '\u{200D}' { lc } else { class.with_atomic_rule(lc) }
            } else {
                class
            };
            // A suppressed wrap opportunity can still separate two shaped runs.
            if let Some(prev) = self.prev_char.filter(|&c| !c.is_ascii() || !rendered.is_ascii()) {
                let f = &self.out.fonts[font];
                if word.is_some() && (crate::line_break::is_cjk_seg_break_punct(prev)
                    || crate::line_break::is_cjk_seg_break_punct(rendered)
                    || autospace::boundary_autospace_px(autospace::classify_char(prev), f.autospace,
                        autospace::classify_char(rendered), f.autospace, f.font.size_px) != 0.0) {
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
            let tailored = locale != Locale::Default && transform(locale, run, text, pos - cluster.len(), pos,
                &mut self.capitalize, &mut dutch_j, &mut self.out.buf);
            for ch in cluster.chars().filter(|_| !tailored) {
                if is_zero_width_format(ch) || (matches!(ch, '\u{200C}' | '\u{200D}')
                    && !is_joining_script(first) && !crate::line_break::is_extended_pictographic(first) && !joining) {
                    continue;
                }
                if crate::bidi::is_strong_rtl(ch) {
                    self.out.has_bidi = true;
                }
                apply_text_transform(&mut self.out.buf, ch, run, &mut self.capitalize);
            }
            self.prev_space = false;
            self.prev_was_zwsp = false;
            self.prev_hyphen = single && first == '-' && had_prev;
            self.trim_inner_leading = 0;
            saw_content = true;
            first_boundary = false;
        }
        if breaks.next_if_eq(&text.len()).is_some() && wraps_own { self.soft_hyphen(ctx, &mut word, item, font, split, style); }
        self.end_word(ctx, &mut word, item, font, false, split);
        if let Some(marks) = &mut self.out.source_marks { marks.push((item, self.out.buf.len(), source_len)); }
        // Stamp the whole text contribution, including discretionary hyphens and
        // generated separators. Trimming may remove earlier segments afterwards.
        if self.after_first_line {
            for seg in &mut self.out.segs[first_seg..] {
                seg.after_first_line = true;
            }
        }
        saw_content
    }

    /// Pushes `text` as one `text-combine-upright` composition: one em long, whatever its
    /// glyphs measure, never broken inside, and breaking from its neighbours as its first
    /// and last characters would.
    fn push_composition(&mut self, item: usize, font: usize, text: &str, run: RunTransform, wraps_before: bool, sa_fallback: bool) {
        let (Some(first), Some(last)) = (text.chars().next(), text.chars().last()) else { return };
        if wraps_before && self.prev.is_some_and(|prev| prev.breaks_before(break_class_opts(first, sa_fallback))) {
            if let Some(seg) = self.out.segs.iter_mut().rev().find(|s| !matches!(s.kind, SegKind::Open | SegKind::Bidi)) {
                seg.break_after = true;
            }
        }
        let start = self.out.buf.len();
        for ch in text.chars() {
            apply_text_transform(&mut self.out.buf, ch, run, &mut self.capitalize);
        }
        let width = crate::text_combine::advance(&self.out.fonts[font].font);
        self.line_x += width;
        let end = self.out.buf.len();
        self.out.segs.push(Seg { start, end, width, after_first_line: self.after_first_line, ..Seg::marker(SegKind::Word, item, font) });
        self.prev = Some(break_class_opts(last, sa_fallback));
        self.prev_char = Some(last);
        self.prev_space = false;
        self.prev_was_zwsp = false;
        self.prev_hyphen = false;
        self.pending_seg_break = None;
        self.trim_inner_leading = 0;
    }
}

pub(crate) fn segments(ctx: &mut Ctx, b: &BoxNode<'_>) -> Rc<Segs> {
    if let Some(s) = b.segs.borrow().as_ref() {
        // An intrinsic probe can build these before a formatting context
        // starts its own font trace. Its replay needs the inline fonts too.
        if ctx.fonts.record { ctx.fonts.trace.extend(s.fonts.iter().map(|f| f.font_id)); }
        return s.clone();
    }
    let segs = Rc::new(build_segments(ctx, b, None, None, 0.0));
    *b.segs.borrow_mut() = Some(segs.clone());
    segs
}

/// `basis` resolves percentage inline edges for joining barriers (zero for intrinsic sizing).
pub(crate) fn build_segments(ctx: &mut Ctx, b: &BoxNode<'_>, mut styles: Option<&crate::ifc::first_line::Styles>, cut: Option<(usize, usize)>, basis: f32) -> Segs {
    let root = styles.map_or(&*b.style, |fl| fl.get(&b.style));
    let mut sb = SegBuilder {
        after_first_line: false,
        markers: String::new(),
        has_discretionary_breaks: false,
        out: Segs { segs: Vec::new(), buf: String::new(), fonts: vec![font_info(ctx, root)], has_bidi: crate::bidi::unicode_bidi(&b.style) != "normal", source_marks: (styles.is_some() && cut.is_none()).then(Vec::new), first_line_fonts: None, first_line_hyphenated: false, joining: JoiningPlan::default() },
        prev_space: true,
        line_x: 0.0,
        prev: None,
        prev_char: None,
        prev_was_zwsp: false,
        pending_seg_break: None,
        trim_inner_leading: 0,
        capitalize: true,
        prev_hyphen: false,
        next_char: None,
        combine: None,
    };
    // The styles of the open inline boxes, with their fonts, white-space-trim flags,
    // `Open` segment index, and saved `prev_space` before entering `discard-inner`.
    let mut stack: Vec<(&Arc<ComputedStyle>, usize, u8, usize, bool)> = vec![(&b.style, 0, 0, 0, true)];
    // Shallowest stack index crossed since the previous real content item (exact LCA).
    let mut lca_depth: usize = 0;
    let opportunities = crate::line_break::hyphenate_en::for_items(&b.inline);
    let sigmas = crate::text_transform::contextual_sigmas(&b.inline);
    for (i, item) in b.inline.iter().enumerate() {
        if cut == Some((i, 0)) {
            crate::ifc::first_line::end_prefix(ctx, &mut sb, &mut stack);
            styles = None;
        }
        let top = (stack[stack.len() - 1].0, stack[stack.len() - 1].1);
        match item {
            InlineItem::Text { text, style, node, .. } => {
                if node.is_none() && style.box_style.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::UnicodeBidi)).is_some()
                    && !text.is_empty() && text.chars().all(crate::bidi::is_bidi_explicit_format) {
                    continue;
                }
                let text = sigmas.get(i).and_then(Option::as_deref).unwrap_or(text);
                let split = cut.filter(|&(item, pos)| item == i && pos > 0).map(|(_, pos)| pos);
                let points = opportunities.get(i).map_or(&[][..], Vec::as_slice);
                let prefix = split.map_or(text, |pos| &text[..pos]);
                let effective = styles.map_or(&**style, |fl| fl.get(style));
                let font = if Arc::ptr_eq(style, top.0) { top.1 } else {
                    sb.out.fonts.push(font_info(ctx, effective));
                    sb.out.fonts.len() - 1
                };
                let lca_style = stack[lca_depth.min(stack.len() - 1)].0;
                let after = join::next_text_char(&b.inline[i + 1..]);
                sb.next_char = split.and_then(|pos| text[pos..].chars().next()).or(after);
                if sb.push_text(ctx, i, prefix, effective, font, lca_style, points, 0) { lca_depth = stack.len() - 1; }
                sb.next_char = after;
                if let Some(pos) = split {
                    crate::ifc::first_line::end_prefix(ctx, &mut sb, &mut stack);
                    styles = None;
                    if pos < text.len() {
                        let top = stack.last().unwrap();
                        let normal = if Arc::ptr_eq(style, top.0) { top.1 } else {
                            sb.out.fonts.push(font_info(ctx, style));
                            sb.out.fonts.len() - 1
                        };
                        if sb.push_text(ctx, i, &text[pos..], style, normal, lca_style, points, pos) { lca_depth = stack.len() - 1; }
                    }
                }
            }
            InlineItem::Open { style, .. } => {
                // An isolated LTR marker need not force bidi resolution on
                // every list. RTL text, controls and other scopes still opt in.
                sb.out.has_bidi |= match crate::bidi::unicode_bidi(style) {
                    "normal" => false,
                    "isolate" if style.box_style.ext.as_ref().is_some_and(|e| e.is_marker) =>
                        style.inherited.direction == makepad_web_css::Direction::Rtl,
                    _ => true,
                };
                let trim = white_space_trim_flags(style);
                if trim & TRIM_BEFORE != 0 {
                    sb.discard_preceding_collapsible();
                }
                let saved_prev_space = sb.prev_space;
                if trim & TRIM_INNER != 0 {
                    sb.trim_inner_leading += 1;
                }
                sb.out.fonts.push(font_info(ctx, styles.map_or(&**style, |fl| fl.get(style))));
                let font = sb.out.fonts.len() - 1;
                let open_idx = sb.out.segs.len();
                stack.push((style, font, trim, open_idx, saved_prev_space));
                sb.out.segs.push(sb.marker(SegKind::Open, i, font));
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
                    sb.out.segs.push(sb.marker(SegKind::Close, i, closed_font));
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
                let mut seg = sb.marker(SegKind::Atomic, i, top.1);
                if let crate::box_tree::BoxKind::RubyColumn(boundary) = child.kind {
                    if child.children[0].inline.is_empty() {
                        // An annotation with no base does not interrupt the
                        // adjacent text's white-space or line-break context.
                        sb.out.segs.push(seg);
                        continue;
                    }
                    match boundary {
                        crate::ruby::Boundary::Soft => seg.break_after = true,
                        crate::ruby::Boundary::Emergency { min } => {
                            seg.ov_break_depth = 1;
                            seg.overflow_min_break_after = min;
                        }
                        crate::ruby::Boundary::Normal => {}
                    }
                }
                let edges = crate::ruby::base_edges(child);
                let edge_class = |ch| break_class_opts(ch, true);
                let first = edges.0.map_or(BreakClass::ATOMIC, edge_class);
                if wraps(lca_style) && sb.prev.is_some_and(|prev| prev.breaks_before(first)
                    || crate::text_hang::property(lca_style, makepad_web_css::PropId::LineBreak) == Some("anywhere")) {
                    seg.break_before = true;
                }
                sb.out.segs.push(seg);
                sb.prev_space = trim & TRIM_AFTER != 0;
                sb.prev = Some(edges.1.map_or(BreakClass::ATOMIC, edge_class));
                sb.prev_char = edges.1;
                sb.prev_was_zwsp = false;
                sb.prev_hyphen = false;
                sb.pending_seg_break = None;
                sb.trim_inner_leading = 0;
                sb.capitalize = true;
                lca_depth = stack.len() - 1;
            }
            InlineItem::Float(_) => sb.out.segs.push(sb.marker(SegKind::Float, i, top.1)),
            InlineItem::OutOfFlow(_) => sb.out.segs.push(sb.marker(SegKind::OutOfFlow, i, top.1)),
            InlineItem::Break(_) => {
                if top.0.box_style.ext.as_ref().is_some_and(|e| e.inlinify_children) { continue; }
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
    if matches!(b.kind, crate::box_tree::BoxKind::RubyLevel(..)) {
        // A ruby cell edge is not a line ending. Preserved separators at
        // its end still participate in the paired advance.
        for seg in &mut sb.out.segs {
            seg.hang_uncond = false;
            seg.hang_cond = false;
        }
    }
    crate::text_hang::defer_avoided_breaks(&mut sb.out, b);
    join::apply_joining(ctx, &mut sb.out, b, basis);
    crate::text_hang::measure_punctuation(&mut sb.out);
    autospace::measure(&mut sb.out);
    crate::text_hang::measure_intrinsic_hanging(ctx, &mut sb.out, b);
    // Discretionary glyphs occupy a separate tail. Ordinary text stays
    // contiguous even when an unbroken word crosses inline elements.
    if sb.has_discretionary_breaks {
        let tail = sb.out.buf.len();
        for seg in &mut sb.out.segs {
            if seg.hyphen_end != 0 {
                seg.hyphen_start = tail + seg.hyphen_start - 1;
                seg.hyphen_end = tail + seg.hyphen_end - 1;
            }
        }
        sb.out.buf.push_str(&sb.markers);
    }
    sb.out
}
