//! End-of-line whitespace processing for CSS Text.
#![forbid(unsafe_code)]

use makepad_web_css::{ComputedStyle, PropId};
use crate::bfc::Ctx;
use crate::ifc::{LineEnd, Piece, PieceKind};
use crate::inline_segs::{Seg, SegBuilder, SegKind, Segs};

impl SegBuilder {
    pub(crate) fn soft_hyphen(
        &mut self, ctx: &mut Ctx, word: &mut Option<usize>, item: usize, font: usize, split: u8, style: &ComputedStyle,
    ) {
        if word.is_some() {
            self.end_word(ctx, word, item, font, false, split);
        } else {
            let at = self.out.buf.len();
            let mut carrier = Seg::marker(SegKind::Word, item, font);
            carrier.start = at;
            carrier.end = at;
            carrier.split = split;
            self.out.segs.push(carrier);
        }
        self.has_discretionary_breaks = true;
        let start = self.markers.len();
        if let Some(s) = hyphenate_character(style) {
            self.markers.push_str(&s);
        } else {
            let wide = ctx.measurer.measure_width(&self.out.fonts[font].font, "‐") > 0.0;
            self.markers.push(if wide { '‐' } else { '-' });
        }
        if let Some(seg) = self.out.segs.last_mut() {
            seg.hyphen_start = start + 1;
            seg.hyphen_end = self.markers.len() + 1;
        }
    }

    /// A discretionary hyphen at the end of a paragraph cannot split a word.
    /// Ignore intervening box edges when finding its carrier.
    pub(crate) fn drop_terminal_hyphen(&mut self) {
        for seg in self.out.segs.iter_mut().rev() {
            match seg.kind {
                SegKind::Open | SegKind::Close | SegKind::Bidi | SegKind::OutOfFlow | SegKind::Float => {}
                SegKind::Word => {
                    seg.hyphen_end = 0;
                    if seg.start < seg.end { break; }
                }
                _ => break,
            }
        }
    }
}

pub(crate) fn property(style: &ComputedStyle, prop: PropId) -> Option<&str> {
    style.inherited.ext.as_ref()?.extra(prop)
}

pub(crate) fn hyphenate_limit_lines(style: &ComputedStyle) -> Option<u32> {
    property(style, PropId::HyphenateLimitLines)?.parse().ok()
}

pub(crate) fn hyphenate_character(style: &ComputedStyle) -> Option<String> {
    let quoted = property(style, PropId::HyphenateCharacter)?;
    if !quoted.starts_with('"') { return None; }
    // Use the CSS tokenizer to decode the computed string's escapes.
    match makepad_web_css::tokenize(quoted).pop()? {
        makepad_web_css::Token::String(s) => Some(s.into()),
        _ => None,
    }
}

use crate::ifc::{Align, Lines};
use makepad_web_css::TextAlign;

pub(crate) fn line_alignments(style: &ComputedStyle, ltr: bool) -> (Align, Align) {
    let start = if ltr { Align::Left } else { Align::Right };
    let end = if ltr { Align::Right } else { Align::Left };
    let justify_all = style.inherited.ext.as_ref().and_then(|e| e.text_align_css) == Some("justify-all");
    let regular = match style.inherited.text_align {
        _ if justify_all => Align::Justify,
        TextAlign::Left => Align::Left,
        TextAlign::Right => Align::Right,
        TextAlign::Center => Align::Center,
        TextAlign::Start => start,
        TextAlign::End => end,
        TextAlign::Justify => Align::Justify,
    };
    let last = match property(style, PropId::TextAlignLast) {
        Some("start") => start,
        Some("end") => end,
        Some("left") => Align::Left,
        Some("right") => Align::Right,
        Some("center") => Align::Center,
        Some("justify") => Align::Justify,
        _ if regular == Align::Justify && !justify_all => start,
        _ => regular,
    };
    (regular, last)
}

/// `hanging-punctuation` (bits 1..8) and the CSS Text 4 `text-spacing-trim` line-end
/// trim of fullwidth closing punctuation (`TRIM_*`), which hangs half the glyph's advance.
#[derive(Clone, Copy, Default)]
pub(crate) struct Hang(u8);

const TRIM_END: u8 = 16;
const TRIM_END_IF_OVERFLOW: u8 = 32;
const TRIM_BRACKET_IF_OVERFLOW: u8 = 64;

impl Hang {
    pub(crate) fn from_style(style: &ComputedStyle) -> Self {
        let mut flags = 0;
        if let Some(value) = property(style, PropId::HangingPunctuation) {
            for keyword in value.split_ascii_whitespace() {
                flags |= match keyword { "first" => 1, "last" => 2, "allow-end" => 4, "force-end" => 8, _ => 0 };
            }
        }
        // `trim-start` trims closing punctuation only when it would overflow.
        flags |= match property(style, PropId::TextSpacingTrim).and_then(|v| v.split_ascii_whitespace().next()) {
            Some("trim-start") => TRIM_END_IF_OVERFLOW,
            Some("trim-both" | "trim-all") => TRIM_END,
            _ => 0,
        };
        Self(flags)
    }

    pub(crate) fn active(self) -> bool { self.0 != 0 }

    /// Whether `hanging-punctuation` is set (the trims hang nothing in intrinsic sizes).
    pub(crate) fn hangs(self) -> bool { self.0 & 15 != 0 }

    /// `Some(conditional)` when a fullwidth closing `ch` at the line's end has its
    /// outer half trimmed; a conditional trim only takes what overflows.
    pub(crate) fn trims_end(self, ch: char) -> Option<bool> {
        if !fullwidth_closing(ch) {
            None
        } else if self.0 & TRIM_END != 0 {
            Some(false)
        } else {
            (self.0 & TRIM_END_IF_OVERFLOW != 0 || self.0 & TRIM_BRACKET_IF_OVERFLOW != 0 && closing(ch)).then_some(true)
        }
    }

    pub(crate) fn accepts(self, ch: char, start: bool, last: bool, overflow: bool) -> bool {
        if start { return self.0 & 1 != 0 && (opening(ch) || quote(ch) || ch == '　'); }
        (last && self.0 & 2 != 0 && (closing(ch) || quote(ch))) ||
            ((self.0 & 8 != 0 || (overflow && self.0 & 4 != 0)) &&
             matches!(ch, ',' | '.' | '،' | '۔' | '、' | '。' | '，' | '．' | '﹐' | '﹑' | '﹒' | '｡' | '､'))
    }
}

/// Fullwidth closing brackets and the ideographic comma and full stop.
fn fullwidth_closing(ch: char) -> bool {
    matches!(ch as u32, 0x3001 | 0x3002 | 0x3009 | 0x300B | 0x300D | 0x300F | 0x3011 | 0x3015 | 0x3017 | 0x3019
        | 0x301B | 0x301E | 0x301F | 0xFF09 | 0xFF0C | 0xFF0E | 0xFF3D | 0xFF5D | 0xFF60 | 0xFF63)
}

#[derive(Clone, Copy, PartialEq)]
enum Punctuation {
    Open, Close, Middle, NarrowOpen, NarrowClose, Other,
}

#[derive(Clone, Copy, PartialEq)]
enum TrimMode {
    Normal, SpaceAll, SpaceFirst, TrimStart, TrimAll,
}

/// CSS Text 4 fullwidth punctuation collapsing. The measurer reports advances
/// but not ink extents, so use the language's conventional punctuation placement.
#[derive(Clone, Copy)]
pub(crate) struct SpacingTrim {
    mode: TrimMode,
    vertical: bool,
    chinese: bool,
    traditional: bool,
}

impl SpacingTrim {
    pub(crate) fn from_style(style: &ComputedStyle) -> Self {
        let vertical = style.inherited.writing_mode().is_vertical();
        let mut mode = match property(style, PropId::TextSpacingTrim) {
            Some("space-all") => TrimMode::SpaceAll,
            Some("space-first") => TrimMode::SpaceFirst,
            Some("trim-start" | "trim-both") => TrimMode::TrimStart,
            Some("trim-all") => TrimMode::TrimAll,
            _ => TrimMode::Normal,
        };
        if property(style, PropId::FontVariantEastAsian).is_some_and(|v| v.contains("proportional-width")) {
            mode = TrimMode::SpaceAll;
        }
        // Explicit advance features supersede automatic punctuation spacing.
        if let Some(settings) = property(style, PropId::FontFeatureSettings) {
            let (half, proportional) = if vertical { ("\"vhal\"", "\"vpal\"") } else { ("\"halt\"", "\"palt\"") };
            for entry in settings.split(", ") {
                let (tag, value) = entry.split_once(' ').unwrap_or((entry, "1"));
                if value == "0" { continue; }
                if tag == half {
                    mode = TrimMode::TrimAll;
                    break;
                }
                if matches!(tag, "\"hwid\"" | "\"pwid\"") || tag == proportional {
                    mode = TrimMode::SpaceAll;
                }
            }
        }
        let mut tags = style.inherited.lang().unwrap_or("").split('-');
        let chinese = tags.next().is_some_and(|s| s.eq_ignore_ascii_case("zh"));
        let traditional = chinese && tags.any(|s| ["Hant", "TW", "HK", "MO"].iter().any(|t| s.eq_ignore_ascii_case(t)));
        Self { mode, vertical, chinese, traditional }
    }

    /// The blank portion of the em adjacent to an overhanging annotation.
    pub(crate) fn ruby_blank(self, ch: char, before: bool) -> f32 {
        match self.classify(ch) {
            Punctuation::Middle => 0.25,
            Punctuation::Close if before => 0.5,
            Punctuation::Open if !before => 0.5,
            _ => 0.,
        }
    }

    fn classify(self, ch: char) -> Punctuation {
        use Punctuation::*;
        match ch {
            '　' | '・' | '·' | '‧' => Middle,
            '、' | '。' | '，' | '．' if self.traditional => Middle,
            '：' | '；' if self.vertical && (ch == '；' || self.chinese) => Other,
            '：' | '；' if self.chinese && !self.traditional => Close,
            '：' | '；' => Middle,
            '‘' | '“' if self.chinese => Open,
            '’' | '”' if self.chinese => Close,
            '‘' | '“' => NarrowOpen,
            '’' | '”' => NarrowClose,
            _ if fullwidth_closing(ch) && ch != '｣' => Close,
            _ if matches!(ch, '〈'..='〝' | '（' | '［' | '｛' | '｟') && opening(ch) => Open,
            _ if opening(ch) => NarrowOpen,
            _ if closing(ch) => NarrowClose,
            _ => Other,
        }
    }
}

impl crate::TextFragment {
    /// Inline offset of an isolated half-width mark's original full-width glyph.
    pub fn punctuation_offset(&self, em: f32) -> f32 {
        if !self.trimmed { return 0.; }
        match self.text.chars().next() {
            Some('‘' | '“') => -0.5 * em,
            Some(ch) if opening(ch) => -0.5 * em,
            Some('・' | '·' | '‧' | '：' | '；') => -0.25 * em,
            _ => 0.,
        }
    }
}

/// Trim an isolated punctuation cluster, preserving any author letter spacing.
fn trim_cell(segs: &mut Segs, i: usize) {
    let seg = &mut segs.segs[i];
    if seg.trimmed { return; }
    let font = &segs.fonts[seg.font].font;
    let advance = seg.width - font.letter_spacing;
    if (advance - font.size_px).abs() <= crate::bfc::EPS && advance > 0.0 {
        seg.width -= advance * 0.5;
        seg.trimmed = true;
    }
}

/// Resolve each adjacent pair once, in logical order across inline boundaries.
/// A closing and an opening glyph share one reduction on the smaller side,
/// with the opening glyph taking it at equal sizes.
pub(crate) fn measure_punctuation(segs: &mut Segs) {
    use Punctuation::*;
    if segs.buf.is_ascii() { return; }
    let mut previous: Option<(usize, Punctuation, f32)> = None;
    let mut start = true;
    for i in 0..segs.segs.len() {
        let s = &segs.segs[i];
        match s.kind {
            SegKind::Word | SegKind::Space if s.start < s.end => {}
            SegKind::Atomic | SegKind::Break => {
                previous = None;
                start = s.kind == SegKind::Break;
                continue;
            }
            _ => continue,
        }
        let text = &segs.buf[s.start..s.end];
        let trim = segs.fonts[s.font].trim;
        let size = segs.fonts[s.font].font.size_px;
        let ch = text.chars().next().unwrap();
        let class = trim.classify(ch);
        let last = if ch.len_utf8() == text.len() { class } else { trim.classify(text.chars().next_back().unwrap()) };
        let barrier = s.autospace_barrier_after;
        let pairs = matches!(trim.mode, TrimMode::Normal | TrimMode::TrimStart | TrimMode::SpaceFirst);
        if class == Close && pairs && closing(ch) {
            // A bracket has a blank trailing half. For dots and colons whose
            // ink bounds the measurer cannot report, leave default wrapping alone.
            segs.fonts[s.font].hang.0 |= TRIM_BRACKET_IF_OVERFLOW;
        }
        if class == Open && pairs {
            let font = &segs.fonts[s.font].font;
            if (s.width - font.letter_spacing - font.size_px).abs() <= crate::bfc::EPS {
                segs.segs[i].trim_at_wrap = Some(trim.mode != TrimMode::Normal);
            }
        }
        if trim.mode == TrimMode::TrimAll && (matches!(class, Open | Close) || class == Middle && ch != '　')
            || start && trim.mode == TrimMode::TrimStart && class == Open {
            trim_cell(segs, i);
        }
        if pairs {
            match (previous, class) {
                (Some((j, Close, before)), Open) if before < size => trim_cell(segs, j),
                (Some((_, Open | NarrowOpen | Close | Middle, _)), Open) => trim_cell(segs, i),
                (Some((j, Close, _)), Close | NarrowClose | Middle) => trim_cell(segs, j),
                _ => {}
            }
        }
        previous = (pairs && !barrier && last != Other).then_some((i, last, size));
        start = false;
    }
}

// Unicode General_Category Ps.
fn opening(ch: char) -> bool {
    matches!(ch as u32,
        0x28 | 0x5B | 0x7B | 0xF3A | 0xF3C | 0x169B | 0x201A | 0x201E |
        0x2045 | 0x207D | 0x208D | 0x2308 | 0x230A | 0x2329 | 0x2768 | 0x276A |
        0x276C | 0x276E | 0x2770 | 0x2772 | 0x2774 | 0x27C5 | 0x27E6 | 0x27E8 |
        0x27EA | 0x27EC | 0x27EE | 0x2983 | 0x2985 | 0x2987 | 0x2989 | 0x298B |
        0x298D | 0x298F | 0x2991 | 0x2993 | 0x2995 | 0x2997 | 0x29D8 | 0x29DA |
        0x29FC | 0x2E22 | 0x2E24 | 0x2E26 | 0x2E28 | 0x2E42 | 0x3008 | 0x300A |
        0x300C | 0x300E | 0x3010 | 0x3014 | 0x3016 | 0x3018 | 0x301A | 0x301D |
        0xFD3F | 0xFE17 | 0xFE35 | 0xFE37 | 0xFE39 | 0xFE3B | 0xFE3D | 0xFE3F |
        0xFE41 | 0xFE43 | 0xFE47 | 0xFE59 | 0xFE5B | 0xFE5D | 0xFF08 | 0xFF3B |
        0xFF5B | 0xFF5F | 0xFF62)
}

// Unicode General_Category Pe.
fn closing(ch: char) -> bool {
    matches!(ch as u32,
        0x29 | 0x5D | 0x7D | 0xF3B | 0xF3D | 0x169C | 0x2046 | 0x207E |
        0x208E | 0x2309 | 0x230B | 0x232A | 0x2769 | 0x276B | 0x276D | 0x276F |
        0x2771 | 0x2773 | 0x2775 | 0x27C6 | 0x27E7 | 0x27E9 | 0x27EB | 0x27ED |
        0x27EF | 0x2984 | 0x2986 | 0x2988 | 0x298A | 0x298C | 0x298E | 0x2990 |
        0x2992 | 0x2994 | 0x2996 | 0x2998 | 0x29D9 | 0x29DB | 0x29FD | 0x2E23 |
        0x2E25 | 0x2E27 | 0x2E29 | 0x3009 | 0x300B | 0x300D | 0x300F | 0x3011 |
        0x3015 | 0x3017 | 0x3019 | 0x301B | 0x301E..=0x301F | 0xFD3E | 0xFE18 | 0xFE36 |
        0xFE38 | 0xFE3A | 0xFE3C | 0xFE3E | 0xFE40 | 0xFE42 | 0xFE44 | 0xFE48 |
        0xFE5A | 0xFE5C | 0xFE5E | 0xFF09 | 0xFF3D | 0xFF5D | 0xFF60 | 0xFF63)
}

// Unicode General_Category Pf, Pi and ASCII quotation marks.
fn quote(ch: char) -> bool {
    matches!(ch as u32,
        0x22 | 0x27 | 0xAB | 0xBB | 0x2018..=0x2019 | 0x201B..=0x201D | 0x201F | 0x2039..=0x203A |
        0x2E02..=0x2E05 | 0x2E09..=0x2E0A | 0x2E0C..=0x2E0D | 0x2E1C..=0x2E1D | 0x2E20..=0x2E21)
}

/// Remove unconditional hanging advances from intrinsic widths while keeping the
/// full glyph advance available for paint. Box edges bound the eligible text.
pub(crate) fn measure_intrinsic_hanging(ctx: &mut Ctx, segs: &mut Segs, b: &crate::box_tree::BoxNode<'_>) {
    if !segs.fonts.iter().any(|f| f.hang.hangs()) { return; }
    let mut at_start = b.first_formatted_line;
    let mut last_text = None;
    let mut end_edges = Vec::new();
    let mut deduct = |s: &mut Seg, start: bool, last: bool| {
        let font = &segs.fonts[s.font];
        let text = &segs.buf[s.start..s.end];
        let ch = if start { text.chars().next() } else { text.chars().next_back() };
        if let Some(ch) = ch.filter(|&ch| font.hang.accepts(ch, start, last, false)) {
            let advance = ctx.measurer.measure_width(&font.font, ch.encode_utf8(&mut [0; 4])).min(s.width);
            s.width -= advance;
            s.intrinsic_hang += advance;
        }
    };
    for i in 0..segs.segs.len() {
        let s = &mut segs.segs[i];
        match s.kind {
            SegKind::Word | SegKind::Space => {
                if s.start == s.end || (s.kind == SegKind::Space && !s.preserved) { continue; }
                if at_start { deduct(s, true, false); }
                at_start = false;
                last_text = Some(i);
            }
            SegKind::Open => {
                if let crate::box_tree::InlineItem::Open { style, .. } = &b.inline[s.item] {
                    let edges = crate::bfc::box_edges(style, 0.0);
                    let left = edges.border.left + edges.padding.left;
                    let right = edges.border.right + edges.padding.right;
                    let (start, end) = if style.inherited.direction == makepad_web_css::Direction::Ltr {
                        (left, right)
                    } else { (right, left) };
                    end_edges.push(end);
                    if start != 0.0 { at_start = false; last_text = None; }
                }
            }
            SegKind::Close if end_edges.pop().unwrap_or(0.0) != 0.0 => { at_start = false; last_text = None; }
            SegKind::Atomic => { at_start = false; last_text = None; }
            SegKind::Break => {
                if let Some(index) = last_text.take() { deduct(&mut segs.segs[index], false, false); }
                at_start = false;
            }
            _ => {}
        }
    }
    if let Some(index) = last_text { deduct(&mut segs.segs[index], false, true); }
}

#[derive(Clone, Copy)]
struct HangingGlyph {
    byte: usize,
    advance: f32,
    conditional: bool,
}

impl Lines<'_, '_> {
    /// An inline's nonzero edge or an atomic inline prevents the next character from
    /// hanging. `hanging-punctuation` hangs the whole glyph (at the start, only on the
    /// first formatted line); a `text-spacing-trim` end trim hangs half a fullwidth one.
    fn punctuation<'p>(&self, ctx: &mut Ctx, pieces: impl Iterator<Item = &'p Piece>,
        start_edge: bool, last: bool) -> Option<HangingGlyph> {
        let first = self.first_line && self.b.first_formatted_line;
        for piece in pieces {
            if piece.dropped || piece.hung { continue; }
            match piece.kind {
                PieceKind::Text { start, end, font, collapsible, space, .. } => {
                    if start == end || (space && collapsible) { continue; }
                    let f = &self.segs.fonts[font];
                    if !f.hang.active() { return None; }
                    let mut chars = self.segs.buf[start..end].char_indices();
                    let (i, ch) = if start_edge { chars.next()? } else { chars.next_back()? };
                    let advance = |ctx: &mut Ctx| ctx.measurer.measure_width(&f.font, ch.encode_utf8(&mut [0; 4]));
                    if (first || !start_edge) && f.hang.accepts(ch, start_edge, last, true) {
                        return Some(HangingGlyph {
                            byte: start + i,
                            advance: advance(ctx),
                            conditional: !f.hang.accepts(ch, start_edge, last, false),
                        });
                    }
                    if start_edge || piece.trimmed { return None; }
                    let conditional = f.hang.trims_end(ch)?;
                    let full = advance(ctx);
                    // Only a fullwidth glyph has a blank half to trim.
                    return (full >= 0.75 * f.font.size_px).then(|| HangingGlyph { byte: start + i, advance: full / 2.0, conditional });
                }
                PieceKind::Open(_) | PieceKind::Close(_) if piece.width == 0. => continue,
                PieceKind::OutOfFlow(_) => continue,
                _ => return None,
            }
        }
        None
    }

    pub(crate) fn fit_hang(&self, ctx: &mut Ctx, pieces: &[Piece], last: bool) -> f32 {
        if !self.has_hanging { return 0.; }
        let start = self.punctuation(ctx, self.pieces.iter().chain(pieces), true, false);
        let tail = self.punctuation(ctx, pieces.iter().rev(), false, last)
            .filter(|t| start.is_none_or(|s| t.byte != s.byte));
        start.map_or(0.0, |s| s.advance) + tail.map_or(0.0, |t| t.advance)
    }

    pub(crate) fn align_line(&mut self, ctx: &mut Ctx, pieces: &[Piece], width: &mut f32, end: LineEnd) {
        self.align = if end == LineEnd::Wrap { self.alignments.0 } else { self.alignments.1 };
        if !self.has_hanging { return; }
        let start = self.punctuation(ctx, pieces.iter(), true, false);
        let tail = self.punctuation(ctx, pieces.iter().rev(), false, end == LineEnd::Last)
            .filter(|t| start.is_none_or(|s| t.byte != s.byte));
        let start = start.map_or(0.0, |s| s.advance);
        let tail = tail.map_or(0.0, |t| {
            if t.conditional { t.advance.min((*width - start - self.avail).max(0.0)) } else { t.advance }
        });
        *width -= start + tail;
        (self.left_hang, self.right_hang) = if self.ltr { (start, tail) } else { (tail, start) };
    }
}

/// Joining controls are removed by UAX #9 X9 for reordering, but the
/// shaper needs the original character in the same run as its neighbor.
pub(crate) fn resolve_bidi(segs: &Segs, block: &crate::box_tree::BoxNode<'_>) -> Option<crate::bidi::BidiData> {
    let mut bidi = crate::bidi::resolve_segs_bidi(segs, block)?;
    if !segs.buf.contains(['\u{200c}', '\u{200d}']) { return Some(bidi); }
    for s in &segs.segs {
        if s.kind != SegKind::Word { continue; }
        let text = &segs.buf[s.start..s.end];
        for (i, ch) in text.char_indices().filter(|(_, c)| matches!(c, '\u{200c}' | '\u{200d}')) {
            let neighbor = text[..i].char_indices().next_back()
                .or_else(|| text[i + ch.len_utf8()..].chars().next().map(|c| (i + ch.len_utf8(), c)));
            if let Some((j, _)) = neighbor {
                bidi.byte_levels[s.start + i] = bidi.byte_levels[s.start + j];
            }
        }
    }
    Some(bidi)
}

/// Internal soft opportunities in an avoid box are a last resort. Keep them
/// for min-content sizing and for a box that cannot fit even on a fresh line.
pub(crate) fn defer_avoided_breaks(segs: &mut Segs, b: &crate::box_tree::BoxNode<'_>) {
    use crate::box_tree::InlineItem;
    let avoids = |item: &InlineItem<'_>| matches!(item, InlineItem::Open { style, .. }
        if style.box_style.ext.as_ref().and_then(|e| e.extra(PropId::WrapInside)) == Some("avoid"));
    if !b.inline.iter().any(avoids) { return; }
    let mut stack = Vec::new();
    let mut depth = 0usize;
    let mut pending = None;
    for i in 0..segs.segs.len() {
        let s = &segs.segs[i];
        if s.kind == SegKind::Close {
            depth -= usize::from(stack.pop().unwrap_or(false));
            continue;
        }
        if let Some(j) = pending.take() {
            let prev: &mut Seg = &mut segs.segs[j];
            if depth > 0 {
                prev.break_after = false;
                // The deeper the avoid box, the later its break is taken.
                prev.ov_break_depth = depth.min(u8::MAX as usize) as u8;
                prev.overflow_min_break_after = true;
            }
        }
        let s = &segs.segs[i];
        if s.kind == SegKind::Open {
            let avoid = avoids(&b.inline[s.item]);
            depth += usize::from(avoid);
            stack.push(avoid);
        }
        if s.break_after { pending = Some(i); }
    }
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{style_ext::InheritedExt, BoxStyle, ComputedStyle, Display, PropId};
    use makepad_web_types::{FontMetrics, FontSpec, Size, TextMeasurer};
    use std::sync::Arc;

    /// 0.6em per character, 1em for CJK ones (fullwidth punctuation included).
    struct CjkMeasurer;

    impl TextMeasurer for CjkMeasurer {
        fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
            FontMetrics { ascent: font.size_px * 0.8, descent: font.size_px * 0.2, line_height: font.size_px }
        }
        fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
            let em: f32 = text.chars().map(|c| if crate::line_break::is_cjk(c) { 1.0 } else { 0.6 }).sum();
            em * font.size_px + font.spacing(text)
        }
    }

    fn style(display: Display, inherited: &[(PropId, &str)], boxed: &[(PropId, &str)]) -> ComputedStyle {
        let mut s = ComputedStyle { box_style: BoxStyle { display, ..Default::default() }, ..Default::default() };
        let inh = Arc::make_mut(&mut s.inherited);
        inh.font_size = 10.0;
        if !inherited.is_empty() {
            let mut ext = InheritedExt::default();
            for &(id, v) in inherited {
                ext.set_extra(id, Some(v.into()));
            }
            inh.ext = Some(Arc::new(ext));
        }
        for &(id, v) in boxed {
            s.box_style.ext.get_or_insert_with(Default::default).set_extra(id, Some(v.into()));
        }
        s
    }

    /// The text of each line of `root`, laid out `width` wide.
    fn lines(root: LayoutInputNode, width: f32) -> Vec<String> {
        let tree = compute_layout(&root, Size::new(width, 400.0), &mut CjkMeasurer);
        tree.nodes[0].lines.iter().map(|l| l.items.iter().filter_map(|i| match i {
            LineItem::Text(t) => Some(t.text.as_str()),
            _ => None,
        }).collect::<String>().trim().to_string()).collect()
    }

    #[test]
    fn fullwidth_punctuation_collapses_only_the_inner_blank_half() {
        let runs = |text, props: &[(PropId, &str)]| {
            let root = LayoutInputNode::element(1, "div", style(Display::Block, props, &[]),
                vec![LayoutInputNode::text(2, text)]);
            let tree = compute_layout(&root, Size::new(200.0, 100.0), &mut CjkMeasurer);
            tree.nodes[0].lines[0].items.iter().filter_map(|item| match item {
                LineItem::Text(t) => Some((t.text.clone(), t.rect.x, t.rect.width)),
                _ => None,
            }).collect::<Vec<_>>()
        };
        for pair in ["」「", "（「", "・（", "　（"] {
            let widths: Vec<_> = runs(pair, &[]).into_iter().map(|(_, x, w)| (x, w)).collect();
            assert_eq!(widths, [(0., 10.), (10., 5.)], "{pair}");
        }
        for pair in ["）、", "」。", "。・", "）　"] {
            let widths: Vec<_> = runs(pair, &[]).into_iter().map(|(_, x, w)| (x, w)).collect();
            assert_eq!(widths, [(0., 5.), (5., 10.)], "{pair}");
        }
        let space = (PropId::TextSpacingTrim, "space-all");
        assert_eq!(runs("（）", &[]), [("（）".into(), 0., 20.)]);
        assert_eq!(runs("）（", &[space]), [("）（".into(), 0., 20.)]);
        assert_eq!(runs("）", &[space, (PropId::FontFeatureSettings, "\"halt\"")]), [("）".into(), 0., 5.)]);
        assert_eq!(runs("）", &[space, (PropId::FontFeatureSettings, "\"halt\" 0")]), [("）".into(), 0., 10.)]);
    }

    #[test]
    fn adjacent_punctuation_across_sizes_and_after_text_fit() {
        let mut larger = style(Display::Inline, &[], &[]);
        Arc::make_mut(&mut larger.inherited).font_size = 20.;
        let root = LayoutInputNode::element(1, "div", style(Display::Block, &[], &[]),
            vec![LayoutInputNode::text(2, "）"), LayoutInputNode::element(3, "span", larger, vec![LayoutInputNode::text(4, "（")])]);
        let widths = |root, width| {
            let tree = compute_layout(&root, Size::new(width, 100.), &mut CjkMeasurer);
            tree.nodes[0].lines[0].items.iter().filter_map(|item| match item {
                LineItem::Text(t) => Some(t.rect.width),
                _ => None,
            }).collect::<Vec<_>>()
        };
        assert_eq!(widths(root, 100.), [5., 20.]);
        let fit = style(Display::Block, &[(PropId::TextFit, "grow"), (PropId::TextSpacingTrim, "trim-start")], &[]);
        assert_eq!(widths(LayoutInputNode::element(1, "div", fit, vec![LayoutInputNode::text(2, "（国")]), 30.), [10., 20.]);
    }

    #[test]
    fn fullwidth_opening_tracks_actual_line_start() {
        let div = |trim, text| LayoutInputNode::element(1, "div",
            style(Display::Block, &[(PropId::TextSpacingTrim, trim)], &[]), vec![LayoutInputNode::text(2, text)]);
        assert_eq!(lines(div("trim-start", "（国国国（国国国"), 36.), ["（国国国", "（国国国"]);
        assert_eq!(lines(div("space-first", "（国国国"), 36.), ["（国国", "国"]);
        assert_eq!(lines(div("normal", "国国）（国国国"), 36.), ["国国）", "（国国", "国"]);
        assert_eq!(lines(div("space-first", "国国）（国国国"), 36.), ["国国）", "（国国国"]);
    }

    #[test]
    fn text_spacing_trim_end_and_wrap_inside_avoid_depth() {
        let div = |trim: &str| LayoutInputNode::element(1, "div",
            style(Display::Block, &[(PropId::TextSpacingTrim, trim)], &[]), vec![LayoutInputNode::text(2, "国国国）国国国）")]);
        // 36px fits 3.5 ideographs: only a line-end `）` trimmed to half width fits a fourth.
        assert_eq!(lines(div("trim-start"), 36.0), ["国国国）", "国国国）"], "trim-start: the line-end ） is trimmed");
        assert_eq!(lines(div("trim-both"), 36.0), ["国国国）", "国国国）"], "trim-both: likewise");
        assert_eq!(lines(div("normal"), 36.0), ["国国国）", "国国国）"], "normal trims the overflowing closing mark");
        assert_eq!(lines(div("space-all"), 36.0)[0], "国国", "space-all: ） keeps its full width and cannot start a line");
        assert_eq!(lines(div("trim-start"), 100.0), ["国国国）国国国）"], "a line that fits is not changed");

        // CSS Text 4 `wrap-inside: avoid`: a break in an outer avoid box is taken before one
        // in an inner box, even when the inner one would fit more on the line.
        let avoid = |id, ch| LayoutInputNode::element(id, "span", style(Display::Inline, &[], &[(PropId::WrapInside, "avoid")]), ch);
        let t = LayoutInputNode::text;
        let root = LayoutInputNode::element(1, "div", style(Display::Block, &[], &[]),
            vec![avoid(10, vec![t(11, "A "), avoid(20, vec![t(21, "B "), avoid(30, vec![t(31, "C D")])])])]);
        assert_eq!(lines(root, 33.0), ["A", "B C D"], "the outermost avoid box breaks first");
    }
}
