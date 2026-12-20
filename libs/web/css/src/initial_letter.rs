#![forbid(unsafe_code)]
//! `initial-letter` (CSS Inline 3 §5): a `::first-letter` that spans several
//! lines is a float of its own, sized from the block's line height and the cap
//! height, so the block's lines wrap around it.

use crate::font_units::{self, FontUnitIndex};
use crate::{ComputedStyle, Float, LengthOrAuto, LengthPercentage, LineHeight, PropId, WritingMode};
use std::sync::Arc;

/// `<size> [<sink>]` of a computed `initial-letter`; `None` for `normal`.
fn size_and_sink(value: &str) -> Option<(f32, f32)> {
    let mut words = value.split(' ');
    let size = words.next()?.parse::<f32>().ok()?.max(1.0);
    let sink = match words.next() {
        None | Some("drop") => size.floor(),
        Some("raise") => 1.0,
        Some(n) => n.parse::<f32>().ok()?.max(1.0),
    };
    Some((size, sink))
}

impl ComputedStyle {
    /// How far above and below the alphabetic baseline the `text-box-edge` edges
    /// of this box's font lie, given its text ascent and descent.
    pub fn text_box_edges(&self, ascent: f32, descent: f32) -> (f32, f32) {
        let ext = self.inherited.ext.as_deref();
        let mut words = ext.and_then(|e| e.extra(PropId::TextBoxEdge)).unwrap_or("auto").split_ascii_whitespace();
        // `alphabetic` alone is the computed form of `text alphabetic`.
        let (first, second) = match (words.next(), words.next()) {
            (Some("alphabetic"), None) => (None, Some("alphabetic")),
            words => words,
        };
        let (ex, cap) = ext.and_then(|e| e.edge_ratios).unwrap_or((0.5, 0.7));
        let over = match first {
            Some("cap") => cap * self.inherited.font_size,
            Some("ex") => ex * self.inherited.font_size,
            _ => ascent,
        };
        let under = if second == Some("alphabetic") { 0.0 } else { descent };
        (over, under)
    }

    /// Whether this box is an initial letter.
    pub fn is_initial_letter(&self) -> bool {
        self.box_style.ext.as_deref().and_then(|e| e.extra(PropId::InitialLetter)).and_then(size_and_sink).is_some()
    }

    /// How far the lines of the block move down past the top of this initial
    /// letter: `(size - sink)` lines of `line_height`, for a raised letter.
    pub fn initial_letter_raise(&self, line_height: f32) -> f32 {
        let value = self.box_style.ext.as_deref().and_then(|e| e.extra(PropId::InitialLetter));
        value.and_then(size_and_sink).map_or(0.0, |(size, sink)| (size - sink).max(0.0) * line_height)
    }

    /// Explicit first-line adjustment, with percentages relative to the letter's inline size.
    pub fn initial_letter_wrap_offset(&self, width: f32) -> Option<f32> {
        let value = self.inherited.ext.as_ref()?.extra(PropId::InitialLetterWrap)?;
        let lp = crate::calc::parse_length_percentage(&crate::tokenize(value), &Default::default())?;
        Some(lp.resolve(width))
    }
}

/// Turns a `::first-letter` style with `initial-letter` into the float that
/// draws it: the cap height of the letter spans from the cap height of the first
/// line to the baseline of line `size`. `block` is the originating element.
pub(crate) fn apply(letter: &mut ComputedStyle, block: &ComputedStyle, faces: &FontUnitIndex, ahem: bool) {
    let value = letter.box_style.ext.as_deref().and_then(|e| e.extra(PropId::InitialLetter));
    let Some((size, sink)) = value.and_then(size_and_sink) else { return };
    let cap_of = |style: &ComputedStyle| {
        font_units::for_style(faces, &style.inherited).and_then(|r| r.cap).unwrap_or(if ahem { 0.8 } else { 0.7 }).max(0.1)
    };
    let body = block.inherited.font_size;
    let line = block.inherited.line_height_px(body * 1.2);
    let half_leading = (line - body) * 0.5;
    let mode = block.inherited.writing_mode();
    let align = letter.inherited.ext.as_ref().and_then(|e| e.extra(PropId::InitialLetterAlign)).unwrap_or("alphabetic");
    let border = align.starts_with("border-box");
    // The surrounding line supplies the target distance. Without font baselines,
    // synthesize hanging at four fifths of the ascent and ideographic at the em edges.
    let (span, offset) = match align.split_ascii_whitespace().last() {
        Some("hanging") => {
            let ascent = body * 0.8;
            let hanging = ascent * 0.8;
            (hanging, half_leading + ascent - hanging)
        }
        Some("leading") => (line, 0.0),
        Some("ideographic") => (body, half_leading),
        _ => (body * cap_of(block), half_leading),
    };
    let target = (size - 1.0) * line + span;
    let outer = if border {
        let (p, b) = (&letter.box_style.padding, letter.box_style.border_width);
        if mode.is_vertical() { b.horizontal() + p.left.resolve(0.) + p.right.resolve(0.) }
        else { b.vertical() + p.top.resolve(0.) + p.bottom.resolve(0.) }
    } else { 0.0 };
    let font_size = if border { (target - outer).max(0.0) } else { target / cap_of(letter) };
    // In upright vertical flow the letter's central baseline bisects the spanned lines.
    let start = if matches!(mode, WritingMode::VerticalRl | WritingMode::VerticalLr) {
        (size * line - font_size - outer) * 0.5
    } else {
        offset
    };
    // A letter sunk deeper than its size keeps its place and excludes more lines.
    let end = if sink > size { (sink * line - start - font_size - outer).max(0.0) } else { 0.0 };

    let add = |edge: &mut LengthOrAuto, px: f32| {
        let own = match edge {
            LengthOrAuto::Length(LengthPercentage::Px(v)) => *v,
            _ => 0.0,
        };
        *edge = LengthOrAuto::Length(LengthPercentage::Px(own + px));
    };
    // The block's first-line indent moves the letter, not the text beside it.
    let indent = match block.inherited.text_indent {
        LengthPercentage::Px(v) => v,
        _ => 0.0,
    };
    let rtl = block.inherited.direction == crate::Direction::Rtl;
    let margin = &mut letter.box_style.margin;
    match (mode, rtl) {
        (WritingMode::HorizontalTb, false) => add(&mut margin.left, indent),
        (WritingMode::HorizontalTb, true) => add(&mut margin.right, indent),
        (WritingMode::VerticalRl | WritingMode::VerticalLr | WritingMode::SidewaysRl, false) | (WritingMode::SidewaysLr, true) => add(&mut margin.top, indent),
        _ => add(&mut margin.bottom, indent),
    }
    match mode {
        WritingMode::HorizontalTb => {
            add(&mut margin.top, start);
            add(&mut margin.bottom, end);
        }
        WritingMode::VerticalRl | WritingMode::SidewaysRl => {
            add(&mut margin.right, start);
            add(&mut margin.left, end);
        }
        WritingMode::VerticalLr | WritingMode::SidewaysLr => {
            add(&mut margin.left, start);
            add(&mut margin.right, end);
        }
    }
    if letter.box_style.float == Float::None {
        letter.box_style.float = if rtl { Float::Right } else { Float::Left };
        letter.box_style.ext.get_or_insert_with(Default::default).float_logical = Some("inline-start");
    }
    let inherited = Arc::make_mut(&mut letter.inherited);
    inherited.font_size = font_size;
    inherited.line_height = LineHeight::Px(font_size);
}

#[cfg(test)]
mod tests {
    use crate::selector::tests::TestElement;
    use crate::{parse_stylesheet, Float, LengthOrAuto, PropId, StyleEngine, ViewportCtx};

    #[test]
    fn initial_letter_sizes_the_first_letter_from_the_block_lines() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "#s{font-size:20px;line-height:24px;text-indent:10px}
             #s::first-letter{initial-letter:raise 3;font-size:100px}"));
        let style = engine.compute_style(TestElement::default(), None, &[], ViewportCtx::default());
        let letter = style.box_style.first_letter.expect("a first-letter style");
        assert_eq!(letter.box_style.ext.as_ref().and_then(|e| e.extra(PropId::InitialLetter)), Some("3 raise"));
        // Two lines and the block's cap height, over the letter's cap height (0.7em).
        assert!((letter.inherited.font_size - (2.0 * 24.0 + 20.0 * 0.7) / 0.7).abs() < 0.01);
        assert_eq!(letter.box_style.float, Float::Left);
        assert_eq!(letter.box_style.margin.top, LengthOrAuto::px(2.0), "the block's half-leading");
        assert_eq!(letter.box_style.margin.left, LengthOrAuto::px(10.0), "the first-line indent");
        assert!(letter.is_initial_letter());
        assert_eq!(letter.initial_letter_raise(24.0), 48.0, "two lines above the first");
    }

    #[test]
    fn initial_letter_alignment_and_wrap_inherit_through_the_first_letter() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "#s{font:20px/24px Ahem;initial-letters-align:border-box leading;initial-letters-wrap:-10%}
             #s::first-letter{initial-letters:2;padding:2px}"));
        let style = engine.compute_style(TestElement::default(), None, &[], ViewportCtx::default());
        let letter = style.box_style.first_letter.unwrap();
        assert_eq!(letter.inherited.font_size, 44., "two full lines less the padding");
        assert_eq!(letter.box_style.margin.top, LengthOrAuto::px(0.));
        assert_eq!(letter.initial_letter_wrap_offset(40.), Some(-4.));
    }

    #[test]
    fn vertical_initial_letter_centers_in_spanned_lines_and_excludes_through_sink() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "#s{font:20px/24px Ahem;writing-mode:vertical-rl}
             #s::first-letter{initial-letter:2 3}"));
        let style = engine.compute_style(TestElement::default(), None, &[], ViewportCtx::default());
        let letter = style.box_style.first_letter.unwrap();
        assert_eq!(letter.inherited.font_size, 50.);
        assert_eq!(letter.box_style.margin.right, LengthOrAuto::px(-1.));
        assert_eq!(letter.box_style.margin.left, LengthOrAuto::px(23.));
    }

    #[test]
    fn text_box_edges_and_the_outline_keep_their_computed_keywords() {
        let engine = StyleEngine::new();
        let style = |css: &str| engine.compute_style(TestElement::default(), None, &crate::parse_inline_style(css), ViewportCtx::default());
        let edges = |css: &str| style(css).text_box_edges(16.0, 4.0);
        assert_eq!(edges("font-size:20px"), (16.0, 4.0));
        assert_eq!(edges("font-size:20px;text-box-edge:text alphabetic"), (16.0, 0.0), "computes to `alphabetic`");
        assert_eq!(edges("font-size:20px;text-box-edge:cap alphabetic"), (14.0, 0.0));
        assert_eq!(edges("font-size:20px;text-box-edge:ex text"), (10.0, 4.0));
        let current = |css: &str| style(css).box_style.paint.outline_color_current;
        assert!(current("color:red") && current("outline-color:currentcolor"));
        assert!(!current("outline-color:red"));
    }
}
