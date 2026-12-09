#![forbid(unsafe_code)]
//! CSS Text 4 §8.5 spacing at ideograph/letter and ideograph/digit boundaries.

use super::{SegKind, Segs};
use makepad_web_css::{BoxStyle, InheritedStyle, PropId, WritingMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoSpaceClass {
    Ideograph,
    Letter,
    Numeral,
    NarrowPunctuation,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AutoSpaceFlags {
    pub ideograph_alpha: bool,
    pub ideograph_numeric: bool,
    pub insert: bool,
    pub factor: f32,
    pub chinese: bool,
    pub upright: bool,
}

pub(crate) fn classify_char(ch: char) -> AutoSpaceClass {
    use AutoSpaceClass::*;
    match ch {
        'A'..='Z' | 'a'..='z' => Letter,
        '0'..='9' => Numeral,
        _ if ch.is_ascii_punctuation() => NarrowPunctuation,
        _ if ch.is_ascii() => Other,
        _ => match ch as u32 {
            0x3005..=0x3007 | 0x303B | 0x3041..=0x3096 | 0x309D..=0x309F |
            0x30A1..=0x30FA | 0x30FC..=0x30FF | 0x3105..=0x312F | 0x31A0..=0x31BF |
            0x31F0..=0x31FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF |
            0x1B000..=0x1B122 | 0x20000..=0x2EE5F | 0x2F800..=0x2FA1F |
            0x30000..=0x3347F => Ideograph,
            0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7FF | 0xFF00..=0xFFEF => Other,
            _ if ch.is_alphabetic() => Letter,
            _ => Other,
        },
    }
}

pub(crate) fn parse_text_autospace(_bs: &BoxStyle, inh: &InheritedStyle) -> AutoSpaceFlags {
    let factor = inh.ext.as_deref().and_then(|e| e.extra(PropId::TextAutospaceSize)).and_then(|s| s.parse().ok()).unwrap_or(0.125);
    let chinese = inh.lang().is_some_and(|tag| tag.split('-').next().unwrap_or("").eq_ignore_ascii_case("zh"));
    let Some(v) = inh.ext.as_ref().and_then(|e| e.extra(PropId::TextAutospace)) else {
        return AutoSpaceFlags { ideograph_alpha: false, ideograph_numeric: false, insert: false, factor, chinese, upright: false };
    };
    let upright = matches!(inh.writing_mode(), WritingMode::VerticalLr | WritingMode::VerticalRl)
        && inh.ext.as_deref().and_then(|e| e.extra(PropId::TextOrientation)) == Some("upright");
    let normal = matches!(v, "auto" | "normal");
    AutoSpaceFlags {
        factor, chinese, upright,
        ideograph_alpha: normal || v.split_ascii_whitespace().any(|k| k == "ideograph-alpha"),
        ideograph_numeric: normal || v.split_ascii_whitespace().any(|k| k == "ideograph-numeric"),
        insert: v != "no-autospace",
    }
}

pub(crate) fn pair_autospace_px(prev: AutoSpaceClass, next: AutoSpaceClass,
    flags: AutoSpaceFlags, font_size: f32) -> f32 {
    use AutoSpaceClass::*;
    let enabled = match (prev, next) {
        (Ideograph, Letter) | (Letter, Ideograph) => flags.ideograph_alpha,
        (Ideograph, Numeral) | (Numeral, Ideograph) => flags.ideograph_numeric,
        (Ideograph, NarrowPunctuation) | (NarrowPunctuation, Ideograph) => flags.chinese && flags.ideograph_alpha,
        _ => false,
    };
    if flags.insert && enabled { font_size * flags.factor } else { 0.0 }
}

/// Suppress a boundary gap when its non-ideographic side is typeset upright.
pub(crate) fn boundary_autospace_px(prev: AutoSpaceClass, prev_flags: AutoSpaceFlags,
    next: AutoSpaceClass, next_flags: AutoSpaceFlags, size: f32) -> f32 {
    if (prev != AutoSpaceClass::Ideograph && prev_flags.upright)
        || (next != AutoSpaceClass::Ideograph && next_flags.upright) { return 0.0; }
    pair_autospace_px(prev, next, prev_flags, size).min(pair_autospace_px(prev, next, next_flags, size))
}

/// Mark potential gaps in logical order. The line builder consumes a gap only
/// if both adjacent typographic units make it onto the same line.
pub(super) fn measure(segs: &mut Segs) {
    if segs.buf.is_ascii() { return; }
    let mut previous: Option<(AutoSpaceClass, AutoSpaceFlags, f32)> = None;
    for s in &mut segs.segs {
        match s.kind {
            SegKind::Word if s.start < s.end => {
                let mut bases = segs.buf[s.start..s.end].chars()
                    .filter(|&c| !crate::line_break::is_grapheme_extend(c));
                let Some(first) = bases.next() else { continue };
                let font = &segs.fonts[s.font];
                if let Some((prev, prev_flags, prev_size)) = previous {
                    let size = prev_size.min(font.font.size_px);
                    s.autospace_before = boundary_autospace_px(prev, prev_flags, classify_char(first), font.autospace, size);
                }
                previous = Some((classify_char(bases.next_back().unwrap_or(first)), font.autospace, font.font.size_px));
            }
            SegKind::Atomic | SegKind::Break => previous = None,
            SegKind::Space if s.start < s.end => previous = None,
            _ => {}
        }
        if s.autospace_barrier_after { previous = None; }
    }
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{style_ext::InheritedExt, BoxStyle, ComputedStyle, Display, PropId, WhiteSpace};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    #[test]
    fn text_autospace_after_a_combining_mark_that_starts_a_text_node() {
        let el = |id, display, ch| {
            let mut s = ComputedStyle { box_style: BoxStyle { display, ..Default::default() }, ..Default::default() };
            let inh = Arc::make_mut(&mut s.inherited);
            (inh.font_size, inh.white_space) = (16.0, WhiteSpace::Pre);
            let mut ext = InheritedExt::default();
            ext.set_extra(PropId::TextAutospace, Some("normal".into()));
            inh.ext = Some(Arc::new(ext));
            LayoutInputNode::element(id, "x", s, ch)
        };
        let t = LayoutInputNode::text;
        // a, a span holding U+0301, then U+0302 and an ideograph: both marks extend the `a`,
        // so the 2px (1/8 em) autospace falls before 永, not before U+0302.
        let root = el(1, Display::Block, vec![t(2, "a"), el(10, Display::Inline, vec![t(11, "\u{301}")]), t(3, "\u{302}永")]);
        let tree = compute_layout(&root, Size::new(400.0, 100.0), &mut FixedTextMeasurer);
        let runs: Vec<(String, f32)> = tree.nodes[0].lines[0].items.iter().filter_map(|i| match i {
            LineItem::Text(t) => Some((t.text.clone(), t.rect.x)),
            _ => None,
        }).collect();
        let x = |s: &str| runs.iter().find(|r| r.0.contains(s)).map(|r| r.1).unwrap();
        assert_eq!(x("\u{302}"), 2.0 * 9.6, "U+0302 follows a and U+0301 without a gap: {runs:?}");
        assert_eq!(x("永"), 3.0 * 9.6 + 2.0, "a 2px gap before 永: {runs:?}");
    }
}
