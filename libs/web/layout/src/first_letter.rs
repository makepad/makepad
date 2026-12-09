#![forbid(unsafe_code)]

//! `::first-letter`: which part of a block's first text the pseudo-element
//! covers (CSS 2.1 §5.12.2, CSS Pseudo-Elements 4 §2.3).

/// Code point ranges of the general categories Ps, Pe, Pi, Pf and Po
/// (Unicode 13), sorted.
const PUNCTUATION: &[(u32, u32)] = &[
    (0x21, 0x23), (0x25, 0x2A), (0x2C, 0x2C), (0x2E, 0x2F), (0x3A, 0x3B), (0x3F, 0x40), (0x5B, 0x5D), (0x7B, 0x7B),
    (0x7D, 0x7D), (0xA1, 0xA1), (0xA7, 0xA7), (0xAB, 0xAB), (0xB6, 0xB7), (0xBB, 0xBB), (0xBF, 0xBF), (0x37E, 0x37E),
    (0x387, 0x387), (0x55A, 0x55F), (0x589, 0x589), (0x5C0, 0x5C0), (0x5C3, 0x5C3), (0x5C6, 0x5C6), (0x5F3, 0x5F4),
    (0x609, 0x60A), (0x60C, 0x60D), (0x61B, 0x61B), (0x61E, 0x61F), (0x66A, 0x66D), (0x6D4, 0x6D4), (0x700, 0x70D),
    (0x7F7, 0x7F9), (0x830, 0x83E), (0x85E, 0x85E), (0x964, 0x965), (0x970, 0x970), (0x9FD, 0x9FD), (0xA76, 0xA76),
    (0xAF0, 0xAF0), (0xC77, 0xC77), (0xC84, 0xC84), (0xDF4, 0xDF4), (0xE4F, 0xE4F), (0xE5A, 0xE5B), (0xF04, 0xF12),
    (0xF14, 0xF14), (0xF3A, 0xF3D), (0xF85, 0xF85), (0xFD0, 0xFD4), (0xFD9, 0xFDA), (0x104A, 0x104F),
    (0x10FB, 0x10FB), (0x1360, 0x1368), (0x166E, 0x166E), (0x169B, 0x169C), (0x16EB, 0x16ED), (0x1735, 0x1736),
    (0x17D4, 0x17D6), (0x17D8, 0x17DA), (0x1800, 0x1805), (0x1807, 0x180A), (0x1944, 0x1945), (0x1A1E, 0x1A1F),
    (0x1AA0, 0x1AA6), (0x1AA8, 0x1AAD), (0x1B5A, 0x1B60), (0x1BFC, 0x1BFF), (0x1C3B, 0x1C3F), (0x1C7E, 0x1C7F),
    (0x1CC0, 0x1CC7), (0x1CD3, 0x1CD3), (0x2016, 0x2027), (0x2030, 0x203E), (0x2041, 0x2043), (0x2045, 0x2051),
    (0x2053, 0x2053), (0x2055, 0x205E), (0x207D, 0x207E), (0x208D, 0x208E), (0x2308, 0x230B), (0x2329, 0x232A),
    (0x2768, 0x2775), (0x27C5, 0x27C6), (0x27E6, 0x27EF), (0x2983, 0x2998), (0x29D8, 0x29DB), (0x29FC, 0x29FD),
    (0x2CF9, 0x2CFC), (0x2CFE, 0x2CFF), (0x2D70, 0x2D70), (0x2E00, 0x2E16), (0x2E18, 0x2E19), (0x2E1B, 0x2E2E),
    (0x2E30, 0x2E39), (0x2E3C, 0x2E3F), (0x2E41, 0x2E4F), (0x2E52, 0x2E52), (0x3001, 0x3003), (0x3008, 0x3011),
    (0x3014, 0x301B), (0x301D, 0x301F), (0x303D, 0x303D), (0x30FB, 0x30FB), (0xA4FE, 0xA4FF), (0xA60D, 0xA60F),
    (0xA673, 0xA673), (0xA67E, 0xA67E), (0xA6F2, 0xA6F7), (0xA874, 0xA877), (0xA8CE, 0xA8CF), (0xA8F8, 0xA8FA),
    (0xA8FC, 0xA8FC), (0xA92E, 0xA92F), (0xA95F, 0xA95F), (0xA9C1, 0xA9CD), (0xA9DE, 0xA9DF), (0xAA5C, 0xAA5F),
    (0xAADE, 0xAADF), (0xAAF0, 0xAAF1), (0xABEB, 0xABEB), (0xFD3E, 0xFD3F), (0xFE10, 0xFE19), (0xFE30, 0xFE30),
    (0xFE35, 0xFE4C), (0xFE50, 0xFE52), (0xFE54, 0xFE57), (0xFE59, 0xFE61), (0xFE68, 0xFE68), (0xFE6A, 0xFE6B),
    (0xFF01, 0xFF03), (0xFF05, 0xFF0A), (0xFF0C, 0xFF0C), (0xFF0E, 0xFF0F), (0xFF1A, 0xFF1B), (0xFF1F, 0xFF20),
    (0xFF3B, 0xFF3D), (0xFF5B, 0xFF5B), (0xFF5D, 0xFF5D), (0xFF5F, 0xFF65), (0x10100, 0x10102), (0x1039F, 0x1039F),
    (0x103D0, 0x103D0), (0x1056F, 0x1056F), (0x10857, 0x10857), (0x1091F, 0x1091F), (0x1093F, 0x1093F),
    (0x10A50, 0x10A58), (0x10A7F, 0x10A7F), (0x10AF0, 0x10AF6), (0x10B39, 0x10B3F), (0x10B99, 0x10B9C),
    (0x10F55, 0x10F59), (0x11047, 0x1104D), (0x110BB, 0x110BC), (0x110BE, 0x110C1), (0x11140, 0x11143),
    (0x11174, 0x11175), (0x111C5, 0x111C8), (0x111CD, 0x111CD), (0x111DB, 0x111DB), (0x111DD, 0x111DF),
    (0x11238, 0x1123D), (0x112A9, 0x112A9), (0x1144B, 0x1144F), (0x1145A, 0x1145B), (0x1145D, 0x1145D),
    (0x114C6, 0x114C6), (0x115C1, 0x115D7), (0x11641, 0x11643), (0x11660, 0x1166C), (0x1173C, 0x1173E),
    (0x1183B, 0x1183B), (0x11944, 0x11946), (0x119E2, 0x119E2), (0x11A3F, 0x11A46), (0x11A9A, 0x11A9C),
    (0x11A9E, 0x11AA2), (0x11C41, 0x11C45), (0x11C70, 0x11C71), (0x11EF7, 0x11EF8), (0x11FFF, 0x11FFF),
    (0x12470, 0x12474), (0x16A6E, 0x16A6F), (0x16AF5, 0x16AF5), (0x16B37, 0x16B3B), (0x16B44, 0x16B44),
    (0x16E97, 0x16E9A), (0x16FE2, 0x16FE2), (0x1BC9F, 0x1BC9F), (0x1DA87, 0x1DA8B), (0x1E95E, 0x1E95F),
];

/// Opening, closing, quote or other punctuation: what joins the first letter.
pub(crate) fn is_letter_punctuation(c: char) -> bool {
    let c = c as u32;
    let i = PUNCTUATION.partition_point(|&(_, end)| end < c);
    PUNCTUATION.get(i).is_some_and(|&(start, _)| start <= c)
}

/// Where the search for a first letter stands between two text nodes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LetterPhase {
    /// Nothing but white space so far.
    Start,
    /// Punctuation so far: the letter is still to come.
    Punctuation,
    /// The letter is out; punctuation in the next text still joins it.
    Letter,
}

/// The byte range of `text` that `::first-letter` covers, and the phase the
/// next text node continues in (`None`: the letter is complete). The letter
/// is the first letter unit with the punctuation before and after it; white
/// space before it is skipped. `None` when the text is blank and the search
/// has not begun. An empty range means the letter ended before this text.
pub(crate) fn first_letter_range(text: &str, phase: LetterPhase) -> Option<(usize, usize, Option<LetterPhase>)> {
    let start = match phase {
        LetterPhase::Start => text.find(|c: char| !matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{C}'))?,
        _ => 0,
    };
    // A space that does not collapse (a no-break space, an em space) is no letter, and
    // nothing after it is the first letter.
    if text[start..].starts_with(char::is_whitespace) {
        return Some((start, start, None));
    }
    let mut phase = phase;
    // Punctuation and the first typographic letter are whole grapheme
    // clusters. Combining marks on punctuation belong to that punctuation.
    for (offset, cluster) in crate::line_break::grapheme_indices(&text[start..]) {
        let c = cluster.chars().next().unwrap();
        if is_letter_punctuation(c) {
            if phase == LetterPhase::Start { phase = LetterPhase::Punctuation; }
        } else if phase == LetterPhase::Letter {
            if !crate::line_break::is_grapheme_extend(c) && !matches!(c, '\u{200C}' | '\u{200D}') {
                return Some((start, start + offset, None));
            }
        } else if c.is_whitespace() {
            return Some((start, start + offset, None));
        } else {
            phase = LetterPhase::Letter;
        }
    }
    Some((start, text.len(), Some(phase)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_letter_takes_the_letter_and_its_punctuation() {
        let part = |t: &'static str| first_letter_range(t, LetterPhase::Start).map(|(a, b, _)| &t[a..b]);
        assert_eq!(part("Test"), Some("T"), "a plain letter");
        assert_eq!(part("  \n Test"), Some("T"), "leading white space is skipped");
        assert_eq!(part(")T)est"), Some(")T)"), "closing punctuation on both sides");
        assert_eq!(part("\u{201C}A\u{201D} b"), Some("\u{201C}A\u{201D}"), "initial and final quotes");
        assert_eq!(part("\u{00A1}\u{00BF}Hola"), Some("\u{00A1}\u{00BF}H"), "several marks before the letter");
        assert_eq!(part("e\u{301}t"), Some("e\u{301}"), "a combining mark stays with its letter");
        assert_eq!(part("T-shirt"), Some("T"), "a dash (Pd) is not included");
        assert_eq!(part("9 lives"), Some("9"), "a digit is a letter unit");
        assert_eq!(part("\" quoted"), Some("\""), "punctuation before white space stands alone");
        assert_eq!(part(" \t"), None, "blank text has no first letter");
        assert_eq!(part("\u{A0}A"), Some(""), "a no-break space first: no first letter at all");
        let next = |t: &'static str, phase| first_letter_range(t, phase).map(|(a, b, next)| (&t[a..b], next));
        assert_eq!(next("\"", LetterPhase::Start), Some(("\"", Some(LetterPhase::Punctuation))), "the letter is in the next text");
        assert_eq!(next("This\"", LetterPhase::Punctuation), Some(("T", None)), "which completes it");
        assert_eq!(next("T", LetterPhase::Start), Some(("T", Some(LetterPhase::Letter))), "punctuation may follow in the next text");
        assert_eq!(next("\" x", LetterPhase::Letter), Some(("\"", None)), "and joins the letter");
        assert_eq!(next("est", LetterPhase::Letter), Some(("", None)), "a second letter does not");
        assert!(!is_letter_punctuation('-') && !is_letter_punctuation('_') && !is_letter_punctuation('a'));
        assert!(is_letter_punctuation('!') && is_letter_punctuation('\u{3002}') && is_letter_punctuation('\u{FF09}'));
        // In layout the letter is a box of its own, in the `::first-letter` style of its block.
        use crate::{compute_layout, LayoutInputNode, LineItem};
        use makepad_web_css::{ComputedStyle, Display};
        use makepad_web_types::{FixedTextMeasurer, Size};
        use std::sync::Arc;
        let mut letter = ComputedStyle::default();
        Arc::make_mut(&mut letter.inherited).font_size = 20.0;
        let mut block = ComputedStyle::default();
        (block.box_style.display, block.box_style.first_letter) = (Display::Block, Some(Arc::new(letter)));
        let children = vec![LayoutInputNode::text(3, " \"Hello\" world")];
        let block = LayoutInputNode::element(2, "p", block, children);
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default(), vec![block]);
        let tree = compute_layout(&root, Size::new(400.0, 100.0), &mut FixedTextMeasurer);
        let lines = tree.nodes.iter().find(|n| !n.lines.is_empty()).map(|n| &n.lines).expect("the block has a line");
        let runs: Vec<_> = lines[0].items.iter().filter_map(|item| match item {
            LineItem::Text(t) => Some((t.text.as_str(), tree.fragment_font(t).size_px)),
            _ => None,
        }).collect();
        assert_eq!(runs[0], ("\"H", 20.0), "the letter and its quote take the first-letter font");
        assert_eq!(runs[1..].iter().map(|r| r.0).collect::<String>(), "ello\" world", "the rest of the text follows unchanged");
        assert!(runs[1..].iter().all(|r| r.1 == 16.0), "in the block's own font");
    }
}

#[cfg(test)]
mod float_tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{ComputedStyle, Float};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    #[test]
    fn first_letter_float_absorbs_leading_punctuation_dynamically() {
        let mut block = ComputedStyle::default().anonymous_block();
        let mut letter = block.clone();
        letter.box_style.float = Float::Left;
        block.box_style.first_letter = Some(Arc::new(letter));
        let mut input = LayoutInputNode::element(0, "div", block, vec![]);
        for (contents, expected) in [("First", "F"), ("«\u{301}कु»rest", "«\u{301}कु»")] {
            if let LayoutInputNode::Element { children, .. } = &mut input {
                *children = vec![LayoutInputNode::text(1, contents)];
            }
            let tree = compute_layout(&input, Size::new(300., 100.), &mut FixedTextMeasurer);
            let float = tree.nodes.iter().find(|n| n.style.box_style.float == Float::Left).unwrap();
            let text: String = float.lines.iter().flat_map(|l| &l.items).filter_map(|i| match i {
                LineItem::Text(t) => Some(t.text.as_str()), _ => None,
            }).collect();
            assert_eq!(text, expected);
        }
    }
}
