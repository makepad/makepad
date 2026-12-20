//! Line breaking classes: the part of UAX #14 that CSS Text 3 §5.1 asks for between two
//! characters of a word. Spaces, soft hyphens and the break after `-` are the segmenter's own.
#![forbid(unsafe_code)]

#[path = "hyphenate_en.rs"]
pub(crate) mod hyphenate_en;

#[path = "line_break_cjk.rs"]
mod cjk;

/// No line may break before the character (CL, CP, EX, IS, SY, NS, BA, GL, WJ, QU).
const NO_BEFORE: u8 = 1;
/// No line may break after it (OP, GL, WJ, QU).
const NO_AFTER: u8 = 2;
/// A line may break after it (BA).
const AFTER: u8 = 4;
/// A line may break on either side of it (ID and the East Asian punctuation).
const WIDE: u8 = 8;
/// A run of brackets that alternate opening and closing, from an opening one.
const RUN: u8 = 16;
/// Prohibits breaking adjacent to an atomic inline (GL/WJ/ZWJ/CM other than NBSP).
const NO_ATOMIC: u8 = 32;
/// An atomic inline (inline-block, replaced element).
const ATOMIC_FLAG: u8 = 64;

/// The break behaviour of one character, as a set of the flags above.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct BreakClass(u8);

impl BreakClass {
    /// Line breaking class of an atomic inline (breaks on both sides except next to `NO_ATOMIC`).
    pub(crate) const ATOMIC: BreakClass = BreakClass(ATOMIC_FLAG);

    /// With `word-break: keep-all`, ideographs stay glued like letters while CJK
    /// clause/sentence punctuation (`、`, `。`, `，`, `．`, `､`, `｡`) keeps its
    /// break-after opportunity (CSS Text 3 §5.2).
    pub(crate) fn keep_all_for(self, ch: char) -> BreakClass {
        if matches!(ch, '\u{3001}' | '\u{3002}' | '\u{FF0C}' | '\u{FF0E}' | '\u{FF61}' | '\u{FF64}') {
            BreakClass((self.0 & !WIDE) | AFTER)
        } else {
            BreakClass(self.0 & !WIDE)
        }
    }

    /// With `word-break: break-all`, typographic letter units behave like `ID`
    /// while punctuation/glue rules (`NO_BEFORE`, `NO_AFTER`, `GLUE`) stay intact.
    pub(crate) fn break_all(self) -> BreakClass {
        if self.0 == 0 {
            BreakClass(WIDE)
        } else {
            self
        }
    }

    /// True when this class prohibits breaking next to an atomic inline (GL/WJ/ZWJ/CM).
    pub(crate) fn is_no_atomic(self) -> bool {
        self.0 & NO_ATOMIC != 0
    }

    #[cfg(test)]
    pub(crate) fn keep_all(self) -> BreakClass {
        BreakClass(self.0 & !WIDE)
    }

    /// An attached mark keeps the base character's class between letters, but
    /// its own GL/WJ/CM restriction still applies next to an atomic inline.
    pub(crate) fn with_atomic_rule(self, mark: BreakClass) -> Self {
        Self(self.0 | (mark.0 & NO_ATOMIC))
    }

    /// CSS Text permits a break before U+2010/U+2013 in loose mode only
    /// after an ideographic unit (including letters recategorized by break-all).
    pub(crate) fn loose_hyphen_before(self, mode: Option<&str>, ch: char) -> bool {
        self.0 == WIDE && mode == Some("loose") && matches!(ch, '‐' | '–')
    }

    /// Whether a line may break between a character of this class and one of `next`.
    pub(crate) fn breaks_before(self, next: BreakClass) -> bool {
        if (self.0 | next.0) & ATOMIC_FLAG != 0 {
            return (self.0 | next.0) & NO_ATOMIC == 0;
        }
        next.0 & NO_BEFORE == 0 && self.0 & NO_AFTER == 0 && (self.0 & (AFTER | WIDE) != 0 || next.0 & WIDE != 0)
    }
}

/// Ideographs, kana, Hangul and the East Asian punctuation and width forms.
pub(crate) fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFFEF | 0x20000..=0x3FFFF)
}

/// Complex-context-dependent Southeast Asian scripts (UAX #14 class SA) where CSS Text 3 §5.1
/// requires fallback line breaking when no dictionary break is available.
fn is_sa_fallback(c: char) -> bool {
    matches!(
        c as u32,
        0x0E00..=0x0E7F // Thai
            | 0x0E80..=0x0EFF // Lao
            | 0x1000..=0x109F // Myanmar
            | 0x1780..=0x17FF // Khmer
            | 0x1950..=0x197F // Tai Le
            | 0x1980..=0x19DF // New Tai Lue
            | 0x1A20..=0x1AAF // Tai Tham
            | 0x1B00..=0x1B7F // Balinese
            | 0xA980..=0xA9DF // Javanese
            | 0xAA00..=0xAA5F // Cham
            | 0xAA60..=0xAA7F // Myanmar Extended-A
            | 0xAA80..=0xAADF // Tai Viet
    )
}

/// Unicode "other space separators" (Zs other than U+0020 and U+00A0), which hang at line ends.
pub(crate) fn is_other_space_separator(c: char) -> bool {
    matches!(c as u32, 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000)
}

/// East Asian Wide/Fullwidth/Halfwidth characters (excluding Hangul) around which a
/// collapsible segment break (`\n`) is removed rather than turned into a space (CSS Text 3 §4.1.2).
pub(crate) fn is_segment_break_removable(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x2E80..=0x303F
            | 0x3040..=0x312F
            | 0x3190..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE1F
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF9F
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFF
    ) && u != 0x3000
}

/// Punctuation with ambiguous East Asian width beside a wide letter loses
/// the intervening segment break in Chinese, Japanese and Yi writing.
pub(crate) fn remove_segment_break(before: char, after: char, lang: Option<&str>) -> bool {
    if is_cjk_seg_break_punct(before) || is_cjk_seg_break_punct(after)
        || (is_segment_break_removable(before) && is_segment_break_removable(after)) { return true; }
    let ambiguous = |c| matches!(c, '¡' | '¤' | '§' | '¨' | '°' | '±' | '´' | '¶' | '·' | '¿'
        | '‐' | '–' | '—' | '―' | '‖' | '‘' | '’' | '“' | '”' | '†' | '‡' | '•' | '‥' | '…' | '‰' | '′' | '″')
        || is_extended_pictographic(c);
    (cjk::is_cj_lang(lang) || lang.is_some_and(|s| s.split('-').next().unwrap_or("").eq_ignore_ascii_case("ii")))
        && ((is_segment_break_removable(before) && ambiguous(after)) || (is_segment_break_removable(after) && ambiguous(before)))
}

/// East Asian Wide/Fullwidth/Halfwidth punctuation (plus `U+3000`) around which a
/// collapsible segment break is removed even when the other side is narrow (CSS Text 3 §4.1.2).
pub(crate) fn is_cjk_seg_break_punct(c: char) -> bool {
    matches!(
        c as u32,
        0x3000..=0x303F
            | 0x30FB
            | 0xFE10..=0xFE1F
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF0F
            | 0xFF1A..=0xFF20
            | 0xFF3B..=0xFF40
            | 0xFF5B..=0xFF65
    )
}

/// Unicode Default_Ignorable_Code_Point subset relevant to segment-break transformation
/// (variation selectors, bidi format controls, soft hyphen, joiners, word joiner, BOM).
pub(crate) fn is_default_ignorable(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD
            | 0x034F
            | 0x061C
            | 0x180E
            | 0x200C..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xE0100..=0xE01EF
    )
}

/// Zero-width format characters that must never receive `letter-spacing` (CSS Text 3 §8.2).
pub(crate) fn is_zero_width_format(c: char) -> bool {
    matches!(
        c as u32,
        0x200E..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0xFEFF
    )
}

/// CSS Text 3 §7.4 word-separator characters expanded by `text-justify: inter-word`.
pub(crate) fn is_word_separator(c: char) -> bool {
    matches!(c, ' ' | '\u{00A0}' | '\u{1361}' | '\u{10100}' | '\u{10101}' | '\u{1039F}' | '\u{1091F}')
}

/// UAX #14 mandatory line break classes BK and NL (other than `\n` / `\r`).
/// C0/C1 control characters (U+000B, U+000C, U+0085) are left visible per CSS Text 3 §4.1.
pub(crate) fn is_forced_break_char(c: char) -> bool {
    matches!(c, '\u{2028}' | '\u{2029}')
}

/// True when `c` is a UAX #29 `Extend` or `SpacingMark` character (combining marks,
/// Indic vowel signs/viramas, variation selectors, Fitzpatrick skin-tone modifiers,
/// keycap enclosing mark, emoji tag characters).
pub(crate) fn is_grapheme_extend(c: char) -> bool {
    if c < '\u{300}' { return false; }
    if crate::text_transform::is_combining_mark(c) {
        return true;
    }
    matches!(
        c as u32,
        // Devanagari, Bengali, Gurmukhi, Gujarati, Oriya, Tamil, Telugu, Kannada, Malayalam, Sinhala
        0x0900..=0x0903 | 0x093A..=0x094F | 0x0951..=0x0957 | 0x0962..=0x0963
            | 0x0981..=0x0983 | 0x09BC | 0x09BE..=0x09C4 | 0x09C7..=0x09C8 | 0x09CB..=0x09CD | 0x09D7 | 0x09E2..=0x09E3
            | 0x0A01..=0x0A03 | 0x0A3C | 0x0A3E..=0x0A42 | 0x0A47..=0x0A48 | 0x0A4B..=0x0A4D | 0x0A51 | 0x0A70..=0x0A71 | 0x0A75
            | 0x0A81..=0x0A83 | 0x0ABC | 0x0ABE..=0x0AC5 | 0x0AC7..=0x0AC9 | 0x0ACB..=0x0ACD | 0x0AE2..=0x0AE3
            | 0x0B01..=0x0B03 | 0x0B3C | 0x0B3E..=0x0B44 | 0x0B47..=0x0B48 | 0x0B4B..=0x0B4D | 0x0B55..=0x0B57 | 0x0B62..=0x0B63
            | 0x0B82 | 0x0BBE..=0x0BC2 | 0x0BC6..=0x0BC8 | 0x0BCA..=0x0BCD | 0x0BD7
            | 0x0C00..=0x0C04 | 0x0C3C | 0x0C3E..=0x0C44 | 0x0C46..=0x0C48 | 0x0C4A..=0x0C4D | 0x0C55..=0x0C56 | 0x0C62..=0x0C63
            | 0x0C81..=0x0C83 | 0x0CBC | 0x0CBE..=0x0CC4 | 0x0CC6..=0x0CC8 | 0x0CCA..=0x0CCD | 0x0CD5..=0x0CD6 | 0x0CE2..=0x0CE3
            | 0x0D00..=0x0D03 | 0x0D3B..=0x0D3C | 0x0D3E..=0x0D44 | 0x0D46..=0x0D48 | 0x0D4A..=0x0D4D | 0x0D57 | 0x0D62..=0x0D63
            | 0x0D81..=0x0D83 | 0x0DCA | 0x0DCF..=0x0DD4 | 0x0DD6 | 0x0DD8..=0x0DDF | 0x0DF2..=0x0DF3
            // Thai and Lao Extend + SpacingMark (including SARA AM U+0E33 / Lao AM U+0EB3)
            | 0x0E31 | 0x0E33..=0x0E3A | 0x0E47..=0x0E4E
            | 0x0EB1 | 0x0EB3..=0x0EBC | 0x0EC8..=0x0ECD
            // Tibetan, Myanmar, Khmer combining (excluding U+0F7F which is UAX #14 BA)
            | 0x0F18..=0x0F19 | 0x0F35 | 0x0F37 | 0x0F39 | 0x0F3E..=0x0F3F | 0x0F71..=0x0F7E | 0x0F80..=0x0F84 | 0x0F86..=0x0F87 | 0x0F8D..=0x0FBC
            | 0x102B..=0x103E | 0x1056..=0x1059 | 0x105E..=0x1060 | 0x1062..=0x1064 | 0x1067..=0x106D | 0x1071..=0x1074 | 0x1082..=0x108D | 0x108F
            | 0x17B4..=0x17D3 | 0x17DD
            // General combining / emoji modifiers / tags / variation selectors
            | 0x20E3 | 0xFE00..=0xFE0F | 0xFF9E..=0xFF9F
            | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F | 0xE0100..=0xE01EF
    )
}

fn is_hangul_l(c: char) -> bool {
    matches!(c as u32, 0x1100..=0x115F | 0xA960..=0xA97C)
}
fn is_hangul_v(c: char) -> bool {
    matches!(c as u32, 0x1160..=0x11A7 | 0xD7B0..=0xD7C6)
}
fn is_hangul_t(c: char) -> bool {
    matches!(c as u32, 0x11A8..=0x11FF | 0xD7CB..=0xD7FB)
}
fn is_hangul_lv(c: char) -> bool {
    let u = c as u32;
    (0xAC00..=0xD7A3).contains(&u) && (u - 0xAC00) % 28 == 0
}
fn is_hangul_lvt(c: char) -> bool {
    let u = c as u32;
    (0xAC00..=0xD7A3).contains(&u) && (u - 0xAC00) % 28 != 0
}
fn is_regional_indicator(c: char) -> bool {
    (0x1F1E6..=0x1F1FF).contains(&(c as u32))
}
pub(crate) fn is_extended_pictographic(c: char) -> bool {
    matches!(
        c as u32,
        0x00A9 | 0x00AE | 0x203C | 0x2049 | 0x2122 | 0x2139 | 0x2194..=0x2199 | 0x21A9..=0x21AA
            | 0x231A..=0x231B | 0x2328 | 0x23CF | 0x23E9..=0x23F3 | 0x23F8..=0x23FA | 0x24C2
            | 0x25AA..=0x25AB | 0x25B6 | 0x25C0 | 0x25FB..=0x25FE | 0x2600..=0x27BF
            | 0x2934..=0x2935 | 0x2B05..=0x2B07 | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55 | 0x3030
            | 0x303D | 0x3297 | 0x3299 | 0x1F000..=0x1FAFF
    )
}

/// Grapheme boundaries used by wrapping, bidi reordering, and ellipsis placement.
pub(crate) fn grapheme_indices(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut end = 0;
    std::iter::from_fn(move || {
        let start = end;
        if start == text.len() { return None; }
        end = next_grapheme_end(text, start);
        Some((start, &text[start..end]))
    })
}

/// Next UTF-8 byte boundary after one UAX #29 Extended Grapheme Cluster starting at `start`.
pub(crate) fn next_grapheme_end(text: &str, start: usize) -> usize {
    let tail = &text[start..];
    // CR-LF is the only ASCII pair that joins. A non-ASCII successor
    // may still extend an ASCII base (e.g. a combining accent or keycap).
    if let [a, b, ..] = tail.as_bytes() {
        if a.is_ascii() && b.is_ascii() {
            return start + if *a == b'\r' && *b == b'\n' { 2 } else { 1 };
        }
    }
    let mut it = tail.char_indices().peekable();
    let Some((_, first)) = it.next() else { return text.len() };
    let mut end = start + first.len_utf8();
    // UAX #29 GB3 (CR × LF) and GB4 ((Control | CR | LF) ÷).
    if first == '\r' {
        if let Some(&(rel, '\n')) = it.peek() {
            return start + rel + 1;
        }
        return end;
    }
    if first == '\u{200B}' || first == '\u{00AD}' || first.is_control() || is_zero_width_format(first) {
        return end;
    }
    let mut prev = first;
    let in_ext_pict = is_extended_pictographic(first);
    // GB9c: a consonant, a virama and a consonant form one conjunct cluster.
    let (mut consonant, mut linked) = (is_indic_consonant(first), false);
    if is_regional_indicator(first) {
        if let Some(&(rel, ch)) = it.peek() {
            if is_regional_indicator(ch) {
                end = start + rel + ch.len_utf8();
                prev = ch;
                it.next();
            }
        }
    }
    while let Some(&(rel, ch)) = it.peek() {
        let join = if is_grapheme_extend(ch) {
            true
        } else if matches!(ch, '\u{200C}' | '\u{200D}') {
            true
        } else if prev == '\u{200D}' && in_ext_pict && is_extended_pictographic(ch) {
            true
        } else if is_hangul_l(prev) && (is_hangul_l(ch) || is_hangul_v(ch) || is_hangul_lv(ch) || is_hangul_lvt(ch)) {
            true
        } else if (is_hangul_lv(prev) || is_hangul_v(prev)) && (is_hangul_v(ch) || is_hangul_t(ch)) {
            true
        } else if (is_hangul_lvt(prev) || is_hangul_t(prev)) && is_hangul_t(ch) {
            true
        } else {
            linked && is_indic_consonant(ch)
        };
        if !join {
            break;
        }
        if consonant && matches!(ch, '\u{94D}' | '\u{9CD}' | '\u{ACD}' | '\u{B4D}' | '\u{C4D}' | '\u{D4D}') {
            linked = true;
        } else if is_indic_consonant(ch) {
            (consonant, linked) = (true, false);
        }
        end = start + rel + ch.len_utf8();
        prev = ch;
        it.next();
    }
    end
}

/// `Indic_Conjunct_Break=Consonant`: Devanagari, Bengali, Gujarati, Oriya,
/// Telugu and Malayalam consonants.
fn is_indic_consonant(c: char) -> bool {
    matches!(
        c as u32,
        0x0915..=0x0939 | 0x0958..=0x095F | 0x0978..=0x097F
            | 0x0995..=0x09A8 | 0x09AA..=0x09B0 | 0x09B2 | 0x09B6..=0x09B9 | 0x09DC..=0x09DD | 0x09DF | 0x09F0..=0x09F1
            | 0x0A95..=0x0AA8 | 0x0AAA..=0x0AB0 | 0x0AB2..=0x0AB3 | 0x0AB5..=0x0AB9 | 0x0AF9
            | 0x0B15..=0x0B28 | 0x0B2A..=0x0B30 | 0x0B32..=0x0B33 | 0x0B35..=0x0B39 | 0x0B5C..=0x0B5D | 0x0B5F | 0x0B71
            | 0x0C15..=0x0C28 | 0x0C2A..=0x0C39 | 0x0C58..=0x0C5A
            | 0x0D15..=0x0D3A
    )
}

/// OP, PR and the opening quotation marks.
const OPEN: u8 = NO_AFTER;
/// CL, CP, EX, IS, SY, NS, HY, PO and the closing quotation marks.
const CLOSE: u8 = NO_BEFORE;
const BA: u8 = NO_BEFORE | AFTER;
/// QU and NBSP: no break on either side between text, but atomic inlines may break beside them.
const QU_NBSP: u8 = NO_BEFORE | NO_AFTER;
/// GL (non-NBSP), WJ, CM, ZWJ: no break on either side, including beside atomic inlines.
const GLUE: u8 = NO_BEFORE | NO_AFTER | NO_ATOMIC;

/// The classes, sorted by code point.
const CLASSES: [(u32, u32, u8); 175] = [
    (0x21, 0x21, CLOSE), (0x22, 0x22, QU_NBSP), (0x27, 0x27, QU_NBSP), (0x28, 0x29, RUN), (0x2C, 0x2F, CLOSE),
    (0x3A, 0x3B, CLOSE), (0x3F, 0x3F, CLOSE), (0x5B, 0x5C, OPEN), (0x5D, 0x5D, CLOSE), (0x7B, 0x7B, OPEN),
    (0x7C, 0x7C, BA), (0x7D, 0x7D, CLOSE), (0xA0, 0xA0, QU_NBSP), (0xA1, 0xA1, OPEN), (0xB0, 0xB0, CLOSE),
    (0xB1, 0xB1, OPEN), (0xBF, 0xBF, OPEN), (0x300, 0x36F, GLUE), (0x37E, 0x37E, CLOSE), (0x589, 0x589, CLOSE),
    (0x58A, 0x58A, BA), (0x5BE, 0x5BE, BA), (0x60C, 0x60D, CLOSE), (0x61B, 0x61B, CLOSE), (0x61E, 0x61F, CLOSE),
    (0x6D4, 0x6D4, CLOSE), (0x7F8, 0x7F9, CLOSE), (0x964, 0x965, BA), (0xE31, 0xE31, GLUE), (0xE34, 0xE3A, GLUE),
    (0xE47, 0xE4E, GLUE), (0xE5A, 0xE5B, BA), (0xEB1, 0xEB1, GLUE), (0xEB4, 0xEBC, GLUE), (0xEC8, 0xECD, GLUE),
    (0xF08, 0xF08, GLUE), (0xF0B, 0xF0B, BA), (0xF0C, 0xF0C, GLUE), (0xF0D, 0xF11, CLOSE), (0xF12, 0xF12, GLUE),
    (0xF14, 0xF14, CLOSE), (0xF34, 0xF34, BA), (0xF3A, 0xF3D, RUN), (0xF7F, 0xF7F, BA), (0xF85, 0xF85, BA),
    (0xFBE, 0xFBF, BA), (0xFD2, 0xFD2, BA), (0x104A, 0x104B, BA), (0x1361, 0x1361, BA), (0x1680, 0x1680, BA),
    (0x169B, 0x169C, RUN), (0x16EB, 0x16ED, BA), (0x1735, 0x1736, BA), (0x17D4, 0x17D5, BA), (0x17D6, 0x17D6, CLOSE),
    (0x17D8, 0x17D8, BA), (0x17DA, 0x17DA, BA), (0x1802, 0x1803, CLOSE), (0x1804, 0x1805, BA),
    (0x1808, 0x1809, CLOSE), (0x180E, 0x180E, GLUE), (0x1944, 0x1945, CLOSE), (0x1B5A, 0x1B5B, BA),
    (0x1B5D, 0x1B60, BA), (0x1C3B, 0x1C3F, BA), (0x1C7E, 0x1C7F, BA), (0x2000, 0x2006, BA), (0x2007, 0x2007, GLUE),
    (0x2008, 0x200A, BA), (0x200D, 0x200D, GLUE), (0x2010, 0x2010, BA), (0x2011, 0x2011, GLUE), (0x2012, 0x2013, BA),
    (0x2018, 0x2018, OPEN), (0x2019, 0x2019, CLOSE), (0x201A, 0x201A, OPEN), (0x201C, 0x201C, OPEN),
    (0x201D, 0x201D, CLOSE), (0x201E, 0x201E, OPEN), (0x2024, 0x2026, NO_BEFORE | WIDE), (0x2027, 0x2027, BA),
    (0x202F, 0x202F, GLUE), (0x2030, 0x2030, CLOSE), (0x2032, 0x2033, CLOSE), (0x2035, 0x2035, CLOSE),
    (0x203C, 0x203D, CLOSE), (0x2044, 0x2044, CLOSE), (0x2045, 0x2046, RUN), (0x2047, 0x2049, CLOSE),
    (0x2056, 0x2056, BA), (0x2058, 0x205B, BA), (0x205D, 0x205F, BA), (0x2060, 0x2060, GLUE), (0x207D, 0x207E, RUN),
    (0x208D, 0x208E, RUN), (0x20AC, 0x20AC, OPEN), (0x2103, 0x2103, CLOSE), (0x2109, 0x2109, CLOSE),
    (0x2116, 0x2116, OPEN), (0x2308, 0x230B, RUN), (0x2329, 0x232A, RUN), (0x2762, 0x2763, CLOSE),
    (0x2768, 0x2775, RUN), (0x27C5, 0x27C6, RUN), (0x27E6, 0x27EF, RUN), (0x2983, 0x2998, RUN), (0x29D8, 0x29DB, RUN),
    (0x29FC, 0x29FD, RUN), (0x2CF9, 0x2CF9, CLOSE), (0x2CFA, 0x2CFC, BA), (0x2CFE, 0x2CFE, CLOSE),
    (0x2CFF, 0x2CFF, BA), (0x2E0E, 0x2E15, BA), (0x2E17, 0x2E17, BA), (0x2E19, 0x2E19, BA), (0x2E22, 0x2E29, RUN),
    (0x2E2A, 0x2E2D, BA), (0x2E2E, 0x2E2E, CLOSE), (0x2E30, 0x2E30, BA), (0x2E55, 0x2E5C, RUN), (0x3000, 0x3000, BA),
    (0x3001, 0x3002, CLOSE), (0x3005, 0x3005, CLOSE), (0x3008, 0x3011, RUN), (0x3014, 0x301B, RUN),
    (0x301C, 0x301C, CLOSE), (0x301D, 0x301D, OPEN), (0x301E, 0x301F, CLOSE), (0x303B, 0x303C, CLOSE),
    (0x309B, 0x309E, CLOSE), (0x30A0, 0x30A0, CLOSE), (0x30FB, 0x30FB, CLOSE), (0x30FD, 0x30FE, CLOSE),
    (0xA60D, 0xA60D, BA), (0xA60E, 0xA60E, CLOSE), (0xA60F, 0xA60F, BA), (0xA876, 0xA877, CLOSE),
    (0xA8CE, 0xA8CF, BA), (0xA92E, 0xA92F, BA), (0xAA5D, 0xAA5F, BA), (0xFE10, 0xFE16, CLOSE), (0xFE17, 0xFE18, RUN),
    (0xFE35, 0xFE44, RUN), (0xFE47, 0xFE48, RUN), (0xFE50, 0xFE52, CLOSE), (0xFE54, 0xFE57, CLOSE),
    (0xFE59, 0xFE5E, RUN), (0xFE69, 0xFE69, OPEN), (0xFE6A, 0xFE6A, CLOSE), (0xFEFF, 0xFEFF, GLUE),
    (0xFF01, 0xFF01, CLOSE), (0xFF04, 0xFF04, OPEN), (0xFF05, 0xFF05, CLOSE), (0xFF08, 0xFF09, RUN),
    (0xFF0C, 0xFF0E, CLOSE), (0xFF1A, 0xFF1B, CLOSE), (0xFF1F, 0xFF1F, CLOSE), (0xFF3B, 0xFF3B, OPEN),
    (0xFF3D, 0xFF3D, CLOSE), (0xFF5B, 0xFF5B, OPEN), (0xFF5D, 0xFF5D, CLOSE), (0xFF5F, 0xFF60, RUN),
    (0xFF61, 0xFF61, CLOSE), (0xFF62, 0xFF63, RUN), (0xFF64, 0xFF65, CLOSE), (0xFF9E, 0xFF9F, CLOSE),
    (0xFFE0, 0xFFE0, CLOSE), (0xFFE1, 0xFFE1, OPEN), (0xFFE5, 0xFFE6, OPEN), (0x10100, 0x10102, BA),
    (0x1039F, 0x1039F, BA), (0x103D0, 0x103D0, BA), (0x1091F, 0x1091F, BA), (0x10A50, 0x10A57, BA),
    (0x12470, 0x12470, BA),
];

/// The class of `ch`: O(1) for an ASCII letter or digit, a binary search of the table for the rest.
#[cfg(test)]
pub(crate) fn break_class(ch: char) -> BreakClass {
    break_class_opts(ch, true)
}

/// Like [`break_class`], with optional suppression of Southeast Asian (`SA`)
/// fallback breaking for CSS Text 4 `word-break: manual`.
pub(crate) fn break_class_opts(ch: char, sa_fallback: bool) -> BreakClass {
    if ch.is_ascii_alphanumeric() {
        return BreakClass(0);
    }
    let c = ch as u32;
    let wide = if is_cjk(ch) { WIDE } else { 0 };
    let at = CLASSES.partition_point(|&(_, hi, _)| hi < c);
    let flags = match CLASSES.get(at) {
        Some(&(lo, _, RUN)) if lo <= c => [NO_AFTER, NO_BEFORE][((c - lo) % 2) as usize],
        Some(&(lo, _, flags)) if lo <= c => flags,
        _ => if sa_fallback && is_sa_fallback(ch) { WIDE } else { 0 },
    };
    BreakClass(if flags == GLUE || flags == QU_NBSP { flags } else { flags | wide })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphemes_at_ascii_boundaries() {
        let clusters: Vec<_> = grapheme_indices("ab\r\ne\u{300}1\u{fe0f}\u{20e3}x").map(|(_, s)| s).collect();
        assert_eq!(clusters, ["a", "b", "\r\n", "e\u{300}", "1\u{fe0f}\u{20e3}", "x"]);
    }

    #[test]
    fn classes_give_the_uax14_breaks_between_two_characters() {
        let breaks = |a: char, b: char| break_class(a).breaks_before(break_class(b));
        assert!(breaks('中', '文') && breaks('a', '中') && breaks('中', 'a'), "ID breaks on both sides");
        assert!(!breaks('a', 'b') && !breaks('a', '(') && !breaks(')', 'a'), "letters and their brackets stay together");
        for open in ['(', '[', '{', '\u{201C}', '\u{300C}', '\u{FF08}', '\u{FE59}', '\u{2983}'] {
            assert!(!breaks(open, '文'), "OP {open:?}: no break after");
            assert!(breaks('中', open), "OP {open:?}: a break before, after an ideograph");
        }
        for close in [')', ']', '}', '\u{3001}', '\u{3002}', '\u{300D}', '\u{FF09}', '\u{FF0C}', '\u{2984}', '!', ','] {
            assert!(!breaks('中', close), "CL {close:?}: no break before");
            assert!(breaks(close, '文'), "CL {close:?}: a break after, before an ideograph");
        }
        for ns in ['\u{3005}', '\u{30FB}', '\u{FF1A}', '\u{309D}', '\u{203C}', '\u{17D6}'] {
            assert!(!breaks('中', ns), "NS {ns:?}: no break before");
        }
        for ba in ['\u{2002}', '\u{2010}', '\u{2013}', '|', '\u{1361}', '\u{10100}', '\u{0E5A}'] {
            assert!(breaks(ba, 'b') && !breaks('a', ba), "BA {ba:?}: a break after, none before");
        }
        for glue in ['\u{A0}', '\u{2011}', '\u{2060}', '\u{FEFF}', '\u{2007}', '\u{202F}', '\u{301}'] {
            assert!(!breaks('中', glue) && !breaks(glue, '文'), "GL {glue:?}: no break on either side");
        }
        assert!(!breaks('\u{2002}', ')') && !breaks('\u{2010}', '\u{A0}'), "a class that starts no line wins over BA");
        assert!(CLASSES.windows(2).all(|w| w[0].0 <= w[0].1 && w[0].1 < w[1].0), "the table is sorted, without overlaps");
        assert!(!break_class('中').keep_all().breaks_before(break_class('文').keep_all()), "keep-all: ideographs are letters");
    }
}

/// Tailor the UAX #14 pair rules for the CSS line-break modes (CSS Text 3 §5.3) and the
/// content language `lang` (`None` until the DOM language reaches layout). The caller
/// supplies whole typographic units, so anywhere cannot split a combining sequence.
pub(crate) fn tailored_class(ch: char, mode: Option<&str>, lang: Option<&str>, sa_fallback: bool) -> BreakClass {
    let strictness = cjk::LineBreakStrictness::from_css(mode);
    if strictness == cjk::LineBreakStrictness::Anywhere {
        return BreakClass(WIDE);
    }
    // `keep-all` is applied by the caller to the tailored class (`keep_all_for`).
    match cjk::tailored_flags(ch, strictness, makepad_web_css::WordBreak::Normal, lang) {
        Some((no_before, no_after)) => {
            BreakClass(WIDE | if no_before { NO_BEFORE } else { 0 } | if no_after { NO_AFTER } else { 0 })
        }
        None => break_class_opts(ch, sa_fallback),
    }
}

/// The byte offsets of the grapheme boundaries inside `text` (a run without spaces)
/// where a line may softly wrap under `line-break: mode` and `word-break: wb` in
/// language `lang`. This is the per-script / per-language hook dictionary and
/// hyphenation breakers plug into.
pub(crate) fn break_opportunities_for_lang<'a>(text: &'a str, mode: Option<&'a str>, wb: makepad_web_css::WordBreak,
    lang: Option<&'a str>) -> impl Iterator<Item = usize> + 'a {
    let mut previous: Option<BreakClass> = None;
    grapheme_indices(text).filter_map(move |(start, unit)| {
        let ch = unit.chars().next()?;
        let class = tailored_class(ch, mode, lang, true);
        let class = match wb {
            makepad_web_css::WordBreak::BreakAll => class.break_all(),
            makepad_web_css::WordBreak::KeepAll => class.keep_all_for(ch),
            _ => class,
        };
        let wraps = previous.is_some_and(|p| p.breaks_before(class) || p.loose_hyphen_before(mode, ch));
        previous = Some(class);
        wraps.then_some(start)
    })
}
