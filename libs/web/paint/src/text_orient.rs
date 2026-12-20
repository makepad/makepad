#![forbid(unsafe_code)]
//! Glyph orientation in projected columns (CSS Writing Modes 4 §5.1, UAX #50).
//!
//! Layout projects a vertical line into a physical column and marks each of its text runs with
//! the column's writing mode ([`TextFragment::projected_mode`]); the run's `rect` is then its
//! physical cell, `w` across the column and `h` along it. [`placement`] is the one geometry the
//! foreground, shadows, decorations, `background-clip: text` masks and ink bounds share:
//!
//! - a sideways run turns clockwise (counterclockwise in `sideways-lr`), so its local `h × w`
//!   box lands exactly on the cell and its line-over side on the column's;
//! - an upright unit stays unturned and centers its natural horizontal advance and em box in
//!   the cell; its decorations still run along the column;
//! - a `text-combine-upright` composition does too, compressed across to the em when its
//!   glyphs are wider;
//! - a run of an unprojected line keeps its horizontal geometry, whatever its computed style.
//!
//! Decorations resolve across the line in the line's own terms ([`across`]): the physical y of
//! a horizontal line, or a column's distance from its line-over edge.

use makepad_web_css::{parse_color_str, tokenize, PropId, Token, WritingMode};
use makepad_web_layout::{LineItem, PaintableTree, TextFragment};
use makepad_web_types::{Color, DisplayItem, DisplayList, FontSpec, Point, Rect, TextDecoration, TextMeasurer};
use std::borrow::Cow;

/// How a run's glyphs stand in its cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GlyphOrientation {
    Horizontal,
    Upright,
    Combined,
    Clockwise,
    Counterclockwise,
}

/// Where a run's glyphs go: under `transform` when set, at local `pos`, decorated over `max_width`.
pub(crate) struct RunPlacement {
    pub(crate) transform: Option<[f32; 6]>,
    pub(crate) pos: Point,
    pub(crate) max_width: f32,
    /// The em box the glyphs cover: physical, in the caller's coordinate space.
    pub(crate) bounds: Rect,
}

/// Code point ranges with Vertical_Orientation `U` or `Tu` (UAX #50): upright in `mixed`. A
/// compact table of the blocks and symbols met in practice, written without a versioned
/// `VerticalOrientation.txt` at hand: not full Unicode coverage. Everything outside it, ASCII
/// digits included, turns sideways (`R`, and `Tr`, as no vertical alternate is available).
const UPRIGHT: &[(u32, u32)] = &[
    (0x00A7, 0x00A7), (0x00A9, 0x00A9), (0x00AE, 0x00AE), (0x00B1, 0x00B1), (0x00BC, 0x00BE),
    (0x00D7, 0x00D7), (0x00F7, 0x00F7), (0x02EA, 0x02EB), (0x1100, 0x11FF), (0x1401, 0x167F),
    (0x18B0, 0x18FF), (0x2016, 0x2016), (0x2020, 0x2021), (0x2030, 0x2031), (0x203B, 0x203C),
    (0x2042, 0x2042), (0x2047, 0x2049), (0x2051, 0x2051), (0x20DD, 0x20E0), (0x20E2, 0x20E4),
    (0x2100, 0x2101), (0x2103, 0x2109), (0x210F, 0x210F), (0x2113, 0x2114), (0x2116, 0x2117),
    (0x211E, 0x2123), (0x2125, 0x2125), (0x2127, 0x2127), (0x2129, 0x2129), (0x212E, 0x212E),
    (0x2135, 0x213F), (0x2145, 0x214A), (0x214C, 0x214D), (0x214F, 0x2189), (0x218C, 0x218F),
    (0x221E, 0x221E), (0x2234, 0x2235), (0x2300, 0x2307), (0x230C, 0x231F), (0x2324, 0x2328),
    (0x232B, 0x232B), (0x237D, 0x239A), (0x23BE, 0x23CD), (0x23CF, 0x23CF), (0x23D1, 0x23DB),
    (0x23E2, 0x2422), (0x2424, 0x24FF), (0x25A0, 0x2619), (0x2620, 0x2767), (0x2776, 0x2793), (0x2B12, 0x2B2F),
    (0x2B50, 0x2B59), (0x2BB8, 0x2BFF), (0x2E80, 0x3007), (0x3012, 0x3013), (0x3020, 0x302F),
    (0x3031, 0x309F), (0x30A1, 0x30FB), (0x30FD, 0xA4CF), (0xA960, 0xA97F), (0xAC00, 0xD7FF),
    (0xE000, 0xFAFF), (0xFE10, 0xFE1F), (0xFE30, 0xFE48), (0xFE50, 0xFE57), (0xFE5F, 0xFE62), (0xFE64, 0xFE6F),
    (0xFF01, 0xFF07), (0xFF0A, 0xFF0C), (0xFF0E, 0xFF19), (0xFF1F, 0xFF3A), (0xFF3C, 0xFF3C),
    (0xFF3E, 0xFF3E), (0xFF40, 0xFF5A), (0xFFE0, 0xFFE2), (0xFFE4, 0xFFE7), (0x10980, 0x1099F),
    (0x11580, 0x115FF), (0x11A00, 0x11AAF), (0x13000, 0x1345F), (0x14400, 0x1467F), (0x16FE0, 0x18AFF),
    (0x1AFF0, 0x1B2FF), (0x1D000, 0x1D1FF), (0x1D2E0, 0x1D37F), (0x1D800, 0x1DAAF), (0x1F000, 0x1F7FF),
    (0x1F900, 0x1FAFF), (0x20000, 0x3FFFD), (0xF0000, 0x10FFFD),
];

/// Whether a typographic unit with base `base` stands upright in `text-orientation: mixed`.
pub(crate) fn upright_in_mixed(base: char) -> bool {
    let c = base as u32;
    let i = UPRIGHT.partition_point(|&(_, end)| end < c);
    UPRIGHT.get(i).is_some_and(|&(start, _)| start <= c)
}


/// What a shaping backend draws: the logical cursive text when layout recorded one, else the
/// run's own text. `t.text` stays the source scalars for selection and copy.
pub(crate) fn shaped(t: &TextFragment) -> &str {
    t.shaping_text.as_deref().unwrap_or(&t.text)
}

/// The orientation of `t`'s glyphs. Sideways modes turn regardless of `text-orientation`; in
/// `vertical-*` the owner's `text-orientation` decides, `mixed` by the unit's base (projection
/// made every upright unit a run of its own, and combining marks follow their base).
pub(crate) fn orientation(tree: &PaintableTree, t: &TextFragment) -> GlyphOrientation {
    match t.projected_mode {
        None | Some(WritingMode::HorizontalTb) => GlyphOrientation::Horizontal,
        Some(WritingMode::SidewaysRl) => GlyphOrientation::Clockwise,
        Some(WritingMode::SidewaysLr) => GlyphOrientation::Counterclockwise,
        Some(WritingMode::VerticalRl | WritingMode::VerticalLr) if t.combined => GlyphOrientation::Combined,
        Some(WritingMode::VerticalRl | WritingMode::VerticalLr) => {
            let style = &tree.nodes[t.owner].style;
            match style.inherited.ext.as_deref().and_then(|e| e.extra(PropId::TextOrientation)) {
                Some("upright") => GlyphOrientation::Upright,
                Some("sideways") => GlyphOrientation::Clockwise,
                _ if t.text.chars().next().is_some_and(upright_in_mixed) => GlyphOrientation::Upright,
                _ => GlyphOrientation::Clockwise,
            }
        }
    }
}

/// The matrix that maps a local run box `h × w` at the origin onto `cell`, turned by `o`.
fn turned(o: GlyphOrientation, cell: Rect) -> [f32; 6] {
    if o == GlyphOrientation::Counterclockwise {
        [0.0, -1.0, 1.0, 0.0, cell.x, cell.y + cell.height]
    } else {
        [0.0, 1.0, -1.0, 0.0, cell.x + cell.width, cell.y]
    }
}

/// The turn of a column's decorations: they follow the line, whatever its glyphs do.
fn column_turn(t: &TextFragment) -> GlyphOrientation {
    if t.projected_mode == Some(WritingMode::SidewaysLr) { GlyphOrientation::Counterclockwise } else { GlyphOrientation::Clockwise }
}

/// The placement of `t`'s glyphs with its cell moved by `offset` (a shadow's physical offset).
/// The run that draws a lam-alef split with a neighbour run moves its start by `shaping_offset`
/// along its run direction and spans `shaping_advance`, the pair's joint extent.
pub(crate) fn placement(tree: &PaintableTree, t: &TextFragment, offset: Point) -> RunPlacement {
    let cell = Rect::new(t.rect.x + offset.x, t.rect.y + offset.y, t.rect.width, t.rect.height);
    // Keep the cell's used advance for selection and draw the original glyph
    // with its blank half extending outside the cell.
    let (shift, span) = if t.trimmed {
        let em = tree.fragment_font(t).size_px;
        (t.punctuation_offset(em), em)
    } else {
        (t.shaping_offset, t.shaping_advance)
    };
    match orientation(tree, t) {
        GlyphOrientation::Horizontal if span > 0.0 => {
            let bounds = Rect::new(cell.x + shift, cell.y, span, cell.height);
            RunPlacement { transform: None, pos: Point::new(bounds.x, cell.y), max_width: span, bounds }
        }
        GlyphOrientation::Horizontal => RunPlacement { transform: None, pos: Point::new(cell.x, cell.y), max_width: cell.width, bounds: cell },
        GlyphOrientation::Upright => {
            // Layout's natural advance `a` and the pre-projection em box height `e`, which is the
            // cell's width; a stretched or trimmed used advance only changes the cell's height.
            let (a, e) = (t.natural_horizontal_advance, cell.width);
            let pos = Point::new(cell.x + (cell.width - a) * 0.5, cell.y + (cell.height - e) * 0.5);
            RunPlacement { transform: None, pos, max_width: a, bounds: Rect::new(pos.x, pos.y, a, e) }
        }
        GlyphOrientation::Combined => {
            let (a, e) = (t.natural_horizontal_advance, cell.width);
            let squeeze = if a > 0.0 { (tree.fragment_font(t).size_px / a).min(1.0) } else { 1.0 };
            let (x, y) = (cell.x + (cell.width - a * squeeze) * 0.5, cell.y + (cell.height - e) * 0.5);
            RunPlacement { transform: Some([squeeze, 0.0, 0.0, 1.0, x, y]), pos: Point::ZERO, max_width: a, bounds: Rect::new(x, y, a * squeeze, e) }
        }
        o if span > 0.0 => {
            // The local run start is the cell's top, or its bottom turned counterclockwise.
            let y = if o == GlyphOrientation::Counterclockwise { cell.bottom() - shift - span } else { cell.y + shift };
            let bounds = Rect::new(cell.x, y, cell.width, span);
            RunPlacement { transform: Some(turned(o, cell)), pos: Point::new(shift, 0.0), max_width: span, bounds }
        }
        o => RunPlacement { transform: Some(turned(o, cell)), pos: Point::ZERO, max_width: cell.height, bounds: cell },
    }
}

/// The conservative ink box of `t`'s glyphs: their em box widened by `pad` on both sides across
/// the glyphs' own line direction, turned with them.
pub(crate) fn padded_bounds(tree: &PaintableTree, t: &TextFragment, pad: f32) -> Rect {
    let p = placement(tree, t, Point::ZERO);
    let b = p.bounds;
    if p.transform.is_some() && !t.combined {
        Rect::new(b.x - pad, b.y, b.width + 2.0 * pad, b.height)
    } else {
        Rect::new(b.x, b.y - pad, b.width, b.height + 2.0 * pad)
    }
}

fn wrap(m: Option<[f32; 6]>, item: DisplayItem, out: &mut Vec<DisplayItem>) {
    match m {
        Some(m) => out.extend([DisplayItem::PushTransform(m), item, DisplayItem::PopTransform]),
        None => out.push(item),
    }
}

fn decoration_run(texts: &mut DisplayList, pos: Point, max_width: f32, font: &FontSpec, color: Color, decoration: TextDecoration) -> DisplayItem {
    texts.text_run(pos, max_width, " ", font, color, decoration)
}

/// CSS Text Decoration §3.1. A custom string contributes its first typographic unit.
fn emphasis_mark(style: &str) -> Option<Cow<'static, str>> {
    Some(Cow::Borrowed(match style {
        "dot" => "•",
        "open dot" => "◦",
        "circle" => "●",
        "open circle" => "○",
        "double-circle" => "◉",
        "open double-circle" => "◎",
        "triangle" => "▲",
        "open triangle" => "△",
        "sesame" => "\u{fe45}",
        "open sesame" => "\u{fe46}",
        _ => {
            let Token::String(mut s) = tokenize(style).into_iter().next()? else { return None };
            let len = TextFragment::emphasis_units(&s).next()?.0.len();
            s.truncate(len);
            return Some(Cow::Owned(s));
        }
    }))
}

/// Paint a half-em mark centered on each typographic unit. The fragment owns
/// the used advance; the fallback metrics only divide it among its clusters.
/// A combined upright run is a single unit. Shadows and masks override the ink.
pub(crate) fn emit_emphasis(tree: &PaintableTree, t: &TextFragment, offset: Point, ink: Option<Color>,
    texts: &mut DisplayList, out: &mut Vec<DisplayItem>) -> Option<Rect> {
    let style = &tree.nodes[t.owner].style.inherited;
    let ext = style.ext.as_deref()?;
    let mark = emphasis_mark(ext.extra(PropId::TextEmphasisStyle)?)?;
    let color = ink.unwrap_or_else(|| ext.extra(PropId::TextEmphasisColor).and_then(parse_color_str).unwrap_or(t.color));
    let base = tree.fragment_font(t);
    let em = base.size_px * 0.5;
    let (start, end) = along(t, t.rect);
    if em <= 0.0 || end <= start || color.a == 0 { return None; }
    let font = FontSpec { size_px: em, word_spacing: 0.0, letter_spacing: 0.0, ..base.clone() };
    let width = crate::AhemTextMeasurer.measure_width(&font, &mark);
    let mode = t.projected_mode.unwrap_or_default();
    let under = TextFragment::emphasis_under(style, mode);
    let left = under ^ (mode == WritingMode::SidewaysLr);
    let sideways = matches!(mode, WritingMode::SidewaysRl | WritingMode::SidewaysLr)
        || (mode.is_vertical() && ext.extra(PropId::TextOrientation) == Some("sideways"));
    let mut bounds = None;
    let mut draw = |center: f32| {
        let (cell, turn) = if mode.is_vertical() {
            let x = if left { t.rect.x - em } else { t.rect.right() };
            if sideways {
                (Rect::new(x, center - width * 0.5, em, width), true)
            } else {
                (Rect::new(x + (em - width) * 0.5, center - em * 0.5, width, em), false)
            }
        } else {
            let y = if under { t.rect.bottom() } else { t.rect.y - em };
            (Rect::new(center - width * 0.5, y, width, em), false)
        };
        let cell = Rect::new(cell.x + offset.x, cell.y + offset.y, cell.width, cell.height);
        let pos = if turn { Point::ZERO } else { Point::new(cell.x, cell.y) };
        let run = texts.text_run(pos, width, &mark, &font, color, TextDecoration::default());
        wrap(turn.then(|| turned(column_turn(t), cell)), run, out);
        bounds = Some(bounds.map_or(cell, |r| crate::mask::union(r, cell)));
    };
    let mut units = TextFragment::emphasis_units(&t.text);
    let (_, marked) = units.next()?;
    if t.combined || (!base.is_spaced() && units.next().is_none()) {
        if t.combined || marked { draw((start + end) * 0.5); }
    } else {
        // Tracking follows the glyph. The layout box may have dropped the
        // final space at a boundary, so distributing its width shifts marks.
        let scale = if base.is_spaced() {
            1.0
        } else {
            let natural = crate::AhemTextMeasurer.measure_width(base, &t.text);
            if natural <= 0.0 { return None; }
            (end - start) / natural
        };
        let mut pen = 0.0;
        for (unit, marked) in TextFragment::emphasis_units(&t.text) {
            let advance = crate::AhemTextMeasurer.measure_width(base, unit) * scale;
            if marked {
                let center = pen + (advance - base.cluster_spacing(unit)) * 0.5;
                draw(if mode == WritingMode::SidewaysLr { end - center } else { start + center });
            }
            pen += advance;
        }
    }
    bounds
}

/// Emits `t`'s glyphs in `color` with `decoration`, moved by `offset`, and returns the physical
/// em box they cover. An upright unit's decorations go out as a turned decoration-only run along
/// its cell: underline and overline beneath the glyphs, line-through over them. A run whose
/// neighbour draws their shared ligature (an empty `shaping_text`) emits nothing: the drawing run
/// carries the glyphs and the decorations over both. The run's text and font go into `texts`.
pub(crate) fn emit_glyph_run(tree: &PaintableTree, t: &TextFragment, offset: Point, color: Color, decoration: TextDecoration,
    texts: &mut DisplayList, out: &mut Vec<DisplayItem>) -> Rect {
    let p = placement(tree, t, offset);
    if t.shaping_text.as_deref() == Some("") {
        return p.bounds;
    }
    let font = tree.fragment_font(t);
    let column = (p.transform.is_none() || t.combined) && t.projected_mode.is_some() && (decoration.underline || decoration.overline || decoration.line_through);
    let cell = Rect::new(t.rect.x + offset.x, t.rect.y + offset.y, t.rect.width, t.rect.height);
    // A decoration-only run is a transparent space over its whole cell, inked in the
    // decoration colour (the glyph colour when the decoration has none).
    let ink = TextDecoration { color: if decoration.color.a == 0 { color } else { decoration.color }, ..decoration };
    let along = |texts: &mut DisplayList, d: TextDecoration| decoration_run(texts, Point::ZERO, cell.height, font, Color::TRANSPARENT, d);
    if column && (decoration.underline || decoration.overline) {
        wrap(Some(turned(column_turn(t), cell)), along(texts, TextDecoration { line_through: false, ..ink }), out);
    }
    let own = if column { TextDecoration { underline: false, overline: false, line_through: false, ..decoration } } else { decoration };
    let run = texts.text_run(p.pos, p.max_width, shaped(t), font, color, own);
    wrap(p.transform, run, out);
    if column && decoration.line_through {
        wrap(Some(turned(column_turn(t), cell)), along(texts, TextDecoration { underline: false, overline: false, ..ink }), out);
    }
    p.bounds
}

/// The writing mode line `items` of block `block` were projected into: their text's, or the
/// block's own vertical mode for a line without text; `None` for a horizontal line.
pub(crate) fn line_mode(tree: &PaintableTree, block: usize, items: &[LineItem]) -> Option<WritingMode> {
    items.iter().find_map(|it| match it { LineItem::Text(t) => Some(t.projected_mode), _ => None }).unwrap_or_else(|| {
        let mode = tree.nodes[block].style.inherited.writing_mode();
        (mode != WritingMode::HorizontalTb).then_some(mode)
    })
}

/// Where the rectangle `r` starts across `t`'s line `line`, in the line's own terms: its physical
/// top on a horizontal line; in a column its over edge's distance from the line-over edge.
pub(crate) fn across(t: &TextFragment, line: Rect, r: Rect) -> f32 {
    match t.projected_mode {
        None | Some(WritingMode::HorizontalTb) => r.y,
        Some(WritingMode::SidewaysLr) => r.x - line.x,
        Some(_) => line.right() - r.right(),
    }
}

/// The extent of `r` along `t`'s line: physical x on a horizontal line, y in a column.
pub(crate) fn along(t: &TextFragment, r: Rect) -> (f32, f32) {
    if t.projected_mode.is_some() { (r.y, r.bottom()) } else { (r.x, r.right()) }
}

/// Emits a decoration-only run of `font` along `t`'s inline extent on line `line`, its em box
/// starting `top` across the line (see [`across`]). The head of a split lam-alef decorates the
/// pair's joint extent, as it draws it.
pub(crate) fn emit_line_decoration(t: &TextFragment, line: Rect, top: f32, font: &FontSpec, decoration: TextDecoration,
    span: Option<(f32, f32)>, texts: &mut DisplayList, out: &mut Vec<DisplayItem>) {
    let color = Color::TRANSPARENT;
    let (offset, advance) = if let Some((lo, hi)) = span {
        if hi <= lo { return; }
        let shift = if t.projected_mode == Some(WritingMode::SidewaysLr) { t.rect.bottom() - hi } else { lo - along(t, t.rect).0 };
        (shift, hi - lo)
    } else if t.shaping_advance > 0.0 { (t.shaping_offset, t.shaping_advance) } else { (0.0, 0.0) };
    match t.projected_mode {
        None | Some(WritingMode::HorizontalTb) => {
            let width = if advance > 0.0 { advance } else { t.rect.width };
            out.push(decoration_run(texts, Point::new(t.rect.x + offset, top), width, font, color, decoration));
        }
        Some(mode) => {
            let length = if advance > 0.0 { advance } else { t.rect.height };
            let edge = if column_turn(t) == GlyphOrientation::Counterclockwise { line.x + top } else { line.right() - top };
            // The joint extent runs up from the cell's bottom in sideways-lr, down from its top otherwise.
            let (from_bottom, from_top) = if mode == WritingMode::SidewaysLr { (offset, 0.0) } else { (0.0, offset) };
            let m = if column_turn(t) == GlyphOrientation::Counterclockwise {
                [0.0, -1.0, 1.0, 0.0, edge, t.rect.bottom() - from_bottom]
            } else {
                [0.0, 1.0, -1.0, 0.0, edge, t.rect.y + from_top]
            };
            wrap(Some(m), decoration_run(texts, Point::ZERO, length, font, color, decoration), out);
        }
    }
}
