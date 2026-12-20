#![forbid(unsafe_code)]
//! Text runs and their shadows (CSS Text Decoration 3 §4).
//!
//! A shadow is a copy of the run, moved by its offset. The copies of one element's text in one
//! block go out together, under all of that text: last shadow first, so the first is on top. A
//! shadow without blur is a plain `TextRun`; a blurred one puts its copies in one `PushFilter`,
//! so an element costs one layer per blurred shadow in each block, however many lines and
//! fragments its text has there. A paragraph of twenty lines takes one layer, not twenty.

use crate::effects::filter_bounds;
use crate::painter::visible;
use crate::text_orient::{across, along, emit_emphasis, emit_glyph_run, emit_line_decoration};
use crate::AhemTextMeasurer;
use makepad_web_css::{Display, Float, Position, TextShadow, WritingMode};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintContent, PaintableTree, TextFragment};
use makepad_web_types::{Color, DisplayItem, DisplayList, FilterOp, FontSpec, Point, Rect, TextDecoration, TextMeasurer};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

fn text_fill_color(style: &makepad_web_css::ComputedStyle) -> Option<Color> {
    let value = style.inherited.ext.as_deref()?.extra(makepad_web_css::PropId::WebkitTextFillColor)?;
    if value == "currentcolor" { return None; }
    makepad_web_css::parse_color_str(value)
}

/// The glyphs of `t` in `color` with `decoration`, oriented as layout projected them.
fn run_with_color(tree: &PaintableTree, t: &TextFragment, color: Color, decoration: TextDecoration, texts: &mut DisplayList,
    out: &mut Vec<DisplayItem>) {
    emit_glyph_run(tree, t, Point::ZERO, color, decoration, texts, out);
}

fn blocks_decoration_propagation(node: &makepad_web_layout::PaintNode) -> bool {
    let bs = &node.style.box_style;
    matches!(bs.position, Position::Absolute | Position::Fixed)
        || bs.float != Float::None
        || matches!(bs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable)
}

/// Emits an opaque black text + decoration run for `background-clip: text` masks: what text
/// item `item` of `line` inks, its line's split ligatures resolved in `ink`.
pub(crate) fn emit_mask_run(tree: &PaintableTree, block: usize, line: usize, item: usize, ink: &LineInk, insets: &mut InsetIndex, texts: &mut DisplayList,
    out: &mut Vec<DisplayItem>) -> Rect {
    let LineItem::Text(t) = &tree.nodes[block].lines[line].items[item] else { return Rect::ZERO };
    let mut bounds = crate::text_orient::padded_bounds(tree, t, tree.fragment_font(t).size_px * 0.5);
    if let Some(t) = ink.inked(t, item) {
        let span = insets.span(tree, block, line, item, &t);
        if let Some((lo, hi)) = span.filter(|(lo, hi)| hi > lo) {
            let mut extent = t.rect;
            if t.projected_mode.is_some_and(|mode| mode.is_vertical()) {
                extent.y = lo;
                extent.height = hi - lo;
            } else {
                extent.x = lo;
                extent.width = hi - lo;
            }
            bounds = crate::mask::union(bounds, extent);
        }
        emit_decorated_run_inner(tree, (block, line), &t, true, span, texts, out);
        if let Some(marks) = emit_emphasis(tree, &t, Point::ZERO, Some(Color::BLACK), texts, out) {
            return crate::mask::union(bounds, marks);
        }
    }
    bounds
}

/// What each text item of one line inks. A lam-alef drawn as one glyph across runs has a head
/// that draws the pair and continuations with an empty `shaping_text`. While they all paint
/// alike that stands; once they differ (a paint-only change such as `:hover` recolouring one
/// span, or giving it a background, reaches paint without new shaping), each run inks only its
/// own letters in its own rect, in its own colour and decorations, with a ZWJ on each side its
/// letters still join: the separate joined forms fresh shaping gives runs that paint
/// differently. One pass over the line resolves every group once: O(items).
#[derive(Default)]
pub(crate) struct LineInk(HashMap<usize, Option<TextFragment>>);

impl LineInk {
    pub(crate) fn new(tree: &PaintableTree, items: &[LineItem]) -> Self {
        let mut out = HashMap::new();
        let mut backdrops = HashMap::new();
        for (i, it) in items.iter().enumerate() {
            let LineItem::Text(t) = it else { continue };
            if t.shaping_text.as_deref() == Some("") {
                // A continuation no split group claimed: its head draws it.
                out.entry(i).or_insert(None);
                continue;
            }
            if t.shaping_advance <= 0.0 {
                continue;
            }
            // A head's continuations follow it in item order, past inline box edges; the scan
            // stops at the next head, so every item is visited by one group at most.
            let mut members = vec![i];
            for (m, it) in items.iter().enumerate().skip(i + 1) {
                match it {
                    LineItem::Text(c) if c.shaping_text.as_deref() == Some("") => members.push(m),
                    LineItem::InlineBox { .. } => {}
                    _ => break,
                }
            }
            if let Some(pieces) = split_pieces(tree, items, members, &mut backdrops) {
                out.extend(pieces.into_iter().map(|(m, piece)| (m, Some(piece))));
            }
        }
        Self(out)
    }

    /// What text item `item` (`t`) inks: `None` for a continuation whose head draws it.
    pub(crate) fn inked<'t>(&self, t: &'t TextFragment, item: usize) -> Option<Cow<'t, TextFragment>> {
        match self.0.get(&item) {
            None => Some(Cow::Borrowed(t)),
            Some(piece) => piece.clone().map(Cow::Owned),
        }
    }
}

/// Whether text `t` needs its line's split ligatures resolved: a group head or continuation.
pub(crate) fn in_ligature_group(t: &TextFragment) -> bool {
    t.shaping_advance > 0.0 || t.shaping_text.as_deref() == Some("")
}

/// The innermost inline box around node `owner`, itself included, whose background paints: a
/// background between a group's runs paints over what its head drew for the later ones. `None`
/// past an inline formatting context's edge. `memo` keeps the answer for every box a walk
/// passes, so the runs of one line under `d` shared ancestors walk them once: O(runs + d).
fn backdrop(tree: &PaintableTree, memo: &mut HashMap<usize, Option<Option<LayoutNodeId>>>, owner: usize) -> Option<Option<LayoutNodeId>> {
    let mut path = Vec::new();
    let mut at = owner;
    let found = loop {
        if let Some(&known) = memo.get(&at) {
            break known;
        }
        if path.len() >= tree.nodes.len() {
            break None;
        }
        path.push(at);
        #[cfg(test)]
        tests::BACKDROP_STEPS.with(|s| s.set(s.get() + 1));
        let n = &tree.nodes[at];
        if n.content != PaintContent::Inline {
            break None;
        }
        let bs = &n.style.box_style;
        if bs.paint.background_color.a > 0 || bs.has_background_image() {
            break Some(n.id);
        }
        match n.inline_parent_id.and_then(|id| tree.index_of(id)).filter(|&p| p != at) {
            Some(p) => at = p,
            None => break None,
        }
    };
    for x in path {
        memo.insert(x, found);
    }
    found
}

/// Each run of the split ligature group `members` (head first, then its continuations), as it
/// inks on its own, when the group's runs no longer paint alike; `None` while they do, or when
/// the head's shaping text does not spell its runs' letters.
fn split_pieces(tree: &PaintableTree, items: &[LineItem], mut members: Vec<usize>,
    backdrops: &mut HashMap<usize, Option<Option<LayoutNodeId>>>) -> Option<Vec<(usize, TextFragment)>> {
    const ZWJ: char = '\u{200D}';
    let text = |i: usize| match &items[i] { LineItem::Text(t) => Some(t), _ => None };
    let head = text(members[0])?;
    let mut paint = |t: &TextFragment| {
        let style = &tree.nodes[t.owner].style;
        (text_fill_color(style).unwrap_or(t.color), t.decoration, visible(style), backdrop(tree, backdrops, t.owner))
    };
    let head_paint = paint(head);
    if members.iter().filter_map(|&m| text(m)).all(|t| paint(t) == head_paint) {
        return None;
    }
    // The runs in their inline direction's visual order; a cursive group reads right to left.
    let start = |t: &TextFragment| match t.projected_mode {
        Some(WritingMode::SidewaysLr) => -t.rect.bottom(),
        _ => along(t, t.rect).0,
    };
    members.sort_by(|&a, &b| text(a).map(start).partial_cmp(&text(b).map(start)).unwrap_or(std::cmp::Ordering::Equal));
    let shaping = head.shaping_text.as_deref().unwrap_or(&head.text);
    let total: usize = members.iter().filter_map(|&m| text(m)).map(|t| t.text.len()).sum();
    let lead = if shaping.starts_with(ZWJ) && shaping.len() > total { ZWJ.len_utf8() } else { 0 };
    match shaping.len().checked_sub(lead + total)? {
        0 => {}
        n if n == ZWJ.len_utf8() && shaping.ends_with(ZWJ) => {}
        _ => return None,
    }
    let same_letters = |a: &str, b: &str| {
        let (mut a, mut b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        a.sort_unstable();
        b.sort_unstable();
        a == b
    };
    let spell = |order: &mut dyn Iterator<Item = usize>| {
        let mut at = lead;
        order.map(|m| {
            let t = text(m)?;
            let range = at..at + t.text.len();
            at = range.end;
            shaping.get(range.clone()).filter(|s| same_letters(s, &t.text)).map(|_| (m, range))
        }).collect::<Option<Vec<_>>>()
    };
    let ranges = spell(&mut members.iter().rev().copied()).or_else(|| spell(&mut members.iter().copied()))?;
    let mut joins = Vec::new();
    TextFragment::visit_arabic_joins(shaping, |at, c, before, after| {
        if !TextFragment::joins_transparently(c) {
            joins.push((at, before, after));
        }
    });
    Some(ranges.into_iter().filter_map(|(m, range)| {
        let t = text(m)?;
        let own: Vec<_> = joins.iter().filter(|j| range.contains(&j.0)).collect();
        let (before, after) = (own.first().is_some_and(|j| j.1), own.last().is_some_and(|j| j.2));
        let mut piece = String::with_capacity(range.len() + 6);
        if before { piece.push(ZWJ); }
        piece.push_str(&shaping[range]);
        if after { piece.push(ZWJ); }
        let shaping_text = (piece != t.text).then(|| Arc::from(piece));
        Some((m, TextFragment { shaping_text, shaping_offset: 0.0, shaping_advance: 0.0, ..t.clone() }))
    }).collect())
}

fn decoration_parent(tree: &PaintableTree, at: usize) -> Option<usize> {
    let node = &tree.nodes[at];
    node.inline_parent_id.and_then(|id| tree.index_of(id)).filter(|&p| p != at).or(node.parent)
}

/// The box originating the decoration. Inset does not inherit through a span.
fn inset_origin(tree: &PaintableTree, mut at: usize) -> Option<usize> {
    loop {
        let n = &tree.nodes[at];
        if !n.style.box_style.paint.text_decoration_line.is_none() {
            n.style.box_style.ext.as_ref()?.extra(makepad_web_css::PropId::TextDecorationInset)?;
            return Some(n.id.and_then(|id| tree.index_of(id)).unwrap_or(at));
        }
        if blocks_decoration_propagation(n) { return None; }
        at = decoration_parent(tree, at)?;
    }
}

type InsetSpans = HashMap<(usize, usize), (f32, f32)>;

#[derive(Default)]
pub(crate) struct InsetIndex {
    insets: HashMap<usize, InsetSpans>,
    content: HashMap<(usize, usize), (usize, usize)>,
}

fn skip_spaces(style: &makepad_web_css::ComputedStyle) -> &str {
    use makepad_web_css::PropId;
    if let Some(ext) = style.inherited.ext.as_deref() {
        if let Some(value) = ext.extra(PropId::TextDecorationSkipSpaces) {
            return value;
        }
        if let Some(legacy) = ext.extra(PropId::TextDecorationSkip) {
            let mut start = false;
            let mut end = false;
            for word in legacy.split_ascii_whitespace() {
                match word {
                    "none" => return "none",
                    "spaces" => return "all",
                    "leading-spaces" => start = true,
                    "trailing-spaces" => end = true,
                    _ => {}
                }
            }
            if start != end { return if start { "start" } else { "end" }; }
        }
    }
    "start end"
}

/// CSS Text Decoration 4 §2.6. Underline gaps in physical line order.
/// A fragment owns the used advance. As with emphasis marks, fallback metrics
/// divide it between clusters when the drawing font's outlines are unavailable.
fn underline_gaps(tree: &PaintableTree, t: &TextFragment, d: TextDecoration, color: Color, dy: f32, line_em: f32) -> Vec<(f32, f32)> {
    use crate::text_orient::{orientation, upright_in_mixed, GlyphOrientation};
    let mut gaps = Vec::new();
    if !d.underline || t.shaping_text.is_some() || t.combined { return gaps; }
    let style = &tree.nodes[t.owner].style.inherited;
    let skip = style.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::TextDecorationSkipInk));
    if skip == Some("none") { return gaps; }
    let font = tree.fragment_font(t);
    let em = font.size_px;
    let ahem = crate::is_ahem_font(font);
    // Opaque rectangular glyphs already cover the exact intersection.
    if em <= 0.0 || (ahem && color.a == 255) { return gaps; }
    // A propagated line stays on the decorating ancestor's baseline.
    let y = (dy + d.underline_offset.map_or(0.9 * line_em, |v| 0.8 * line_em + v)) / em;
    let bottom = y + d.thickness.map_or(line_em / 12., f32::round).max(1.) / em;
    if y >= 1.0 || bottom <= 0.0 { return gaps; }
    let upright = orientation(tree, t) == GlyphOrientation::Upright;
    let all = skip == Some("all");
    let descender = |ch| matches!(ch, 'g' | 'j' | 'p' | 'q' | 'y');
    if !all && !upright && !ahem && y >= 0.8 && !t.text.contains(descender) { return gaps; }
    let (start, end) = along(t, t.rect);
    let width = AhemTextMeasurer.measure_width(font, &t.text);
    if width <= 0.0 { return gaps; }
    let scale = (end - start) / width;
    let reverse = t.projected_mode == Some(WritingMode::SidewaysLr);
    let mut pen = if reverse { end } else { start };
    for cluster in makepad_web_types::spacing_clusters(&t.text) {
        let advance = AhemTextMeasurer.measure_width(font, cluster) * scale;
        if reverse { pen -= advance; }
        let x = pen;
        if !reverse { pen += advance; }
        let Some(ch) = cluster.chars().next() else { continue };
        let ideographic = !ch.is_ascii() && upright_in_mixed(ch);
        if ch.is_whitespace() || (!all && ideographic) { continue; }
        let r = if ahem {
            let shape = crate::AhemGlyphShape::compose(ch, &cluster[ch.len_utf8()..]).unwrap_or_else(|| crate::ahem_glyph_shape(ch));
            let Some(r) = shape.bounds() else { continue };
            r
        } else {
            Rect::new(0., 0.1, 1., if descender(ch) || ideographic { 0.9 } else { 0.7 })
        };
        let (lo, hi, a, b) = if upright { (r.y, r.bottom(), 1. - r.right(), 1. - r.x) } else { (r.x, r.right(), r.y, r.bottom()) };
        if y >= b || bottom <= a { continue; }
        let ink = advance - font.cluster_spacing(cluster) * scale;
        if ink <= 0.0 { continue; }
        gaps.push(if reverse {
            (x + advance - hi * ink, x + advance - lo * ink)
        } else {
            (x + lo * ink, x + hi * ink)
        });
    }
    if reverse { gaps.reverse(); }
    gaps
}

/// Map the two line sides to the turned glyph coordinate system.
fn underline_on_over_side(t: &TextFragment, style: &makepad_web_css::InheritedStyle) -> bool {
    use makepad_web_css::PropId;
    // Physical sides apply only in vertical typographic mode.
    let Some(WritingMode::VerticalRl | WritingMode::VerticalLr) = t.projected_mode else { return false };
    let extra = |id| style.ext.as_deref().and_then(|e| e.extra(id));
    if extra(PropId::TextOrientation) == Some("sideways") { return false; }
    match extra(PropId::TextUnderlinePosition).and_then(|s| s.split_ascii_whitespace().last()) {
        Some("right") => true,
        Some("left") => false,
        _ => style.lang().and_then(|s| s.split('-').next())
            .is_some_and(|lang| ["ja", "ko", "mn"].iter().any(|s| lang.eq_ignore_ascii_case(s))),
    }
}

impl InsetIndex {
    fn span(&mut self, tree: &PaintableTree, block: usize, line: usize, item: usize, t: &TextFragment) -> Option<(f32, f32)> {
        let d = t.decoration;
        if !(d.underline || d.overline || d.line_through) { return None; }
        let inset = if let Some(spans) = self.insets.get(&block) {
            spans.get(&(line, item)).copied()
        } else if inset_origin(tree, t.owner).is_some() {
            self.insets.entry(block).or_insert_with(|| inset_spans(tree, block)).get(&(line, item)).copied()
        } else { None };
        let skip = skip_spaces(&tree.nodes[t.owner].style);
        let text = t.text.as_str();
        let font = tree.fragment_font(t);
        if skip == "none" || !(text.starts_with(char::is_whitespace) || text.ends_with(char::is_whitespace)
            || skip == "all" && (font.letter_spacing > 0.0 || text.contains(char::is_whitespace))) {
            return inset;
        }
        // Inline box boundaries do not end a stretch of preserved space.
        // Discover the two non-space endpoints at most once per decorated line.
        let (first, last) = *self.content.entry((block, line)).or_insert_with(|| {
            let items = &tree.nodes[block].lines[line].items;
            let ink = |it: &LineItem| match it {
                LineItem::Text(run) => !run.text.trim().is_empty(),
                LineItem::InlineBox { .. } => false,
                LineItem::Atomic { .. } => true,
            };
            (items.iter().position(ink).unwrap_or(items.len()), items.iter().rposition(ink).unwrap_or(0))
        });
        let owner = &tree.nodes[block].style.inherited;
        let rev = owner.writing_mode().is_inline_reversed(owner.direction);
        let (left, right) = if rev { ("end", "start") } else { ("start", "end") };
        let trim_left = skip == "all" || item <= first && skip != right;
        let trim_right = skip == "all" || item >= last && skip != left;
        if !trim_left && !trim_right { return inset; }
        if text.trim().is_empty() { return Some((0.0, 0.0)); }
        let (start, end) = along(t, t.rect);
        let (mut lo, mut hi) = inset.unwrap_or((start, end));
        if trim_left && text.starts_with(char::is_whitespace) {
            let prefix = &text[..text.len() - text.trim_start().len()];
            lo = lo.max(start + AhemTextMeasurer.measure_width(font, prefix));
        }
        if trim_right && text.ends_with(char::is_whitespace) {
            let suffix = &text[text.trim_end().len()..];
            hi = hi.min(end - AhemTextMeasurer.measure_width(font, suffix));
        }
        if skip == "all" && item == last {
            hi -= font.letter_spacing.max(0.0);
        }
        Some((lo, hi))
    }
}

/// Stitch the painted intervals in line order. In slice mode trims may
/// consume whole lines; only the outer endpoints can extend past the ink.
/// Keep each fragment's own origin so bidi and font splits introduce no seams.
fn inset_spans(tree: &PaintableTree, block: usize) -> InsetSpans {
    struct Piece {
        line: usize,
        start: f32,
        end: f32,
        runs: Vec<(usize, f32, f32)>,
    }
    let mut groups: HashMap<usize, Vec<Piece>> = HashMap::new();
    let mut boxes = HashMap::new();
    for (line, row) in tree.nodes[block].lines.iter().enumerate() {
        for (item, it) in row.items.iter().enumerate() {
            if let LineItem::InlineBox { node, rect } = it {
                let origin = tree.nodes[*node].id.and_then(|id| tree.index_of(id)).unwrap_or(*node);
                boxes.insert((origin, line), *rect);
            }
            let LineItem::Text(t) = it else { continue };
            let Some(origin) = inset_origin(tree, t.owner) else { continue };
            let (start, end) = along(t, t.rect);
            if end <= start { continue; }
            let pieces = groups.entry(origin).or_default();
            if pieces.last().is_none_or(|p| p.line != line) {
                pieces.push(Piece { line, start, end, runs: Vec::new() });
            }
            let piece = pieces.last_mut().unwrap();
            piece.start = piece.start.min(start);
            piece.end = piece.end.max(end);
            piece.runs.push((item, start, end));
        }
    }
    let mut spans = InsetSpans::new();
    for (origin, pieces) in groups {
        let style = &tree.nodes[origin].style;
        let Some(pair) = style.text_decoration_inset() else { continue };
        let mode = style.inherited.writing_mode();
        let reverse = mode.is_inline_reversed(style.inherited.direction);
        let clone = style.box_style.clones_decorations();
        let zoom = style.inherited.effective_zoom() as f32;
        let basis = |p: &Piece| boxes.get(&(origin, p.line)).map_or(p.end - p.start,
            |rect| if mode.is_vertical() { rect.height } else { rect.width });
        let whole: f32 = pieces.iter().map(basis).sum();
        let total: f32 = pieces.iter().map(|p| p.end - p.start).sum();
        let mut prefix = 0.0f32;
        for (i, p) in pieces.iter().enumerate() {
            let length = p.end - p.start;
            let unit = if clone { basis(p) } else { whole };
            let inset = |side: usize| pair[side].resolve(unit / zoom) * zoom;
            let mut start = inset(0);
            let mut end = inset(1);
            if !clone {
                if i > 0 { start = (start - prefix).max(0.); }
                if i + 1 < pieces.len() { end = (end - (total - prefix - length)).max(0.); }
            }
            prefix += length;
            if reverse { std::mem::swap(&mut start, &mut end); }
            for &(item, x, y) in &p.runs {
                let lo = if x == p.start { p.start + start } else { x.max(p.start + start) };
                let hi = if y == p.end { p.end - end } else { y.min(p.end - end) };
                spans.insert((p.line, item), (lo, hi));
            }
        }
    }
    spans
}

fn highlight_color(style: &makepad_web_css::ComputedStyle, color: Color) -> Color {
    Color { a: (f32::from(color.a) * style.box_style.fx.opacity).round() as u8, ..color }
}

/// Paint the highlight layers back to front. Clip copies of the original glyph
/// commands to the intervals where their foreground changes. This preserves the
/// shaped run, including ligatures, and shares its display-list text storage.
fn highlighted_run(tree: &PaintableTree, key @ (block, line, _): (usize, usize, usize), t: &TextFragment,
    span: Option<(f32, f32)>, texts: &mut DisplayList, out: &mut Vec<DisplayItem>) {
    use makepad_web_types::BorderRadii;
    let ranges = tree.highlights(key);
    if ranges.is_empty() {
        return emit_decorated_run(tree, block, line, t, span, texts, out);
    }
    let line_rect = tree.nodes[block].lines[line].rect;
    let slice = |rect: Rect, lo, hi| if t.projected_mode.is_some() {
        Rect::new(rect.x, lo, rect.width, hi - lo)
    } else {
        Rect::new(lo, rect.y, hi - lo, rect.height)
    };
    let font = tree.fragment_font(t);
    let bounds = crate::text_orient::padded_bounds(tree, t, font.size_px);
    let mut events = Vec::new();
    for (i, range) in ranges.iter().enumerate() {
        let style = &range.style;
        let bs = &style.box_style;
        let paint = &bs.paint;
        let color = highlight_color(style, paint.background_color);
        if color.a != 0 {
            out.push(DisplayItem::FillRect { rect: slice(line_rect, range.start, range.end), color, radii: BorderRadii::ZERO });
        }
        if !bs.inherits_color || text_fill_color(style).is_some() {
            events.push((range.start, i, true));
            events.push((range.end, i, false));
        }
    }
    for range in ranges {
        let style = &range.style;
        let paint = &style.box_style.paint;
        let d = paint.text_decoration_line;
        if !style.inherited.text_shadow.is_empty() {
            out.push(DisplayItem::PushClip { rect: slice(bounds, range.start, range.end), radii: BorderRadii::ZERO });
            shadows(tree, &style.inherited.text_shadow, &[Cow::Borrowed(t)], texts, out);
            out.push(DisplayItem::PopClip);
        }
        if !d.is_none() {
            let color = highlight_color(style, paint.text_decoration_color.unwrap_or(style.inherited.color));
            let decoration = TextDecoration {
                underline: d.underline, overline: d.overline, line_through: d.line_through,
                color, style: paint.text_decoration_style,
                thickness: paint.text_decoration_thickness.as_ref().map(|v| v.resolve(font.size_px)),
                underline_offset: paint.text_underline_offset,
            };
            emit_line_decoration(t, line_rect, across(t, line_rect, t.rect), font, decoration,
                Some((range.start, range.end)), texts, out);
        }
    }
    if events.is_empty() { return emit_decorated_run(tree, block, line, t, span, texts, out); }
    let mut normal = Vec::new();
    emit_decorated_run(tree, block, line, t, span, texts, &mut normal);
    let mut active = std::collections::BTreeSet::<usize>::new();
    events.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let (mut lo, end) = along(t, t.rect);
    for (hi, index, entering) in events.into_iter().chain([(end, 0, false)]) {
        if hi > lo {
            out.push(DisplayItem::PushClip { rect: slice(bounds, lo, hi), radii: BorderRadii::ZERO });
            let foreground = active.last().map(|&i| {
                let style = &ranges[i].style;
                highlight_color(style, text_fill_color(style).unwrap_or(style.inherited.color))
            });
            out.extend(normal.iter().cloned().map(|mut item| {
                if let (Some(ink), DisplayItem::TextRun { color, .. }) = (foreground, &mut item) {
                    if *color != Color::TRANSPARENT { *color = ink; }
                }
                item
            }));
            out.push(DisplayItem::PopClip);
        }
        if entering { active.insert(index); } else { active.remove(&index); }
        lo = hi;
    }
}

/// Resolves ancestor-propagated text decorations (CSS 2.1 §16.3.1 / Text Decoration 3 §3.1)
/// onto each decorating ancestor's baseline and font metrics so descendant `vertical-align`
/// and `font-size` changes do not shift or break the ancestor's decoration line. In a projected
/// column they resolve in the line's logical terms, from the baseline layout saved before
/// projection (the column's `LineBox::baseline` is its physical bottom), then turn onto it.
fn emit_decorated_run(tree: &PaintableTree, block: usize, line: usize, t: &TextFragment, span: Option<(f32, f32)>, texts: &mut DisplayList, out: &mut Vec<DisplayItem>) {
    emit_decorated_run_inner(tree, (block, line), t, false, span, texts, out);
    emit_emphasis(tree, t, Point::ZERO, None, texts, out);
}

fn emit_decorated_run_inner(
    tree: &PaintableTree,
    (block, line): (usize, usize),
    t: &TextFragment,
    mask: bool,
    span: Option<(f32, f32)>,
    texts: &mut DisplayList,
    out: &mut Vec<DisplayItem>,
) {
    let owner = &tree.nodes[t.owner].style;
    // The empty half of a split lam-alef inks nothing, decorations included: its head draws the
    // ligature, and its own and its ancestors' decorations, over both halves.
    if t.shaping_text.as_deref() == Some("") {
        return;
    }
    let fill = text_fill_color(owner);
    let mut color = fill.unwrap_or(t.color);
    let mut d = t.decoration;
    // A block ellipsis has no source text node and takes the clamp container's style.
    if line == 0 && t.node.is_some() {
        if let Some((parent, fl)) = crate::painter::first_line_styles(tree, block) {
            if fill.is_none() && owner.inherited.color == parent.inherited.color
                && (t.color == parent.inherited.color || t.color == fl.inherited.color)
            {
                color = text_fill_color(fl).unwrap_or(fl.inherited.color);
            }
            let line = fl.box_style.paint.text_decoration_line;
            if !line.is_none() {
                d.underline |= line.underline;
                d.overline |= line.overline;
                d.line_through |= line.line_through;
                d.color = fl.box_style.paint.text_decoration_color.unwrap_or(fl.inherited.color);
                d.style = fl.box_style.paint.text_decoration_style;
            }
        }
    }
    if mask {
        color = Color::BLACK;
        if d.underline || d.overline || d.line_through { d.color = Color::BLACK; }
    }
    let (start, end) = along(t, t.rect);
    if !(d.underline || d.overline || d.line_through) || end <= start {
        run_with_color(tree, t, color, d, texts, out);
        return;
    }
    let line_rect = tree.nodes[block].lines[line].rect;
    // Keep glyph shaping continuous even when the decoration skips internal spaces.
    let mut intervals = Vec::new();
    if let Some((lo, hi)) = span {
        if hi > lo && skip_spaces(owner) == "all" && t.text.trim().contains(char::is_whitespace) {
            let font = tree.fragment_font(t);
            let mut pen = start;
            let mut rest = t.text.as_str();
            while !rest.is_empty() {
                let word = rest.trim_start();
                pen += AhemTextMeasurer.measure_width(font, &rest[..rest.len() - word.len()]);
                let len = word.find(char::is_whitespace).unwrap_or(word.len());
                let x = pen;
                pen += AhemTextMeasurer.measure_width(font, &word[..len]);
                if len > 0 {
                    let end = if len == word.len() { hi } else { hi.min(pen - font.letter_spacing) };
                    intervals.push((lo.max(x), end));
                }
                rest = &word[len..];
            }
        }
    }
    let draw_lines = |top, font: &FontSpec, d, texts: &mut DisplayList, out: &mut Vec<DisplayItem>| {
        if intervals.is_empty() {
            emit_line_decoration(t, line_rect, top, font, d, span, texts, out);
        } else {
            for &interval in &intervals {
                emit_line_decoration(t, line_rect, top, font, d, Some(interval), texts, out);
            }
        }
    };
    let own_top = across(t, line_rect, t.rect);
    // Emit lines that need distinct geometry, leaving the rest on the run.
    let split_lines = |top: f32, font: &FontSpec, mut d: TextDecoration, texts: &mut DisplayList, out: &mut Vec<DisplayItem>| {
        let flip = (d.underline || d.overline) && underline_on_over_side(t, &owner.inherited);
        // The overline's inner edge stays fixed when its thickness grows.
        let grow = d.thickness.map_or(0., |v| v.round().max(1.) - (font.size_px / 12.).max(1.));
        if (flip && d.underline) || (!flip && d.overline && grow != 0.) {
            let over = TextDecoration { underline: false, overline: true, line_through: false, ..d };
            let offset = if flip { d.underline_offset.unwrap_or(0.) } else { 0. };
            draw_lines(top - offset - grow, font, over, texts, out);
        }
        if flip {
            d.underline = d.overline;
            d.overline = false;
            d.underline_offset = None;
        } else if grow != 0. {
            d.overline = false;
        }
        let gaps = underline_gaps(tree, t, d, color, top - own_top, font.size_px);
        if !gaps.is_empty() {
            let under = TextDecoration { overline: false, line_through: false, ..d };
            let mut rest = gaps.as_slice();
            let mut paint = |(mut x, end): (f32, f32)| {
                let mut emit = |lo, hi| emit_line_decoration(t, line_rect, top, font, under, Some((lo, hi)), texts, out);
                while let Some(&(lo, hi)) = rest.first() {
                    if lo >= end { break; }
                    emit(x, lo);
                    x = x.max(hi);
                    if hi > end { break; }
                    rest = &rest[1..];
                }
                emit(x, end);
            };
            if intervals.is_empty() { paint(span.unwrap_or((start, end))); }
            else { intervals.iter().copied().for_each(paint); }
            d.underline = false;
        }
        d
    };
    let draw_own = |d: TextDecoration, texts: &mut DisplayList, out: &mut Vec<DisplayItem>| {
        let font = tree.fragment_font(t);
        let d = split_lines(own_top, font, d, texts, out);
        let Some((lo, hi)) = span else { return run_with_color(tree, t, color, d, texts, out) };
        if hi > lo && (d.underline || d.overline) {
            draw_lines(own_top, font, TextDecoration { line_through: false, ..d }, texts, out);
        }
        run_with_color(tree, t, color, TextDecoration::default(), texts, out);
        if hi > lo && d.line_through {
            draw_lines(own_top, font, TextDecoration { underline: false, overline: false, ..d }, texts, out);
        }
    };
    let own = tree.nodes[t.owner].style.box_style.paint.text_decoration_line;
    if (!d.underline || own.underline) && (!d.overline || own.overline) && (!d.line_through || own.line_through) {
        draw_own(d, texts, out);
        return;
    }
    let mut rem_u = d.underline && !own.underline;
    let mut rem_o = d.overline && !own.overline;
    let mut rem_l = d.line_through && !own.line_through;
    let line_box = &tree.nodes[block].lines[line];
    let baseline = if t.projected_mode.is_some() { t.baseline_from_over } else { line_box.baseline };
    let mut anc_runs: Vec<(f32, FontSpec, TextDecoration)> = Vec::new();
    let mut cur = t.owner;
    while (rem_u || rem_o || rem_l) && !blocks_decoration_propagation(&tree.nodes[cur]) {
        let parent = if span.is_some() { decoration_parent(tree, cur) } else { tree.nodes[cur].parent };
        let Some(p) = parent else { break };
        cur = p;
        let node = &tree.nodes[cur];
        let bs = &node.style.box_style;
        let ln = bs.paint.text_decoration_line;
        let u = rem_u && ln.underline;
        let o = rem_o && ln.overline;
        let l = rem_l && ln.line_through;
        if u || o || l {
            let font = FontSpec {
                size_px: node.style.inherited.used_font_size(),
                families: node.style.inherited.font_family.clone(),
                ..FontSpec::default()
            };
            let ascent = AhemTextMeasurer.font_metrics(&font).ascent;
            let inline_top = line_box.items.iter().find_map(|it| match it {
                LineItem::InlineBox { node: n, rect } if *n == cur && along(t, *rect).0 <= start + 0.5 && along(t, *rect).1 >= start - 0.5 => {
                    let (b, c) = (node.border_box, node.content_box);
                    let content = Rect::new(rect.x + c.x - b.x, rect.y + c.y - b.y, rect.width - (b.width - c.width), rect.height - (b.height - c.height));
                    Some(across(t, line_box.rect, content))
                }
                _ => None,
            });
            let em_top = inline_top.unwrap_or(baseline - ascent);
            let deco = TextDecoration {
                underline: u,
                overline: o,
                line_through: l,
                color: if mask { Color::BLACK } else { bs.paint.text_decoration_color.unwrap_or(node.style.inherited.color) },
                style: bs.paint.text_decoration_style,
                thickness: bs.paint.text_decoration_thickness.as_ref().map(|th| th.resolve(font.size_px)),
                underline_offset: bs.paint.text_underline_offset,
            };
            anc_runs.push((em_top, font, deco));
            rem_u &= !u;
            rem_o &= !o;
            rem_l &= !l;
        }
    }
    let needs_split = anc_runs.iter().any(|(y, f, _)| (y - own_top).abs() > 1e-3 || (f.size_px - tree.fragment_font(t).size_px).abs() > 1e-3)
        || anc_runs.len() > 1
        || (!own.is_none() && !anc_runs.is_empty());
    if !needs_split {
        draw_own(d, texts, out);
        return;
    }
    // Paint ancestor underlines and overlines beneath the glyphs (outermost first).
    for (em_top, font, deco) in anc_runs.iter().rev() {
        if deco.underline || deco.overline {
            let d = split_lines(*em_top, font, TextDecoration { line_through: false, ..*deco }, texts, out);
            if d.underline || d.overline { draw_lines(*em_top, font, d, texts, out); }
        }
    }
    // Paint the text fragment with only its own (or unresolved) decorations.
    let mut own_deco = d;
    for (_, _, deco) in &anc_runs {
        if deco.underline { own_deco.underline = false; }
        if deco.overline { own_deco.overline = false; }
        if deco.line_through { own_deco.line_through = false; }
    }
    if mask && (own_deco.underline || own_deco.overline || own_deco.line_through) {
        own_deco.color = Color::BLACK;
    }
    draw_own(own_deco, texts, out);
    // Paint ancestor line-throughs over the glyphs.
    for (em_top, font, deco) in anc_runs.iter().rev() {
        if deco.line_through {
            draw_lines(*em_top, font, TextDecoration { underline: false, overline: false, ..*deco }, texts, out);
        }
    }
}

/// The shadows of `fragments`, which share a style. Cost: shadows × fragments items. A shadow's
/// offset is physical: it moves the glyphs' cell before they turn, and the layer holds the union
/// of the copies' physical ink.
fn shadows(tree: &PaintableTree, list: &[TextShadow], fragments: &[Cow<'_, TextFragment>], texts: &mut DisplayList, out: &mut Vec<DisplayItem>) {
    for shadow in list.iter().rev() {
        let start = out.len();
        let mut ink: Option<Rect> = None;
        for t in fragments {
            let color = shadow.color.unwrap_or(t.color);
            if color.a == 0 {
                continue;
            }
            let mut decoration = t.decoration;
            decoration.color = color;
            let offset = Point::new(shadow.x, shadow.y);
            let mut rect = emit_glyph_run(tree, t, offset, color, decoration, texts, out);
            if let Some(marks) = emit_emphasis(tree, t, offset, Some(color), texts, out) {
                rect = crate::mask::union(rect, marks);
            }
            ink = Some(ink.map_or(rect, |r| crate::mask::union(r, rect)));
        }
        if let (Some(ink), true) = (ink, shadow.blur > 0.0) {
            let ops = vec![FilterOp::Blur(shadow.blur / 2.0)];
            out.insert(start, DisplayItem::push_filter(filter_bounds(ink, &ops), ops));
            out.push(DisplayItem::PopFilter);
        }
    }
}

/// The shadowed text of `block`, by the element it belongs to, as each item inks (see
/// [`inked`]). One pass over the block's lines.
fn shadowed_text(tree: &PaintableTree, block: usize) -> HashMap<usize, Vec<Cow<'_, TextFragment>>> {
    let mut by_owner: HashMap<usize, Vec<Cow<'_, TextFragment>>> = HashMap::new();
    for l in &tree.nodes[block].lines {
        let mut ink: Option<LineInk> = None;
        for (item, it) in l.items.iter().enumerate() {
            let LineItem::Text(t) = it else { continue };
            if !t.text.is_empty() && !tree.nodes[t.owner].style.inherited.text_shadow.is_empty() {
                let inked = if in_ligature_group(t) { ink.get_or_insert_with(|| LineInk::new(tree, &l.items)).inked(t, item) } else { Some(Cow::Borrowed(t)) };
                if let Some(ink) = inked {
                    by_owner.entry(t.owner).or_default().push(ink);
                }
            }
        }
    }
    by_owner
}

/// Emits the text of one display list.
#[derive(Default)]
pub(crate) struct TextPainter<'t> {
    /// Per block with shadowed text, the fragments of each element whose shadows are still to
    /// go out. Only shadowed text enters it, once per block: O(text items of the block).
    shadowed: HashMap<usize, HashMap<usize, Vec<Cow<'t, TextFragment>>>>,
    /// Per line (block, line) with ligature groups, what each of its text items inks, resolved
    /// once for the line.
    ink: HashMap<(usize, usize), LineInk>,
    insets: InsetIndex,
}

impl<'t> TextPainter<'t> {
    /// The text fragment `item` of a line. The first fragment of an element in a block goes out
    /// after the shadows of all of that element's text in the block.
    /// The runs' text and fonts go into `texts`.
    pub(crate) fn line_text(&mut self, tree: &'t PaintableTree, (block, line, item): (usize, usize, usize), texts: &mut DisplayList,
        out: &mut Vec<DisplayItem>) {
        let LineItem::Text(t) = &tree.nodes[block].lines[line].items[item] else { return };
        let style = &tree.nodes[t.owner].style;
        if t.text.is_empty() || !visible(style) {
            return;
        }
        let list = &style.inherited.text_shadow;
        if !list.is_empty() {
            let pending = self.shadowed.entry(block).or_insert_with(|| shadowed_text(tree, block));
            if let Some(fragments) = pending.remove(&t.owner) {
                shadows(tree, list, &fragments, texts, out);
            }
        }
        let inked = if in_ligature_group(t) {
            let items = &tree.nodes[block].lines[line].items;
            self.ink.entry((block, line)).or_insert_with(|| LineInk::new(tree, items)).inked(t, item)
        } else {
            Some(Cow::Borrowed(t))
        };
        if let Some(t) = inked {
            let span = self.insets.span(tree, block, line, item, &t);
            highlighted_run(tree, (block, line, item), &t, span, texts, out);
        }
    }

    /// A list marker, which is a line of its own.
    pub(crate) fn marker(&mut self, tree: &PaintableTree, t: &TextFragment, texts: &mut DisplayList, out: &mut Vec<DisplayItem>) {
        let style = &tree.nodes[t.owner].style;
        if t.text.is_empty() || !visible(style) {
            return;
        }
        shadows(tree, &style.inherited.text_shadow, &[Cow::Borrowed(t)], texts, out);
        run_with_color(tree, t, text_fill_color(style).unwrap_or(t.color), t.decoration, texts, out);
        emit_emphasis(tree, t, Point::ZERO, None, texts, out);
    }
}

#[cfg(test)]
mod tests {
    use crate::build_display_list;
    use makepad_web_css::{BoxStyle, ComputedStyle, Display, LengthOrAuto, TextShadow};
    use makepad_web_layout::{compute_layout, LayoutInputNode};
    use makepad_web_types::{Color, DisplayItem, DisplayList, FilterOp, FixedTextMeasurer, Point, Size};
    use std::sync::Arc;

    thread_local! {
        /// Boxes [`super::backdrop`] visits on this thread.
        pub(super) static BACKDROP_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn overlapping_highlights_clip_one_shaped_run_and_preserve_paint_order() {
        use makepad_web_layout::{HighlightRange, LineItem};
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(),
            vec![LayoutInputNode::text(2, "abcd")]);
        let mut tree = compute_layout(&root, Size::new(200., 100.), &mut FixedTextMeasurer);
        let LineItem::Text(t) = &tree.nodes[0].lines[0].items[0] else { panic!() };
        let rect = t.rect;
        let key = (0, 0, 0);
        let (red, blue) = (Color::rgb(255, 0, 0), Color::rgb(0, 0, 255));
        let range = |start: f32, end: f32, priority, order, color| {
            let mut style = ComputedStyle::default();
            style.box_style.inherits_color = false;
            Arc::make_mut(&mut style.inherited).color = color;
            let paint = style.box_style.paint_mut();
            paint.background_color = Color { a: 128, ..color };
            paint.text_decoration_line.underline = true;
            paint.text_underline_offset = Some(3.);
            (key, HighlightRange { start: rect.x + rect.width * start, end: rect.x + rect.width * end,
                priority, registration_order: order, style: Arc::new(style) })
        };
        tree.set_highlights([range(0.25, 0.75, 4, 0, blue), range(0., 0.5, 1, 1, red), range(0.25, 1., 1, 1, red)]);
        assert_eq!(tree.highlights(key).len(), 2);
        let full = build_display_list(&tree, tree.viewport);
        let index = crate::PaintIndex::build(&tree);
        let window = crate::build_display_list_windowed(&tree, &index, tree.viewport, Size::ZERO);
        for list in [&full, &window.list] {
            let runs: Vec<_> = list.items.iter().filter_map(|item| list.text_run_of(item)).collect();
            let ink: Vec<_> = runs.iter().filter(|r| r.text == "abcd").map(|r| r.color).collect();
            assert_eq!(ink, [red, blue, red]);
            assert_eq!(runs.iter().filter(|r| r.decoration.underline_offset == Some(3.)).count(), 2);
            let fills: Vec<_> = list.items.iter().filter_map(|item| match item {
                DisplayItem::FillRect { color, .. } if color.a == 128 => Some(color.r),
                _ => None,
            }).collect();
            assert_eq!(fills, [255, 0]);
        }
        tree.set_highlights([]);
        assert!(tree.highlights(key).is_empty());
    }

    #[test]
    fn a_shared_ligature_walks_its_runs_common_ancestors_once() {
        use super::{LineInk, LineItem};
        use crate::AhemTextMeasurer;
        use makepad_web_css::LineHeight;
        let ahem = |display| {
            let mut s = ComputedStyle { box_style: BoxStyle { display, ..Default::default() }, ..Default::default() };
            let inh = Arc::make_mut(&mut s.inherited);
            (inh.font_size, inh.color, inh.font_family, inh.line_height) = (20.0, Color::BLACK, makepad_web_types::FontSpec::families_from_strs(&["Ahem"]), LineHeight::Px(20.0));
            s
        };
        // `ل<b>َ</b>…<b>َ</b>ا`, `k` marks each in its own box, under `d` nested spans: the pair's
        // group holds every run, and all of them paint alike.
        let (k, d) = (12, 12);
        let mut content = vec![LayoutInputNode::text(2, "\u{0644}")];
        content.extend((0..k).map(|m| LayoutInputNode::element(10 + 2 * m, "b", ahem(Display::Inline), vec![LayoutInputNode::text(11 + 2 * m, "\u{064E}")])));
        content.push(LayoutInputNode::text(3, "\u{0627}"));
        for j in 0..d {
            content = vec![LayoutInputNode::element(100 + j, "span", ahem(Display::Inline), content)];
        }
        let tree = compute_layout(&LayoutInputNode::element(1, "div", ahem(Display::Block), content), Size::new(800.0, 100.0), &mut AhemTextMeasurer);
        let block = tree.index_of(makepad_web_layout::LayoutNodeId(1)).unwrap();
        let items = &tree.nodes[block].lines[0].items;
        let continuations = items.iter().filter(|it| matches!(it, LineItem::Text(t) if t.shaping_text.as_deref() == Some(""))).count();
        assert!(continuations > k as usize, "the marks and the lam continue the alef's glyph: {continuations}");
        BACKDROP_STEPS.with(|s| s.set(0));
        let ink = LineInk::new(&tree, items);
        let steps = BACKDROP_STEPS.with(|s| s.get());
        assert!(steps <= (k + d + 4) as usize, "each box is walked once: {steps} steps for {k} marks under {d} spans");
        assert!(ink.0.values().all(Option::is_none), "runs that paint alike stay one glyph");
    }

    fn list(shadows: &[TextShadow], children: Vec<LayoutInputNode>) -> DisplayList {
        let mut style = ComputedStyle { box_style: BoxStyle { display: Display::Block, ..Default::default() }, ..Default::default() };
        let inh = Arc::make_mut(&mut style.inherited);
        (inh.font_size, inh.color, inh.text_shadow) = (10.0, Color::BLACK, shadows.into());
        let root = LayoutInputNode::element(1, "div", style, children);
        let tree = compute_layout(&root, Size::new(200.0, 100.0), &mut FixedTextMeasurer);
        build_display_list(&tree, tree.viewport)
    }

    #[test]
    fn emphasis_tracks_clusters_and_shadows_but_skips_punctuation_and_spaces() {
        use makepad_web_css::{LineHeight, PropId};
        let mut style = ComputedStyle::default().anonymous_block();
        let inh = Arc::make_mut(&mut style.inherited);
        inh.font_size = 20.;
        inh.line_height = LineHeight::Number(3.);
        inh.text_shadow = vec![TextShadow { x: 2., y: 1., blur: 0., color: Some(Color::BLACK) }].into();
        let ext = Arc::make_mut(inh.ext.get_or_insert_with(Default::default));
        ext.lang = Some("ZH-Hant".into());
        ext.set_extra(PropId::TextEmphasisStyle, Some("open double-circle".into()));
        ext.set_extra(PropId::TextEmphasisColor, Some("rgb(255, 0, 0)".into()));
        let input = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, "a\u{301}, #")]);
        let tree = compute_layout(&input, Size::new(200., 100.), &mut crate::AhemTextMeasurer);
        let page = build_display_list(&tree, tree.viewport);
        let marks: Vec<_> = page.text_runs().filter(|r| r.text == "◎").collect();
        assert_eq!(marks.len(), 4);
        let base = page.text_runs().filter(|r| r.text.starts_with('a')).last().unwrap();
        for i in 0..2 {
            let (shadow, mark) = (&marks[i], &marks[i + 2]);
            assert_eq!(mark.font.size_px, 10.);
            assert_eq!(mark.color, Color::rgb(255, 0, 0));
            assert_eq!(shadow.color, Color::BLACK);
            assert_eq!(shadow.pos, Point::new(mark.pos.x + 2., mark.pos.y + 1.));
            assert_eq!(mark.pos.y, base.pos.y + 20.);
        }
        assert!((marks[2].pos.x - base.pos.x - 3.).abs() < 0.01);
    }

    #[test]
    fn emphasis_centers_on_glyphs_before_tracking_including_outside_markers() {
        use makepad_web_css::{LineHeight, PropId};
        use makepad_web_layout::MarkerInput;
        let mut style = ComputedStyle::default();
        style.box_style.display = Display::ListItem;
        let inh = Arc::make_mut(&mut style.inherited);
        inh.font_family = makepad_web_types::FontSpec::families_from_strs(&["Ahem"]);
        inh.font_size = 20.;
        inh.line_height = LineHeight::Number(1.);
        inh.letter_spacing = 20.;
        Arc::make_mut(inh.ext.get_or_insert_with(Default::default)).set_extra(PropId::TextEmphasisStyle, Some("dot".into()));
        let mut li = LayoutInputNode::element(1, "li", style, vec![LayoutInputNode::text(2, "ABC")]);
        if let LayoutInputNode::Element { marker, .. } = &mut li {
            *marker = Some(Box::new(MarkerInput { text: "M".into(), style: None, from_content: true }));
        }
        let root = LayoutInputNode::element(0, "ol", ComputedStyle::default().anonymous_block(), vec![li]);
        let tree = compute_layout(&root, Size::new(200., 100.), &mut crate::AhemTextMeasurer);
        let page = build_display_list(&tree, tree.viewport);
        let mut xs: Vec<_> = page.text_runs().filter(|r| r.text == "•").map(|r| r.pos.x).collect();
        xs.sort_by(f32::total_cmp);
        assert_eq!(xs, [-35., 5., 45., 85.]);
    }

    #[test]
    fn emphasis_uses_physical_sides_and_the_first_unit_of_a_string() {
        use makepad_web_css::{LineHeight, PropId};
        for (mode, position, dx, dy) in [("horizontal-tb", "over", 7., -10.), ("vertical-rl", "over left", -8., 5.),
            ("vertical-lr", "under", 22., 5.)] {
            let mut style = ComputedStyle::default().anonymous_block();
            style.box_style.height = LengthOrAuto::px(100.);
            style.box_style.width = LengthOrAuto::px(100.);
            let inh = Arc::make_mut(&mut style.inherited);
            inh.font_size = 20.;
            inh.line_height = LineHeight::Number(3.);
            inh.color = Color::rgb(10, 20, 30);
            let ext = Arc::make_mut(inh.ext.get_or_insert_with(Default::default));
            ext.set_extra(PropId::WritingMode, Some(mode.into()));
            ext.set_extra(PropId::TextEmphasisStyle, Some("\"V!\"".into()));
            ext.set_extra(PropId::TextEmphasisPosition, Some(position.into()));
            let input = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, "試")]);
            let tree = compute_layout(&input, Size::new(200., 200.), &mut crate::AhemTextMeasurer);
            let page = build_display_list(&tree, tree.viewport);
            let base = page.text_runs().find(|r| r.text == "試").unwrap();
            let mark = page.text_runs().find(|r| r.text == "V").unwrap();
            assert_eq!(mark.color, base.color);
            assert_eq!(mark.pos, Point::new(base.pos.x + dx, base.pos.y + dy), "{mode} {position}");
            let mut mask = DisplayList::new(tree.viewport, tree.viewport, Color::TRANSPARENT);
            let scope = crate::background_clip::TextClipScope::Block { tree: &tree, node: 0 };
            let (items, bounds) = crate::background_clip::text_mask_items(scope, &mut mask);
            let clipped = items.iter().filter_map(|item| mask.text_run_of(item)).find(|r| r.text == "V").unwrap();
            assert_eq!(clipped.color, Color::BLACK);
            assert_eq!(clipped.pos, mark.pos);
            assert!(bounds.unwrap().contains(mark.pos));
        }
    }

    #[test]
    fn text_shadow_emits_copies_under_the_text() {
        let red = Color::rgb(255, 0, 0);
        let shadows = [TextShadow { x: 1.0, y: 2.0, blur: 0.0, color: Some(red) }, TextShadow { x: 3.0, y: 4.0, blur: 0.0, color: None },
            TextShadow { x: 9.0, y: 9.0, blur: 0.0, color: Some(Color::TRANSPARENT) }];
        let page = list(&shadows, vec![LayoutInputNode::text(2, "ab")]);
        let runs: Vec<(Point, Color, Color)> = page.items.iter().filter_map(|item| match page.text_run_of(item) {
            Some(run) if run.text == "ab" => Some((run.pos, run.color, run.decoration.color)),
            _ => { assert!(!matches!(item, DisplayItem::PushFilter(_)), "no layer without blur"); None }
        }).collect();
        let at = runs.last().expect("the text itself").0;
        assert_eq!(runs, [(Point::new(at.x + 3.0, at.y + 4.0), Color::BLACK, Color::BLACK), (Point::new(at.x + 1.0, at.y + 2.0), red, red),
            (at, Color::BLACK, Color::TRANSPARENT)], "last shadow first, `currentcolor` from the text, an invisible shadow skipped");
        assert_eq!(list(&[], vec![LayoutInputNode::text(2, "ab")]).items.iter().filter(|i| matches!(i, DisplayItem::TextRun { .. })).count(), 1);
    }

    #[test]
    fn blurred_text_shadows_batch_per_block() {
        let gap = |id| {
            let bs = BoxStyle { display: Display::InlineBlock, width: LengthOrAuto::px(5.0), height: LengthOrAuto::px(5.0), ..Default::default() };
            LayoutInputNode::element(id, "span", ComputedStyle { box_style: bs, ..Default::default() }, vec![])
        };
        let children = vec![LayoutInputNode::text(2, "a"), gap(3), LayoutInputNode::text(4, "b"), gap(5), LayoutInputNode::text(6, "c")];
        let shadows = [TextShadow { x: 0.0, y: 2.0, blur: 4.0, color: None }];
        let items = list(&shadows, children).items;
        let shape: String = items.iter().filter_map(|item| match item {
            DisplayItem::PushFilter(f) => { assert_eq!(f.ops.as_slice(), [FilterOp::Blur(2.0)], "sigma is half the radius"); Some('(') }
            DisplayItem::PopFilter => Some(')'),
            DisplayItem::TextRun { .. } => Some('t'),
            _ => None,
        }).collect();
        assert_eq!(shape, "(ttt)ttt", "three fragments of one line share one layer, under all three");
        let (bounds, first, last) = items.iter().fold((None, None, None), |(b, f, l), item| match item {
            DisplayItem::PushFilter(filter) => (Some(filter.bounds), f, l),
            DisplayItem::TextRun { pos, max_width, .. } => (b, f.or(Some(pos.x)), Some(pos.x + max_width)),
            _ => (b, f, l),
        });
        let (bounds, first, last) = (bounds.unwrap(), first.unwrap(), last.unwrap());
        assert!(bounds.x <= first - 6.0 && bounds.right() >= last + 6.0, "the layer holds the blur of every copy: {bounds:?}");

        // Twenty lines of one paragraph, then a span on two more: a layer per element, not per line.
        let shadowed = |display| {
            let mut style = ComputedStyle { box_style: BoxStyle { display, ..Default::default() }, ..Default::default() };
            let inh = Arc::make_mut(&mut style.inherited);
            (inh.font_size, inh.color, inh.text_shadow, inh.white_space) = (10.0, Color::BLACK, shadows[..].into(), makepad_web_css::WhiteSpace::Pre);
            style
        };
        let span = LayoutInputNode::element(3, "span", shadowed(Display::Inline), vec![LayoutInputNode::text(4, "in\nline")]);
        let root = LayoutInputNode::element(1, "div", shadowed(Display::Block), vec![LayoutInputNode::text(2, &"word\n".repeat(20)), span]);
        let tree = compute_layout(&root, Size::new(200.0, 400.0), &mut FixedTextMeasurer);
        assert_eq!(tree.nodes[0].lines.len(), 22);
        let items = build_display_list(&tree, tree.viewport).items;
        let (mut layers, mut copies, mut runs, mut depth, mut tall) = (0, 0, 0, 0, 0.0f32);
        for item in &items {
            match item {
                DisplayItem::PushFilter(f) => { layers += 1; depth += 1; tall = tall.max(f.bounds.height); }
                DisplayItem::PopFilter => depth -= 1,
                DisplayItem::TextRun { .. } if depth > 0 => copies += 1,
                DisplayItem::TextRun { .. } => runs += 1,
                _ => {}
            }
        }
        assert_eq!((layers, copies, runs), (2, 22, 22), "one layer for the paragraph's twenty lines and one for the span's two");
        assert!(tall >= 19.0 * 10.0, "the paragraph's layer spans its lines: {tall}");
    }

    #[test]
    fn underline_gaps_follow_ink_and_offset_independently_of_text_alpha() {
        use makepad_web_css::{PropId, TextDecorationLine};
        let underlines = |skip: &str, offset, mode: &str| {
            let mut style = ComputedStyle::default().anonymous_block();
            let inh = Arc::make_mut(&mut style.inherited);
            inh.font_family = makepad_web_types::FontSpec::families_from_strs(&["Ahem"]);
            inh.font_size = 20.;
            inh.color = Color::TRANSPARENT;
            let ext = Arc::make_mut(inh.ext.get_or_insert_with(Default::default));
            ext.set_extra(PropId::TextDecorationSkipInk, Some(skip.into()));
            ext.set_extra(PropId::WritingMode, Some(mode.into()));
            let paint = style.box_style.paint_mut();
            paint.text_decoration_line = TextDecorationLine { underline: true, ..Default::default() };
            paint.text_decoration_color = Some(Color::BLACK);
            paint.text_underline_offset = Some(offset);
            let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, "XpX")]);
            let tree = compute_layout(&root, Size::new(100., 100.), &mut crate::AhemTextMeasurer);
            let page = build_display_list(&tree, tree.viewport);
            page.text_runs().filter(|r| r.decoration.underline).map(|r| r.max_width).sum::<f32>()
        };
        for mode in ["horizontal-tb", "vertical-lr", "vertical-rl", "sideways-lr", "sideways-rl"] {
            assert_eq!(underlines("none", -6., mode), 60., "{mode}");
            assert_eq!(underlines("auto", -6., mode), 20., "{mode}");
            assert_eq!(underlines("auto", 2., mode), 0., "{mode}");
            assert_eq!(underlines("all", 10., mode), 60., "{mode}");
        }
    }

    #[test]
    fn decoration_skips_preserved_spaces_without_splitting_the_glyph_run() {
        use makepad_web_css::{PropId, TextDecorationLine, WhiteSpace};
        let paint = |prop, value: &str| {
            let mut style = ComputedStyle::default().anonymous_block();
            let inh = Arc::make_mut(&mut style.inherited);
            inh.font_family = makepad_web_types::FontSpec::families_from_strs(&["Ahem"]);
            inh.font_size = 10.;
            inh.white_space = WhiteSpace::Pre;
            Arc::make_mut(inh.ext.get_or_insert_with(Default::default)).set_extra(prop, Some(value.into()));
            style.box_style.paint_mut().text_decoration_line = TextDecorationLine { underline: true, ..Default::default() };
            let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, " X XX ")]);
            let tree = compute_layout(&root, Size::new(100., 100.), &mut crate::AhemTextMeasurer);
            let page = build_display_list(&tree, tree.viewport);
            assert!(page.text_runs().any(|r| r.text == " X XX "));
            page.text_runs().filter(|r| r.decoration.underline).map(|r| (r.pos.x, r.max_width)).collect::<Vec<_>>()
        };
        assert_eq!(paint(PropId::TextDecorationSkipSpaces, "start end"), [(10., 40.)]);
        assert_eq!(paint(PropId::TextDecorationSkipSpaces, "all"), [(10., 10.), (30., 20.)]);
        assert_eq!(paint(PropId::TextDecorationSkip, "leading-spaces"), [(10., 50.)]);
    }

    #[test]
    fn decoration_insets_trim_once_across_runs_and_wraps() {
        use makepad_web_css::{PropId, TextDecorationLine};
        let paint = |value: &str, clone: bool| {
            let mut style = ComputedStyle::default().anonymous_block();
            let inh = Arc::make_mut(&mut style.inherited);
            inh.font_family = makepad_web_types::FontSpec::families_from_strs(&["Ahem"]);
            inh.font_size = 10.;
            Arc::make_mut(&mut style.box_style.paint).text_decoration_line = TextDecorationLine { underline: true, ..Default::default() };
            let ext = style.box_style.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::TextDecorationInset, Some(value.into()));
            if clone { ext.set_extra(PropId::BoxDecorationBreak, Some("clone".into())); }
            let span = ComputedStyle { inherited: style.inherited.clone(), ..Default::default() };
            let root = LayoutInputNode::element(1, "div", style, vec![
                LayoutInputNode::text(2, "ab"),
                LayoutInputNode::element(3, "span", span, vec![LayoutInputNode::text(4, "cd")]),
                LayoutInputNode::element(5, "br", ComputedStyle::default(), vec![]),
                LayoutInputNode::text(6, "efgh"),
            ]);
            let tree = compute_layout(&root, Size::new(100., 100.), &mut crate::AhemTextMeasurer);
            let page = build_display_list(&tree, tree.viewport);
            assert!(page.text_runs().any(|r| r.text == "ab" && !r.decoration.underline));
            let spans = page.text_runs().filter(|r| r.decoration.underline).map(|r| (r.pos.x, r.max_width)).collect::<Vec<_>>();
            let mut mask = DisplayList::new(tree.viewport, tree.viewport, Color::TRANSPARENT);
            let scope = crate::background_clip::TextClipScope::Block { tree: &tree, node: 0 };
            let (items, _) = crate::background_clip::text_mask_items(scope, &mut mask);
            let clipped = items.iter().filter_map(|item| mask.text_run_of(item))
                .filter(|r| r.decoration.underline).map(|r| (r.pos.x, r.max_width)).collect::<Vec<_>>();
            assert_eq!(spans, clipped);
            spans
        };
        assert_eq!(paint("25%", false), [(20., 20.), (0., 20.)]);
        assert_eq!(paint("25%", true), [(10., 10.), (20., 10.), (10., 20.)]);
        assert_eq!(paint("-5px 10px", false), [(-5., 25.), (20., 20.), (0., 30.)]);
        assert!(paint("50px", false).is_empty());
    }

    #[test]
    fn ancestor_decoration_stays_on_decorating_baseline_across_vertical_align() {
        use makepad_web_css::{TextDecorationLine, VerticalAlign};
        let mut div_style = ComputedStyle {
            box_style: BoxStyle { display: Display::Block, ..Default::default() }.with_paint(|g| g.text_decoration_line = TextDecorationLine { overline: true, ..Default::default() }),
            ..Default::default()
        };
        Arc::make_mut(&mut div_style.inherited).font_size = 60.0;
        let span = |id, va: f32, txt| {
            let mut s = ComputedStyle {
                box_style: BoxStyle { display: Display::Inline, ..Default::default() }.with_misc(|g| g.vertical_align = VerticalAlign::Length(va)),
                ..Default::default()
            };
            Arc::make_mut(&mut s.inherited).font_size = 24.0;
            LayoutInputNode::element(id, "span", s, vec![LayoutInputNode::text(id + 10, txt)])
        };
        let root = LayoutInputNode::element(1, "div", div_style, vec![span(2, 12.0, "abc"), span(3, -12.0, "def")]);
        let tree = compute_layout(&root, Size::new(400.0, 200.0), &mut FixedTextMeasurer);
        let overline_ys: Vec<f32> = build_display_list(&tree, tree.viewport).text_runs().filter_map(|run| {
            run.decoration.overline.then(|| {
                assert_eq!(run.font.size_px, 60.0, "ancestor overline uses decorating box font size");
                run.pos.y
            })
        }).collect();
        assert_eq!(overline_ys.len(), 2);
        assert!((overline_ys[0] - overline_ys[1]).abs() < 1e-3, "vertical-align does not shift ancestor overline: {overline_ys:?}");
    }
}
