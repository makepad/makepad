//! Line breaking classes: the part of UAX #14 that CSS Text 3 §5.1 asks for between two
//! characters of a word. Spaces, soft hyphens and the break after `-` are the segmenter's own.

/// No line may break before the character (CL, CP, EX, IS, SY, NS, BA, GL, WJ, QU).
const NO_BEFORE: u8 = 1;
/// No line may break after it (OP, GL, WJ, QU).
const NO_AFTER: u8 = 2;
/// A line may break after it (BA).
const AFTER: u8 = 4;
/// A line may break on either side of it (ID and the East Asian punctuation).
const WIDE: u8 = 8;

/// The break behaviour of one character, as a set of the flags above.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct BreakClass(u8);

impl BreakClass {
    /// With `word-break: keep-all` an ideograph is a letter.
    pub(crate) fn keep_all(self) -> BreakClass {
        BreakClass(self.0 & !WIDE)
    }

    /// Whether a line may break between a character of this class and one of `next`.
    pub(crate) fn breaks_before(self, next: BreakClass) -> bool {
        next.0 & NO_BEFORE == 0 && self.0 & NO_AFTER == 0 && (self.0 & (AFTER | WIDE) != 0 || next.0 & WIDE != 0)
    }
}

/// Ideographs, kana, Hangul and the East Asian punctuation and width forms.
pub(crate) fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFFEF | 0x20000..=0x3FFFF)
}

/// A run of brackets that alternate opening and closing, from an opening one.
const RUN: u8 = 16;
/// OP and the opening quotation marks.
const OPEN: u8 = NO_AFTER;
/// CL, CP, EX, IS, SY, NS, HY and the closing quotation marks.
const CLOSE: u8 = NO_BEFORE;
const BA: u8 = NO_BEFORE | AFTER;
/// GL, WJ, QU, and the marks that join their base (CM, ZWJ).
const GLUE: u8 = NO_BEFORE | NO_AFTER;

/// The classes, sorted by code point.
const CLASSES: [(u32, u32, u8); 152] = [
    (0x21, 0x21, CLOSE), (0x22, 0x22, GLUE), (0x27, 0x27, GLUE), (0x28, 0x29, RUN), (0x2C, 0x2F, CLOSE),
    (0x3A, 0x3B, CLOSE), (0x3F, 0x3F, CLOSE), (0x5B, 0x5B, OPEN), (0x5D, 0x5D, CLOSE), (0x7B, 0x7B, OPEN),
    (0x7C, 0x7C, BA), (0x7D, 0x7D, CLOSE), (0xA0, 0xA0, GLUE), (0xA1, 0xA1, OPEN), (0xBF, 0xBF, OPEN),
    (0x300, 0x36F, GLUE), (0x37E, 0x37E, CLOSE), (0x589, 0x589, CLOSE), (0x58A, 0x58A, BA), (0x5BE, 0x5BE, BA),
    (0x60C, 0x60D, CLOSE), (0x61B, 0x61B, CLOSE), (0x61E, 0x61F, CLOSE), (0x6D4, 0x6D4, CLOSE), (0x7F8, 0x7F9, CLOSE),
    (0x964, 0x965, BA), (0xE5A, 0xE5B, BA), (0xF08, 0xF08, GLUE), (0xF0B, 0xF0B, BA), (0xF0C, 0xF0C, GLUE),
    (0xF0D, 0xF11, CLOSE), (0xF12, 0xF12, GLUE), (0xF14, 0xF14, CLOSE), (0xF34, 0xF34, BA), (0xF3A, 0xF3D, RUN),
    (0xF7F, 0xF7F, BA), (0xF85, 0xF85, BA), (0xFBE, 0xFBF, BA), (0xFD2, 0xFD2, BA), (0x104A, 0x104B, BA),
    (0x1361, 0x1361, BA), (0x1680, 0x1680, BA), (0x169B, 0x169C, RUN), (0x16EB, 0x16ED, BA), (0x1735, 0x1736, BA),
    (0x17D4, 0x17D5, BA), (0x17D6, 0x17D6, CLOSE), (0x17D8, 0x17D8, BA), (0x17DA, 0x17DA, BA),
    (0x1802, 0x1803, CLOSE), (0x1804, 0x1805, BA), (0x1808, 0x1809, CLOSE), (0x180E, 0x180E, GLUE),
    (0x1944, 0x1945, CLOSE), (0x1B5A, 0x1B5B, BA), (0x1B5D, 0x1B60, BA), (0x1C3B, 0x1C3F, BA), (0x1C7E, 0x1C7F, BA),
    (0x2000, 0x2006, BA), (0x2007, 0x2007, GLUE), (0x2008, 0x200A, BA), (0x200D, 0x200D, GLUE), (0x2010, 0x2010, BA),
    (0x2011, 0x2011, GLUE), (0x2012, 0x2013, BA), (0x2018, 0x2018, OPEN), (0x2019, 0x2019, CLOSE),
    (0x201A, 0x201A, OPEN), (0x201C, 0x201C, OPEN), (0x201D, 0x201D, CLOSE), (0x201E, 0x201E, OPEN),
    (0x2027, 0x2027, BA), (0x202F, 0x202F, GLUE), (0x203C, 0x203D, CLOSE), (0x2044, 0x2044, CLOSE),
    (0x2045, 0x2046, RUN), (0x2047, 0x2049, CLOSE), (0x2056, 0x2056, BA), (0x2058, 0x205B, BA), (0x205D, 0x205F, BA),
    (0x2060, 0x2060, GLUE), (0x207D, 0x207E, RUN), (0x208D, 0x208E, RUN), (0x2308, 0x230B, RUN),
    (0x2329, 0x232A, RUN), (0x2762, 0x2763, CLOSE), (0x2768, 0x2775, RUN), (0x27C5, 0x27C6, RUN),
    (0x27E6, 0x27EF, RUN), (0x2983, 0x2998, RUN), (0x29D8, 0x29DB, RUN), (0x29FC, 0x29FD, RUN),
    (0x2CF9, 0x2CF9, CLOSE), (0x2CFA, 0x2CFC, BA), (0x2CFE, 0x2CFE, CLOSE), (0x2CFF, 0x2CFF, BA),
    (0x2E0E, 0x2E15, BA), (0x2E17, 0x2E17, BA), (0x2E19, 0x2E19, BA), (0x2E22, 0x2E29, RUN), (0x2E2A, 0x2E2D, BA),
    (0x2E2E, 0x2E2E, CLOSE), (0x2E30, 0x2E30, BA), (0x2E55, 0x2E5C, RUN),
    (0x3000, 0x3000, BA), (0x3001, 0x3002, CLOSE), (0x3005, 0x3005, CLOSE), (0x3008, 0x3011, RUN), (0x3014, 0x301B, RUN),
    (0x301C, 0x301C, CLOSE), (0x301D, 0x301D, OPEN), (0x301E, 0x301F, CLOSE), (0x303B, 0x303C, CLOSE),
    (0x309B, 0x309E, CLOSE), (0x30A0, 0x30A0, CLOSE), (0x30FB, 0x30FB, CLOSE), (0x30FD, 0x30FE, CLOSE),
    (0xA60D, 0xA60D, BA), (0xA60E, 0xA60E, CLOSE), (0xA60F, 0xA60F, BA), (0xA876, 0xA877, CLOSE),
    (0xA8CE, 0xA8CF, BA), (0xA92E, 0xA92F, BA), (0xAA5D, 0xAA5F, BA), (0xFE10, 0xFE16, CLOSE), (0xFE17, 0xFE18, RUN),
    (0xFE35, 0xFE44, RUN), (0xFE47, 0xFE48, RUN), (0xFE50, 0xFE52, CLOSE), (0xFE54, 0xFE57, CLOSE),
    (0xFE59, 0xFE5E, RUN), (0xFEFF, 0xFEFF, GLUE), (0xFF01, 0xFF01, CLOSE), (0xFF08, 0xFF09, RUN),
    (0xFF0C, 0xFF0E, CLOSE), (0xFF1A, 0xFF1B, CLOSE), (0xFF1F, 0xFF1F, CLOSE), (0xFF3B, 0xFF3B, OPEN),
    (0xFF3D, 0xFF3D, CLOSE), (0xFF5B, 0xFF5B, OPEN), (0xFF5D, 0xFF5D, CLOSE), (0xFF5F, 0xFF60, RUN),
    (0xFF61, 0xFF61, CLOSE), (0xFF62, 0xFF63, RUN), (0xFF64, 0xFF65, CLOSE), (0xFF9E, 0xFF9F, CLOSE),
    (0x10100, 0x10102, BA), (0x1039F, 0x1039F, BA), (0x103D0, 0x103D0, BA), (0x1091F, 0x1091F, BA),
    (0x10A50, 0x10A57, BA), (0x12470, 0x12470, BA),
];

/// The class of `ch`: O(1) for an ASCII letter or digit, a binary search of the table for the rest.
pub(crate) fn break_class(ch: char) -> BreakClass {
    if ch.is_ascii_alphanumeric() {
        return BreakClass(0);
    }
    let c = ch as u32;
    let wide = if is_cjk(ch) { WIDE } else { 0 };
    let at = CLASSES.partition_point(|&(_, hi, _)| hi < c);
    let flags = match CLASSES.get(at) {
        Some(&(lo, _, RUN)) if lo <= c => [NO_AFTER, NO_BEFORE][((c - lo) % 2) as usize],
        Some(&(lo, _, flags)) if lo <= c => flags,
        _ => 0,
    };
    BreakClass(if flags == GLUE { GLUE } else { flags | wide })
}

#[cfg(test)]
mod tests {
    use super::*;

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
