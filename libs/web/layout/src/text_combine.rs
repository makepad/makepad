#![forbid(unsafe_code)]

//! `text-combine-upright` (CSS Writing Modes 4 §9): in a `vertical-*` line, `all` sets an
//! element's text, and `digits n` each run of at most `n` ASCII digits, as one horizontal
//! composition that takes one em of the line. The line breaker measures a composition as that
//! em; projection gives it one upright cell, which paint compresses the glyphs into.

use makepad_web_css::{ComputedStyle, PropId, WritingMode};
use makepad_web_types::{FontSpec, TextMeasurer};
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Combine {
    All,
    Digits(usize),
}

/// How text of `style` combines in its own lines; `None` outside `vertical-*`.
pub(crate) fn of(style: &ComputedStyle) -> Option<Combine> {
    if !matches!(style.inherited.writing_mode(), WritingMode::VerticalRl | WritingMode::VerticalLr) {
        return None;
    }
    let value = style.inherited.ext.as_deref()?.extra(PropId::TextCombineUpright)?;
    match value.split_once(' ') {
        Some(("digits", n)) => n.parse().ok().map(Combine::Digits),
        _ => (value == "all").then_some(Combine::All),
    }
}

/// The compositions of `text`, in order, as byte ranges.
pub(crate) fn compositions(text: &str, combine: Combine) -> Vec<Range<usize>> {
    match combine {
        Combine::All if text.is_empty() => Vec::new(),
        Combine::All => std::iter::once(0..text.len()).collect(),
        Combine::Digits(n) => {
            let mut out = Vec::new();
            let mut start = None;
            for (i, c) in text.char_indices().chain([(text.len(), ' ')]) {
                if c.is_ascii_digit() {
                    start.get_or_insert(i);
                } else if let Some(s) = start.take() {
                    if i - s <= n { out.push(s..i) }
                }
            }
            out
        }
    }
}

/// The advance one composition takes along its line: one em, plus the font's letter spacing.
pub(crate) fn advance(font: &FontSpec) -> f32 {
    font.size_px + font.letter_spacing
}

/// The natural width of a composition's glyphs, which letter spacing does not part.
pub(crate) fn glyph_width(measurer: &mut dyn TextMeasurer, font: &FontSpec, text: &str) -> f32 {
    if font.letter_spacing == 0.0 {
        return measurer.measure_width(font, text);
    }
    let mut tight = font.clone();
    tight.letter_spacing = 0.0;
    measurer.measure_width(&tight, text)
}

/// The advance of `text` with its compositions counted as one em each.
pub(crate) fn measure(measurer: &mut dyn TextMeasurer, font: &FontSpec, text: &str, combine: Combine) -> f32 {
    let mut width = measurer.measure_width(font, text);
    for r in compositions(text, combine) {
        width += advance(font) - measurer.measure_width(font, &text[r]);
    }
    width
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digit_runs_longer_than_the_limit_stay_apart() {
        assert_eq!(compositions("a12b345c6", Combine::Digits(2)), [1..3, 8..9]);
        assert_eq!(compositions("2024", Combine::Digits(4)), [0..4]);
        assert_eq!(compositions("ab", Combine::All), [0..2]);
    }
}
