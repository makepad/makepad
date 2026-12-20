//! CSS Inline 3 §4 alignment of an inline-level box in its parent: `vertical-align`,
//! `alignment-baseline` (with the parent's `dominant-baseline`) and `baseline-shift`.
#![forbid(unsafe_code)]

use crate::box_tree::{BoxKind, BoxNode};
use crate::ifc::Edge;
use crate::inline_segs::FontInfo;
use makepad_web_css::{tokenize, ComputedStyle, PropId, Token, VerticalAlign, WritingSpace};
use makepad_web_types::EdgeSizes;

fn box_keyword<'a>(style: &'a ComputedStyle, id: PropId) -> Option<&'a str> {
    style.box_style.ext.as_ref().and_then(|e| e.extra(id))
}

/// CSS Inline 3 §4.1 selects the first or last baseline of an atomic inline.
/// With `auto`, scrolling inline-blocks and replaced boxes synthesize a baseline.
pub(crate) fn baseline_source(child: &BoxNode<'_>) -> Option<bool> {
    match (&child.kind, box_keyword(&child.style, PropId::BaselineSource)) {
        (BoxKind::Replaced(_), _) => None,
        (_, Some("first")) => Some(true),
        _ if child.is_textarea => None,
        (_, Some("last")) => Some(false),
        (BoxKind::Flex | BoxKind::Grid | BoxKind::Table, _) => Some(true),
        _ if child.style.box_style.is_scroll_container() => None,
        _ => Some(false),
    }
}

/// The baseline `alignment-baseline: baseline` names in a box styled `parent`.
/// `None` keeps the alphabetic baseline.
fn dominant_baseline(parent: &ComputedStyle) -> Option<&str> {
    let v = parent.inherited.ext.as_ref().and_then(|e| e.extra(PropId::DominantBaseline))?;
    (v != "auto").then_some(v)
}

/// Half the parent's x-height, what `vertical-align: middle` raises a midpoint by.
/// The x-height is the CSS engine's: 0.8em for Ahem, else 0.5em.
fn half_x_height(parent_style: &ComputedStyle, parent: &FontInfo) -> f32 {
    let ahem = parent_style.inherited.font_family.first().is_some_and(|f| f.eq_ignore_ascii_case("ahem"));
    parent.font.size_px * if ahem { 0.4 } else { 0.25 }
}

/// Leave the default unresolved until the line's writing mode is known.
pub(crate) fn alignment<'a>(style: &'a ComputedStyle, parent: &'a ComputedStyle) -> Option<&'a str> {
    box_keyword(style, PropId::AlignmentBaseline)
        .filter(|&v| v != "baseline")
        .or_else(|| dominant_baseline(parent))
}

/// Distance of baseline `name` below a font's alphabetic baseline.
fn font_baseline(name: &str, style: &ComputedStyle, font: &FontInfo) -> f32 {
    match name {
        "ideographic" | "text-bottom" => font.descent,
        "text-top" => -font.ascent,
        "hanging" => -font.ascent * 0.8,
        "middle" => -half_x_height(style, font),
        "central" => (font.descent - font.ascent) / 2.0,
        "mathematical" => -font.ascent * 0.5,
        _ => 0.0,
    }
}

/// `baseline-shift` as a raise in pixels, or the line edge it aligns to.
/// Percentages are of the box's line height.
fn baseline_shift(style: &ComputedStyle, font: &FontInfo, parent: &FontInfo) -> (f32, Edge) {
    let Some(v) = box_keyword(style, PropId::BaselineShift) else { return (0.0, Edge::None) };
    let em = parent.font.size_px;
    match v {
        "sub" => (-em * 0.2, Edge::None),
        "super" => (em * 0.4, Edge::None),
        "top" => (0.0, Edge::Top),
        "bottom" => (0.0, Edge::Bottom),
        "center" => ((parent.ascent - parent.descent - font.ascent + font.descent) / 2.0, Edge::None),
        _ => (length(v, font.above + font.below), Edge::None),
    }
}

/// A computed `<length-percentage>`: `4px`, `50%` or a `calc()` sum of the two.
fn length(value: &str, percent_base: f32) -> f32 {
    if let Some(percent) = value.strip_suffix('%').and_then(|s| s.parse::<f32>().ok()) {
        return percent_base * percent / 100.0;
    }
    if let Some(px) = value.strip_suffix("px").and_then(|s| s.parse::<f32>().ok()) {
        return px;
    }
    let (mut total, mut sign) = (0.0, 1.0);
    for token in tokenize(value) {
        match token {
            Token::Dimension { value, .. } => total += sign * value,
            Token::Percentage(p) => total += sign * percent_base * p / 100.0,
            Token::Delim('-') => sign = -1.0,
            Token::Delim('+') => sign = 1.0,
            _ => {}
        }
    }
    total
}

/// Physical edges as the line breaker of `ws` sees them: left and right along
/// the line, top at its line-over side. Horizontal lines keep them as they are.
pub(crate) fn line_sides(ws: WritingSpace, edges: EdgeSizes) -> EdgeSizes {
    if ws.mode.is_vertical() { crate::writing_flex_pos::line_margins(ws, edges) } else { edges }
}

/// How far an inline box's alphabetic baseline sits below its parent's, and the
/// line edge it is aligned to instead, if any.
pub(crate) fn inline_box_shift(style: &ComputedStyle, parent_style: &ComputedStyle, own: &FontInfo, parent: &FontInfo) -> (f32, Edge) {
    let em = parent.font.size_px;
    let (mut down, mut edge) = match style.box_style.misc.vertical_align {
        VerticalAlign::Baseline => (0.0, Edge::None),
        VerticalAlign::Top => (0.0, Edge::Top),
        VerticalAlign::Bottom => (0.0, Edge::Bottom),
        VerticalAlign::Sub => (em * 0.2, Edge::None),
        VerticalAlign::Super => (-em * 0.4, Edge::None),
        VerticalAlign::Length(v) => (-v, Edge::None),
        VerticalAlign::Middle => ((own.ascent - own.descent) / 2.0 - half_x_height(parent_style, parent), Edge::None),
        VerticalAlign::TextTop => (own.above - parent.ascent, Edge::None),
        VerticalAlign::TextBottom => (parent.descent - own.below, Edge::None),
    };
    // Upright and mixed vertical lines align boxes on their central baselines
    // (CSS Writing Modes 4 §4.2).
    let central = parent_style.inherited.writing_mode().is_vertical() && !crate::writing_flex_pos::alphabetic_baseline(parent_style);
    let on_baseline = matches!(style.box_style.misc.vertical_align,
        VerticalAlign::Baseline | VerticalAlign::Sub | VerticalAlign::Super | VerticalAlign::Length(_));
    if let Some(name) = on_baseline.then(|| alignment(style, parent_style).or_else(|| central.then_some("central"))).flatten() {
        down += font_baseline(name, parent_style, parent) - font_baseline(name, style, own);
    } else if central && style.box_style.misc.vertical_align == VerticalAlign::Middle {
        // `middle` is measured from the parent's baseline, here the central one.
        down += font_baseline("central", parent_style, parent);
    }
    let (raise, shift_edge) = baseline_shift(style, own, parent);
    if shift_edge != Edge::None {
        edge = shift_edge;
    }
    (down - raise, edge)
}

/// The extents above and below its parent's baseline of an atomic inline
/// `height` tall whose own baseline is `ascent` below its top margin edge.
pub(crate) fn atomic_extents(
    ctx: &mut crate::bfc::Ctx,
    style: &ComputedStyle,
    parent_style: &ComputedStyle,
    parent: &FontInfo,
    height: f32,
    ascent: f32,
    has_baseline: bool,
) -> (f32, f32, Edge) {
    let em = parent.font.size_px;
    let (asc, desc) = (ascent, height - ascent);
    let (mut above, mut below, mut edge) = match style.box_style.misc.vertical_align {
        VerticalAlign::Baseline => (asc, desc, Edge::None),
        VerticalAlign::Middle => {
            let raise = half_x_height(parent_style, parent);
            (height / 2.0 + raise, height / 2.0 - raise, Edge::None)
        }
        VerticalAlign::Sub => (asc - em * 0.2, desc + em * 0.2, Edge::None),
        VerticalAlign::Super => (asc + em * 0.4, desc - em * 0.4, Edge::None),
        VerticalAlign::Length(v) => (asc + v, desc - v, Edge::None),
        VerticalAlign::TextTop => (parent.ascent, height - parent.ascent, Edge::None),
        VerticalAlign::TextBottom => (height - parent.descent, parent.descent, Edge::None),
        VerticalAlign::Top => (height, 0.0, Edge::Top),
        VerticalAlign::Bottom => (height, 0.0, Edge::Bottom),
    };
    if let Some(name) = alignment(style, parent_style) {
        // A box without a baseline set synthesizes one from its margin edges
        // (CSS Inline 3 §A.3).
        let own = match name {
            "text-top" | "hanging" => -ascent,
            "middle" | "central" | "mathematical" => height / 2.0 - ascent,
            "text-bottom" | "ideographic" => height - ascent,
            _ => 0.0,
        };
        let own = if has_baseline && matches!(name, "alphabetic" | "baseline") { 0.0 } else { own };
        let down = font_baseline(name, parent_style, parent) - own;
        (above, below) = (above - down, below + down);
    }
    let (raise, shift_edge) = match box_keyword(style, PropId::BaselineShift) {
        Some("sub") => (-em * 0.2, Edge::None),
        Some("super") => (em * 0.4, Edge::None),
        Some("top") => (0.0, Edge::Top),
        Some("bottom") => (0.0, Edge::Bottom),
        Some("center") => ((parent.ascent - parent.descent) / 2.0 - (above - below) / 2.0, Edge::None),
        Some(v) => {
            let line = if v.contains('%') {
                let own = crate::inline_segs::font_info(ctx, style);
                own.above + own.below
            } else { 0.0 };
            (length(v, line), Edge::None)
        }
        None => (0.0, Edge::None),
    };
    if shift_edge != Edge::None {
        (above, below, edge) = (height, 0.0, shift_edge);
    }
    (above + raise, below - raise, edge)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn middle_raises_the_midpoint_by_half_the_parents_x_height() {
        let mut ctx = crate::bfc::Ctx { measurer: &mut makepad_web_types::FixedTextMeasurer,
            viewport: makepad_web_types::Size::new(300., 200.), clamp: Default::default(),
            orthogonal_limit: None, frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default() };
        let mut child = ComputedStyle::default().anonymous_block();
        child.box_style.misc_mut().vertical_align = VerticalAlign::Middle;
        for (family, half) in [("Ahem", 8.), ("serif", 5.)] {
            let mut parent = ComputedStyle::default().anonymous_block();
            let inherited = std::sync::Arc::make_mut(&mut parent.inherited);
            inherited.font_size = 20.;
            inherited.font_family = vec![family.into()].into();
            let font = crate::inline_segs::font_info(&mut ctx, &parent);
            let (above, below, _) = atomic_extents(&mut ctx, &child, &parent, &font, 40., 40., false);
            assert_eq!((above, below), (20. + half, 20. - half), "{family}");
            let mut aligned = parent.anonymous_block();
            aligned.box_style.ext.get_or_insert_with(Default::default)
                .set_extra(PropId::AlignmentBaseline, Some("middle".into()));
            let (a, b, _) = atomic_extents(&mut ctx, &aligned, &parent, &font, 40., 40., false);
            assert_eq!((a, b), (above, below), "{family} synthesized x-middle");
            std::sync::Arc::make_mut(&mut aligned.inherited).font_size = 10.;
            let small = crate::inline_segs::font_info(&mut ctx, &aligned);
            assert_eq!(inline_box_shift(&aligned, &parent, &small, &font).0, -half / 2.);
        }
    }

    #[test]
    fn computed_shift_lengths_sum_their_terms() {
        assert_eq!(length("-4px", 40.0), -4.0);
        assert_eq!(length("-100%", 40.0), -40.0);
        assert_eq!(length("calc(50% - 3px)", 40.0), 17.0);
        let mut ctx = crate::bfc::Ctx { measurer: &mut makepad_web_types::FixedTextMeasurer,
            viewport: makepad_web_types::Size::new(300., 200.), clamp: Default::default(),
            orthogonal_limit: None, frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default() };
        let parent = ComputedStyle::default();
        let font = crate::inline_segs::font_info(&mut ctx, &parent);
        let mut child = parent.anonymous_block();
        std::sync::Arc::make_mut(&mut child.inherited).line_height = makepad_web_css::LineHeight::Px(40.);
        child.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::BaselineShift, Some("50%".into()));
        let (above, below, _) = atomic_extents(&mut ctx, &child, &parent, &font, 60., 30., false);
        assert_eq!((above, below), (50., 10.));
    }
}
