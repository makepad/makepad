//! CSS Text 3 §2.1 text transformations (`uppercase`, `lowercase`, `capitalize`
//! with Unicode titlecase, `full-width`, `full-size-kana`) and §8 letter/word
//! spacing resolution & trailing-edge helpers.
#![forbid(unsafe_code)]

#[path = "text_case_lang.rs"]
pub(crate) mod lang;

use crate::bfc::Ctx;
use crate::inline_segs::{Seg, SegBuilder, SegKind};
use crate::line_break::is_segment_break_removable;
use crate::text_hang::property;
use makepad_web_css::{ComputedStyle, PropId, TextTransform};
use makepad_web_types::FontSpec;

pub(crate) const TRIM_BEFORE: u8 = 1;
pub(crate) const TRIM_AFTER: u8 = 2;
pub(crate) const TRIM_INNER: u8 = 4;

/// Bitmask of CSS Text 4 `white-space-trim` flags on `style`.
pub(crate) fn white_space_trim_flags(style: &ComputedStyle) -> u8 {
    let Some(s) = style.box_style.ext.as_ref().and_then(|e| e.extra(PropId::WhiteSpaceTrim)) else {
        return 0;
    };
    let mut flags = 0u8;
    for w in s.split_ascii_whitespace() {
        match w {
            "discard-before" => flags |= TRIM_BEFORE,
            "discard-after" => flags |= TRIM_AFTER,
            "discard-inner" => flags |= TRIM_INNER,
            _ => {}
        }
    }
    flags
}

/// Collapses ASCII white space and transforms forced line breaks inside
/// a `text-overflow: "<string>"` value per CSS Overflow 4 §4.1 & CSS Text 3 §4.1.2.
pub(crate) fn collapse_ellipsis_string(raw: &str) -> String {
    let is_forced_break = |ch: char| {
        matches!(ch, '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}')
    };
    if !raw.chars().any(|ch| ch == '\t' || is_forced_break(ch)) {
        return raw.to_owned();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if is_forced_break(ch) {
            let before = out.chars().last();
            while i < chars.len() && (is_forced_break(chars[i]) || matches!(chars[i], ' ' | '\t')) {
                i += 1;
            }
            let after = chars.get(i).copied();
            let remove = before.is_some_and(is_segment_break_removable)
                && after.is_some_and(is_segment_break_removable);
            if !remove && !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        if ch == '\t' {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
        i += 1;
    }
    out
}

/// Use the computed case and decode the two extended keywords once per run.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RunTransform {
    pub(crate) case: TextTransform,
    pub full_width: bool,
    full_size_kana: bool,
}

impl RunTransform {
    pub fn for_style(style: &ComputedStyle) -> Self {
        let mut run = Self { case: style.inherited.text_transform, ..Self::default() };
        if let Some(css) = style.inherited.ext.as_ref().and_then(|e| e.text_transform_css.as_deref()) {
            for keyword in css.split_ascii_whitespace() {
                match keyword {
                    "full-width" => run.full_width = true,
                    "full-size-kana" => run.full_size_kana = true,
                    _ => {}
                }
            }
        }
        run
    }
}

/// True when `ch` is a Unicode combining mark that must not be separated from
/// its base character when breaking words (`word-break: break-all` / `overflow-wrap`).
pub(crate) fn is_combining_mark(ch: char) -> bool {
    let c = ch as u32;
    matches!(
        c,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x0EB1
            | 0x0EB4..=0x0EBC
            | 0x0EC8..=0x0ECD
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0x3099..=0x309A
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    )
}

/// Cursive script runs keep their joining forms when inter-character
/// justification expands adjacent Latin or ideographic text.
pub(crate) fn is_cursive(ch: char) -> bool {
    ch.is_alphabetic() && matches!(ch as u32, 0x0600..=0x074F | 0x0750..=0x077F |
        0x07C0..=0x07FF | 0x0840..=0x085F | 0x0860..=0x08FF | 0x1800..=0x18AF |
        0xFB50..=0xFDFF | 0xFE70..=0xFEFC | 0x10AC0..=0x10AFF | 0x10B80..=0x10BAF |
        0x10D00..=0x10D3F | 0x1E900..=0x1E95F)
}

/// CSS Text §8.2 preserves cursive connections across inline style boundaries.
pub(crate) fn boundary_tracking(spacing: f32, before: &str, after: &str) -> f32 {
    if spacing != 0.0 && before.chars().rev().find(|&c| !crate::line_break::is_grapheme_extend(c))
        .is_some_and(is_cursive) && after.chars().next().is_some_and(is_cursive) {
        0.0
    } else {
        spacing
    }
}

/// A format control or trailing mark cannot introduce an inter-character gap.
pub(crate) fn ends_with_spacing_cluster(text: &str) -> bool {
    text.chars().rev().find(|&c| {
        !crate::line_break::is_grapheme_extend(c) && !crate::line_break::is_default_ignorable(c)
    }).is_some_and(|c| c != '\u{200B}' && !c.is_control())
}

/// Trailing `letter-spacing` charged by the measurer to the last spacing unit.
pub(crate) fn trailing_letter_spacing(font: &FontSpec, text: &str) -> f32 {
    if font.letter_spacing != 0.0 && ends_with_spacing_cluster(text) { font.letter_spacing } else { 0.0 }
}

/// Maps `ch` to its Unicode titlecase equivalent where it differs from `to_uppercase()`.
fn push_titlecase(mut push: impl FnMut(char), ch: char) {
    let str_mapped: Option<&str> = match ch {
        '\u{00DF}' => Some("Ss"),
        '\u{0149}' => Some("\u{02BC}N"),
        '\u{01F0}' => Some("J\u{030C}"),
        '\u{0587}' => Some("\u{0535}\u{0582}"),
        '\u{1E96}' => Some("H\u{0331}"),
        '\u{1E97}' => Some("T\u{0308}"),
        '\u{1E98}' => Some("W\u{030A}"),
        '\u{1E99}' => Some("Y\u{030A}"),
        '\u{1E9A}' => Some("A\u{02BE}"),
        '\u{FB00}' => Some("Ff"),
        '\u{FB01}' => Some("Fi"),
        '\u{FB02}' => Some("Fl"),
        '\u{FB03}' => Some("Ffi"),
        '\u{FB04}' => Some("Ffl"),
        '\u{FB05}' | '\u{FB06}' => Some("St"),
        '\u{FB13}' => Some("\u{0544}\u{0576}"),
        '\u{FB14}' => Some("\u{0544}\u{0565}"),
        '\u{FB15}' => Some("\u{0544}\u{056B}"),
        '\u{FB16}' => Some("\u{054E}\u{0576}"),
        '\u{FB17}' => Some("\u{0544}\u{056D}"),
        _ => None,
    };
    if let Some(s) = str_mapped {
        s.chars().for_each(push);
        return;
    }
    let mapped = match ch {
        '\u{01C4}' | '\u{01C5}' | '\u{01C6}' => Some('\u{01C5}'),
        '\u{01C7}' | '\u{01C8}' | '\u{01C9}' => Some('\u{01C8}'),
        '\u{01CA}' | '\u{01CB}' | '\u{01CC}' => Some('\u{01CB}'),
        '\u{01F1}' | '\u{01F2}' | '\u{01F3}' => Some('\u{01F2}'),
        '\u{1F80}'..='\u{1F87}' => char::from_u32(ch as u32 + 8),
        '\u{1F88}'..='\u{1F8F}' => Some(ch),
        '\u{1F90}'..='\u{1F97}' => char::from_u32(ch as u32 + 8),
        '\u{1F98}'..='\u{1F9F}' => Some(ch),
        '\u{1FA0}'..='\u{1FA7}' => char::from_u32(ch as u32 + 8),
        '\u{1FA8}'..='\u{1FAF}' => Some(ch),
        '\u{1FB3}' | '\u{1FBC}' => Some('\u{1FBC}'),
        '\u{1FC3}' | '\u{1FCC}' => Some('\u{1FCC}'),
        '\u{1FF3}' | '\u{1FFC}' => Some('\u{1FFC}'),
        _ => None,
    };
    // Unicode 11.0: Georgian Mkhedruli has no titlecase mapping and stays unchanged under capitalize.
    if matches!(ch as u32, 0x10D0..=0x10FA | 0x10FD..=0x10FF) {
        push(ch);
    } else if let Some(m) = mapped {
        push(m);
    } else {
        ch.to_uppercase().for_each(push);
    }
}

/// Maps narrow/halfwidth code points to their Unicode `<wide>` / fullwidth form (CSS Text 3 §2.1).
pub(crate) fn to_fullwidth(ch: char) -> char {
    let c = ch as u32;
    match c {
        0x0020 => '\u{3000}',
        0x0021..=0x007E => char::from_u32(c - 0x0021 + 0xFF01).unwrap_or(ch),
        0x00A2 => '\u{FFE0}', // ¢ -> ￠
        0x00A3 => '\u{FFE1}', // £ -> ￡
        0x00AC => '\u{FFE2}', // ¬ -> ￢
        0x00AF => '\u{FFE3}', // ¯ -> ￣
        0x00A6 => '\u{FFE4}', // ¦ -> ￤
        0x00A5 => '\u{FFE5}', // ¥ -> ￥
        0x20A9 => '\u{FFE6}', // ₩ -> ￦
        0x2985 => '\u{FF5F}', // ⦅ -> ｟
        0x2986 => '\u{FF60}', // ⦆ -> ｠
        // Halfwidth CJK punctuation & Katakana (U+FF61..=U+FF9F)
        0xFF61..=0xFF9F => {
            const KANA: [char; 63] = [
                '。', '「', '」', '、', '・', 'ヲ', 'ァ', 'ィ', 'ゥ', 'ェ', 'ォ', 'ャ', 'ュ', 'ョ', 'ッ', 'ー',
                'ア', 'イ', 'ウ', 'エ', 'オ', 'カ', 'キ', 'ク', 'ケ', 'コ', 'サ', 'シ', 'ス', 'セ', 'ソ', 'タ',
                'チ', 'ツ', 'テ', 'ト', 'ナ', 'ニ', 'ヌ', 'ネ', 'ノ', 'ハ', 'ヒ', 'フ', 'ヘ', 'ホ', 'マ', 'ミ',
                'ム', 'メ', 'モ', 'ヤ', 'ユ', 'ヨ', 'ラ', 'リ', 'ル', 'レ', 'ロ', 'ワ', 'ン', '\u{3099}', '\u{309A}',
            ];
            KANA[(c - 0xFF61) as usize]
        }
        // Halfwidth Hangul compatibility jamo (U+FFA0..=U+FFDC)
        0xFFA0 => '\u{3164}',
        0xFFA1..=0xFFBE => char::from_u32(c - 0xFFA1 + 0x3131).unwrap_or(ch),
        0xFFC2..=0xFFC7 => char::from_u32(c - 0xFFC2 + 0x314F).unwrap_or(ch),
        0xFFCA..=0xFFCF => char::from_u32(c - 0xFFCA + 0x3155).unwrap_or(ch),
        0xFFD2..=0xFFD7 => char::from_u32(c - 0xFFD2 + 0x315B).unwrap_or(ch),
        0xFFDA..=0xFFDC => char::from_u32(c - 0xFFDA + 0x3161).unwrap_or(ch),
        // Halfwidth forms & arrows (U+FFE8..=U+FFEE)
        0xFFE8 => '\u{2502}',
        0xFFE9 => '\u{2190}',
        0xFFEA => '\u{2191}',
        0xFFEB => '\u{2192}',
        0xFFEC => '\u{2193}',
        0xFFED => '\u{25A0}',
        0xFFEE => '\u{25CB}',
        _ => ch,
    }
}

/// Maps small hiragana and katakana to their full-size equivalents (CSS Text 3 §2.1).
fn to_full_size_kana(ch: char) -> char {
    match ch {
        'ぁ' => 'あ', 'ぃ' => 'い', 'ぅ' => 'う', 'ぇ' => 'え', 'ぉ' => 'お',
        'っ' => 'つ', 'ゃ' => 'や', 'ゅ' => 'ゆ', 'ょ' => 'よ', 'ゎ' => 'わ',
        'ゕ' => 'か', 'ゖ' => 'け',
        'ァ' => 'ア', 'ィ' => 'イ', 'ゥ' => 'ウ', 'ェ' => 'エ', 'ォ' => 'オ',
        'ヵ' => 'カ', 'ヶ' => 'ケ', 'ッ' => 'ツ', 'ャ' => 'ヤ', 'ュ' => 'ユ',
        'ョ' => 'ヨ', 'ヮ' => 'ワ',
        'ㇰ' => 'ク', 'ㇱ' => 'シ', 'ㇲ' => 'ス', 'ㇳ' => 'ト', 'ㇴ' => 'ヌ',
        'ㇵ' => 'ハ', 'ㇶ' => 'ヒ', 'ㇷ' => 'フ', 'ㇸ' => 'ヘ', 'ㇹ' => 'ホ',
        'ㇺ' => 'ム', 'ㇻ' => 'ラ', 'ㇼ' => 'リ', 'ㇽ' => 'ル', 'ㇾ' => 'レ', 'ㇿ' => 'ロ',
        'ｧ' => 'ｱ', 'ｨ' => 'ｲ', 'ｩ' => 'ｳ', 'ｪ' => 'ｴ', 'ｫ' => 'ｵ',
        'ｯ' => 'ﾂ', 'ｬ' => 'ﾔ', 'ｭ' => 'ﾕ', 'ｮ' => 'ﾖ',
        '\u{1B132}' => '\u{3053}', '\u{1B150}' => '\u{3090}', '\u{1B151}' => '\u{3091}', '\u{1B152}' => '\u{3092}',
        '\u{1B155}' => '\u{30B3}', '\u{1B164}' => '\u{30F0}', '\u{1B165}' => '\u{30F1}', '\u{1B166}' => '\u{30F2}',
        '\u{1B167}' => '\u{30F3}',
        _ => ch,
    }
}

/// MathML Core §4.2 applies mathematical italic only to single-code-point text nodes.
pub(crate) fn math_auto(style: &ComputedStyle, text: &str) -> Option<char> {
    if text.len() > 4 || style.inherited.ext.as_ref()?.text_transform_css.as_deref() != Some("math-auto") {
        return None;
    }
    let ch = text.chars().next()?;
    if ch.len_utf8() != text.len() {
        return None;
    }
    char::from_u32(match ch {
        'A'..='Z' => 0x1D434 + (ch as u32 - 'A' as u32),
        'h' => 0x210E,
        'a'..='z' => 0x1D44E + (ch as u32 - 'a' as u32),
        'ı' => 0x1D6A4,
        'ȷ' => 0x1D6A5,
        'Α'..='Ρ' | 'Σ'..='Ω' => 0x1D6E2 + (ch as u32 - 'Α' as u32),
        'ϴ' => 0x1D6F3,
        '∇' => 0x1D6FB,
        'α'..='ω' => 0x1D6FC + (ch as u32 - 'α' as u32),
        '∂' => 0x1D715,
        'ϵ' => 0x1D716,
        'ϑ' => 0x1D717,
        'ϰ' => 0x1D718,
        'ϕ' => 0x1D719,
        'ϱ' => 0x1D71A,
        'ϖ' => 0x1D71B,
        _ => return None,
    })
}

/// Rust's string lowercase mapping implements Unicode Final_Sigma, including
/// the complete Case_Ignorable and Cased tables. Supply its paragraph context
/// across inline boundaries; leave every other character to its own style.
pub(super) fn contextual_sigmas(items: &[crate::box_tree::InlineItem<'_>]) -> Vec<Option<String>> {
    use crate::box_tree::InlineItem;
    let needs_context = |item: &InlineItem<'_>| matches!(item, InlineItem::Text { text, style, .. }
        if style.inherited.text_transform == TextTransform::Lowercase && text.contains('Σ'));
    if !items.iter().any(needs_context) { return Vec::new(); }
    let mut resolved = vec![None; items.len()];
    let barrier = |item: &InlineItem<'_>| matches!(item, InlineItem::Break(_) | InlineItem::Atomic(_));
    let mut index = 0;
    for group in items.split(barrier) {
        if group.iter().any(needs_context) {
            let original: String = group.iter().filter_map(|item| match item {
                InlineItem::Text { text, .. } => Some(*text),
                _ => None,
            }).collect();
            let lower = original.to_lowercase();
            let mut mapped = lower.chars();
            for (offset, item) in group.iter().enumerate() {
                let InlineItem::Text { text, style, .. } = item else { continue };
                for (i, ch) in text.char_indices() {
                    let first = mapped.next();
                    for _ in ch.to_lowercase().skip(1) { mapped.next(); }
                    if ch == 'Σ' && first == Some('ς') && style.inherited.text_transform == TextTransform::Lowercase {
                        resolved[index + offset].get_or_insert_with(|| text.to_string())
                            .replace_range(i..i + ch.len_utf8(), "ς");
                    }
                }
            }
        }
        index += group.len() + 1;
    }
    resolved
}

/// Applies CSS Text 3 `text-transform` (`uppercase`, `lowercase`, `capitalize`,
/// `full-width`, `full-size-kana`) to `ch` and appends the result to `buf`.
pub(crate) fn apply_text_transform(buf: &mut String, ch: char, run: RunTransform, capitalize: &mut bool) {
    let mut push = |c| {
        let c = if run.full_size_kana { to_full_size_kana(c) } else { c };
        buf.push(if run.full_width { to_fullwidth(c) } else { c });
    };
    match run.case {
        TextTransform::Uppercase => {
            // Unicode 11.0 Georgian Mkhedruli -> Mtavruli (CSS Text 3 §2.1).
            let c = ch as u32;
            if matches!(c, 0x10D0..=0x10FA | 0x10FD..=0x10FF) {
                if let Some(m) = char::from_u32(c + 0x0BC0) {
                    push(m);
                }
            } else {
                // Precomposed Greek dialytika + accent (NFC form of Unicode SpecialCasing).
                match ch {
                    '\u{0390}' | '\u{1FD3}' => buf.push_str("\u{03AA}\u{0301}"),
                    '\u{03B0}' | '\u{1FE3}' => buf.push_str("\u{03AB}\u{0301}"),
                    '\u{1FD2}' => buf.push_str("\u{03AA}\u{0300}"),
                    '\u{1FD7}' => buf.push_str("\u{03AA}\u{0342}"),
                    '\u{1FE2}' => buf.push_str("\u{03AB}\u{0300}"),
                    '\u{1FE7}' => buf.push_str("\u{03AB}\u{0342}"),
                    _ => ch.to_uppercase().for_each(push),
                }
            }
        }
        TextTransform::Lowercase => {
            let c = ch as u32;
            if matches!(c, 0x1C90..=0x1CBA | 0x1CBD..=0x1CBF) {
                if let Some(m) = char::from_u32(c - 0x0BC0) {
                    push(m);
                }
            } else {
                ch.to_lowercase().for_each(push);
            }
        }
        TextTransform::Capitalize => {
            if *capitalize && ch.is_alphanumeric() {
                push_titlecase(push, ch);
                *capitalize = false;
            } else {
                push(ch);
                if ch.is_alphanumeric() {
                    *capitalize = false;
                } else if !is_combining_mark(ch) && !matches!(ch, '\'' | '\u{2019}' | '\u{00B7}' | '\u{0387}' | '\u{05F4}' | '\u{2027}') {
                    // Word-separating punctuation starts a new word boundary (CSS Text 3 §2.1).
                    *capitalize = true;
                }
            }
        }
        TextTransform::None => push(ch),
    }
    if run.case != TextTransform::Capitalize {
        if ch.is_alphanumeric() {
            *capitalize = false;
        } else if !is_combining_mark(ch) && !matches!(ch, '\'' | '\u{2019}' | '\u{00B7}' | '\u{0387}' | '\u{05F4}' | '\u{2027}') {
            *capitalize = true;
        }
    }
}

impl SegBuilder {
    fn separator_char(style: &ComputedStyle, full_width: bool) -> Option<char> {
        property(style, PropId::WordSpaceTransform)?.split_ascii_whitespace().find_map(|v| match v {
            "space" if !full_width => Some(' '),
            "space" | "ideographic-space" => Some('　'),
            _ => None,
        })
    }

    pub(crate) fn expand_separator(&mut self, ctx: &mut Ctx, style: &ComputedStyle,
        item: usize, font: usize, collapse: bool, full_width: bool) -> bool {
        let Some(ch) = Self::separator_char(style, full_width) else { return false };
        let space = collapse && property(style, PropId::WordSpaceTransform)
            .is_some_and(|css| css.split_ascii_whitespace().any(|kw| kw == "space"));
        let previous = self.out.segs.iter().rev().find(|s| matches!(s.kind,
            SegKind::Space | SegKind::Word | SegKind::Break | SegKind::Atomic));
        if previous.is_none_or(|s| s.kind == SegKind::Break) || (space && self.prev_space) { return space; }
        let start = self.out.buf.len();
        self.out.buf.push(ch);
        let mut seg = Seg::marker(SegKind::Space, item, font);
        seg.start = start;
        seg.end = self.out.buf.len();
        seg.width = ctx.measurer.measure_width(&self.out.fonts[font].font, &self.out.buf[start..]);
        seg.preserved = !space;
        seg.expanded = true;
        seg.hang_uncond = collapse && ch == '　';
        seg.break_after = crate::inline_segs::wraps(style);
        seg.after_zwsp = false;
        self.line_x += seg.width;
        self.out.segs.push(seg);
        space
    }

    pub(crate) fn drop_edge_separators(&mut self) {
        for s in self.out.segs.iter_mut().rev() {
            if s.expanded {
                self.line_x -= s.width;
                s.start = s.end;
                s.width = 0.0;
            } else if matches!(s.kind, SegKind::Space | SegKind::Word | SegKind::Atomic | SegKind::Break) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{style_ext::InheritedExt, BoxStyle, ComputedStyle, Display, TextTransform};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    /// The rendered text of a root block with `text-transform: transform` plus the
    /// extended keywords `ext` (`full-width`, `full-size-kana`).
    fn render(transform: TextTransform, ext: Option<&str>, children: Vec<LayoutInputNode>) -> String {
        let mut s = ComputedStyle { box_style: BoxStyle { display: Display::Block, ..Default::default() }, ..Default::default() };
        let inh = Arc::make_mut(&mut s.inherited);
        (inh.font_size, inh.text_transform) = (10.0, transform);
        if let Some(ext) = ext {
            inh.ext = Some(Arc::new(InheritedExt { text_transform_css: Some(ext.into()), ..Default::default() }));
        }
        let tree = compute_layout(&LayoutInputNode::element(1, "div", s, children), Size::new(400.0, 400.0), &mut FixedTextMeasurer);
        tree.nodes.iter().flat_map(|n| n.lines.iter()).flat_map(|l| l.items.iter()).filter_map(|i| match i {
            LineItem::Text(t) => Some(t.text.as_str()),
            _ => None,
        }).collect()
    }

    #[test]
    fn synthetic_small_caps_use_the_run_font_and_keep_the_strut() {
        use makepad_web_css::PropId;
        let render = |family: &str, caps: &str, synthesize: bool| {
            let mut s = ComputedStyle { box_style: BoxStyle { display: Display::Block, ..Default::default() }, ..Default::default() };
            let inh = Arc::make_mut(&mut s.inherited);
            inh.font_size = 20.0;
            inh.font_family = makepad_web_types::FontSpec::families_from_strs(&[family]);
            let mut ext = InheritedExt::default();
            ext.set_extra(PropId::FontVariantCaps, Some(caps.into()));
            if !synthesize { ext.set_extra(PropId::FontSynthesisSmallCaps, Some("none".into())); }
            inh.ext = Some(Arc::new(ext));
            let root = LayoutInputNode::element(1, "div", s, vec![LayoutInputNode::text(2, "Abß")]);
            let tree = compute_layout(&root, Size::new(400.0, 400.0), &mut FixedTextMeasurer);
            let line = tree.nodes.iter().flat_map(|n| &n.lines).next().unwrap();
            let runs: Vec<_> = line.items.iter().filter_map(|i| match i {
                LineItem::Text(t) => Some((t.text.clone(), tree.fragment_font(t).size_px)),
                _ => None,
            }).collect();
            (runs, line.rect.height)
        };
        let (normal, height) = render("serif", "small-caps", false);
        assert_eq!(normal, [("Abß".into(), 20.0)]);
        assert_eq!(render("Named", "small-caps", true), (normal, height));
        assert_eq!(render("serif", "small-caps", true), (vec![("A".into(), 20.0), ("BSS".into(), 16.0)], height));
        assert_eq!(render("sans-serif", "all-small-caps", true), (vec![("ABSS".into(), 16.0)], height));
    }

    #[test]
    fn text_transform_full_width_full_size_kana_and_greek_final_sigma() {
        let text = |s: &str| vec![LayoutInputNode::text(2, s)];
        assert_eq!(render(TextTransform::None, Some("full-width"), text("ab1!~")), "ａｂ１！～", "ASCII 0x21..0x7E to U+FF01..U+FF5E");
        assert_eq!(render(TextTransform::None, Some("full-size-kana"), text("ァぁㇰｯ")), "アあクﾂ", "small kana to full size");
        assert_eq!(render(TextTransform::Uppercase, Some("full-width full-size-kana"), text("aぁ")), "Ａあ",
            "case mapping, then the width and kana transforms");
        assert_eq!(render(TextTransform::Uppercase, Some("full-width full-size-kana"), text("ßｧ")), "ＳＳア");
        assert_eq!(render(TextTransform::Capitalize, Some("full-width"), text("ßa")), "Ｓｓａ");
        // Final sigma: `Σ` lowercases to `ς` at a word end, `σ` elsewhere.
        assert_eq!(render(TextTransform::Lowercase, None, text("ΟΔΟΣ ΣΑΣ")), "οδος σας");
        // The word context crosses inline boundaries: the sigma ends the word only when no letter follows.
        let span = |id, s: &str| {
            let mut st = ComputedStyle::default();
            Arc::make_mut(&mut st.inherited).text_transform = TextTransform::Lowercase;
            LayoutInputNode::element(id, "span", st, vec![LayoutInputNode::text(id + 1, s)])
        };
        assert_eq!(render(TextTransform::Lowercase, None, vec![LayoutInputNode::text(2, "ΑΣ"), span(3, "Α")]), "ασα",
            "a letter in the next inline keeps the medial sigma");
        assert_eq!(render(TextTransform::Capitalize, None, text("hello (world) «élan»")), "Hello (World) «Élan»",
            "capitalize after opening punctuation");
    }
}
