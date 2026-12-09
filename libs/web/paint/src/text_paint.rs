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
use crate::text_orient::{across, along, emit_glyph_run, emit_line_decoration};
use crate::AhemTextMeasurer;
use makepad_web_css::{Display, Float, Position, TextShadow, WritingMode};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintContent, PaintableTree, TextFragment};
use makepad_web_types::{Color, DisplayItem, FilterOp, FontSpec, Point, Rect, TextDecoration, TextMeasurer};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

fn text_fill_color(style: &makepad_web_css::ComputedStyle) -> Option<Color> {
    let value = style.inherited.ext.as_deref()?.extra(makepad_web_css::PropId::WebkitTextFillColor)?;
    if value == "currentcolor" { return None; }
    makepad_web_css::parse_color_str(value)
}

/// The glyphs of `t` in `color` with `decoration`, oriented as layout projected them.
fn run_with_color(tree: &PaintableTree, t: &TextFragment, color: Color, decoration: TextDecoration, out: &mut Vec<DisplayItem>) {
    emit_glyph_run(tree, t, Point::ZERO, color, decoration, out);
}

fn blocks_decoration_propagation(node: &makepad_web_layout::PaintNode) -> bool {
    let bs = &node.style.box_style;
    matches!(bs.position, Position::Absolute | Position::Fixed)
        || bs.float != Float::None
        || matches!(bs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable)
}

/// Emits an opaque black text + decoration run for `background-clip: text` masks: what text
/// item `item` of `line` inks, its line's split ligatures resolved in `ink`.
pub(crate) fn emit_mask_run(tree: &PaintableTree, block: usize, line: usize, item: usize, ink: &LineInk, out: &mut Vec<DisplayItem>) {
    let LineItem::Text(t) = &tree.nodes[block].lines[line].items[item] else { return };
    if let Some(t) = ink.inked(t, item) {
        emit_decorated_run_inner(tree, block, line, &t, true, out);
    }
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
fn in_ligature_group(t: &TextFragment) -> bool {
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
        if bs.background_color.a > 0 || bs.has_background_image() {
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

/// Resolves ancestor-propagated text decorations (CSS 2.1 §16.3.1 / Text Decoration 3 §3.1)
/// onto each decorating ancestor's baseline and font metrics so descendant `vertical-align`
/// and `font-size` changes do not shift or break the ancestor's decoration line. In a projected
/// column they resolve in the line's logical terms, from the baseline layout saved before
/// projection (the column's `LineBox::baseline` is its physical bottom), then turn onto it.
fn emit_decorated_run(tree: &PaintableTree, block: usize, line: usize, t: &TextFragment, out: &mut Vec<DisplayItem>) {
    emit_decorated_run_inner(tree, block, line, t, false, out);
}

fn emit_decorated_run_inner(
    tree: &PaintableTree,
    block: usize,
    line: usize,
    t: &TextFragment,
    mask: bool,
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
            let line = fl.box_style.text_decoration_line;
            if !line.is_none() {
                d.underline |= line.underline;
                d.overline |= line.overline;
                d.line_through |= line.line_through;
                d.color = fl.box_style.text_decoration_color.unwrap_or(fl.inherited.color);
                d.style = fl.box_style.text_decoration_style;
            }
        }
    }
    if mask {
        color = Color::BLACK;
        if d.underline || d.overline || d.line_through { d.color = Color::BLACK; }
    }
    let (start, end) = along(t, t.rect);
    if !(d.underline || d.overline || d.line_through) || end <= start {
        run_with_color(tree, t, color, d, out);
        return;
    }
    let own = tree.nodes[t.owner].style.box_style.text_decoration_line;
    if (!d.underline || own.underline) && (!d.overline || own.overline) && (!d.line_through || own.line_through) {
        run_with_color(tree, t, color, d, out);
        return;
    }
    let mut rem_u = d.underline && !own.underline;
    let mut rem_o = d.overline && !own.overline;
    let mut rem_l = d.line_through && !own.line_through;
    let line_box = &tree.nodes[block].lines[line];
    let baseline = if t.projected_mode.is_some() { t.baseline_from_over } else { line_box.baseline };
    let own_top = across(t, line_box.rect, t.rect);
    let mut anc_runs: Vec<(f32, FontSpec, TextDecoration)> = Vec::new();
    let mut cur = t.owner;
    while (rem_u || rem_o || rem_l) && !blocks_decoration_propagation(&tree.nodes[cur]) {
        let Some(p) = tree.nodes[cur].parent else { break };
        cur = p;
        let node = &tree.nodes[cur];
        let bs = &node.style.box_style;
        let ln = bs.text_decoration_line;
        let u = rem_u && ln.underline;
        let o = rem_o && ln.overline;
        let l = rem_l && ln.line_through;
        if u || o || l {
            let font = FontSpec {
                size_px: node.style.inherited.font_size,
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
                color: if mask { Color::BLACK } else { bs.text_decoration_color.unwrap_or(node.style.inherited.color) },
                style: bs.text_decoration_style,
                thickness: bs.text_decoration_thickness.as_ref().map(|th| th.resolve(font.size_px)),
                underline_offset: bs.text_underline_offset,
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
        run_with_color(tree, t, color, d, out);
        return;
    }
    // Paint ancestor underlines and overlines beneath the glyphs (outermost first).
    for (em_top, font, deco) in anc_runs.iter().rev() {
        if deco.underline || deco.overline {
            emit_line_decoration(t, line_box.rect, *em_top, font, TextDecoration { line_through: false, ..*deco }, out);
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
    run_with_color(tree, t, color, own_deco, out);
    // Paint ancestor line-throughs over the glyphs.
    for (em_top, font, deco) in anc_runs.iter().rev() {
        if deco.line_through {
            emit_line_decoration(t, line_box.rect, *em_top, font, TextDecoration { underline: false, overline: false, ..*deco }, out);
        }
    }
}

/// The shadows of `fragments`, which share a style. Cost: shadows × fragments items. A shadow's
/// offset is physical: it moves the glyphs' cell before they turn, and the layer holds the union
/// of the copies' physical ink.
fn shadows(tree: &PaintableTree, list: &[TextShadow], fragments: &[Cow<'_, TextFragment>], out: &mut Vec<DisplayItem>) {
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
            let rect = emit_glyph_run(tree, t, Point::new(shadow.x, shadow.y), color, decoration, out);
            ink = Some(ink.map_or(rect, |r| {
                let (x, y) = (r.x.min(rect.x), r.y.min(rect.y));
                Rect::new(x, y, r.right().max(rect.right()) - x, r.bottom().max(rect.bottom()) - y)
            }));
        }
        if let (Some(ink), true) = (ink, shadow.blur > 0.0) {
            let ops = vec![FilterOp::Blur(shadow.blur / 2.0)];
            out.insert(start, DisplayItem::PushFilter { bounds: filter_bounds(ink, &ops), ops });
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
}

impl<'t> TextPainter<'t> {
    /// The text fragment `item` of a line. The first fragment of an element in a block goes out
    /// after the shadows of all of that element's text in the block.
    pub(crate) fn line_text(&mut self, tree: &'t PaintableTree, (block, line, item): (usize, usize, usize), out: &mut Vec<DisplayItem>) {
        let LineItem::Text(t) = &tree.nodes[block].lines[line].items[item] else { return };
        let style = &tree.nodes[t.owner].style;
        if t.text.is_empty() || !visible(style) {
            return;
        }
        let list = &style.inherited.text_shadow;
        if !list.is_empty() {
            let pending = self.shadowed.entry(block).or_insert_with(|| shadowed_text(tree, block));
            if let Some(fragments) = pending.remove(&t.owner) {
                shadows(tree, list, &fragments, out);
            }
        }
        let inked = if in_ligature_group(t) {
            let items = &tree.nodes[block].lines[line].items;
            self.ink.entry((block, line)).or_insert_with(|| LineInk::new(tree, items)).inked(t, item)
        } else {
            Some(Cow::Borrowed(t))
        };
        if let Some(t) = inked {
            emit_decorated_run(tree, block, line, &t, out);
        }
    }

    /// A list marker, which is a line of its own.
    pub(crate) fn marker(&mut self, tree: &PaintableTree, t: &TextFragment, out: &mut Vec<DisplayItem>) {
        let style = &tree.nodes[t.owner].style;
        if t.text.is_empty() || !visible(style) {
            return;
        }
        shadows(tree, &style.inherited.text_shadow, &[Cow::Borrowed(t)], out);
        run_with_color(tree, t, text_fill_color(style).unwrap_or(t.color), t.decoration, out);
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
    fn a_shared_ligature_walks_its_runs_common_ancestors_once() {
        use super::{LineInk, LineItem};
        use crate::AhemTextMeasurer;
        use makepad_web_css::LineHeight;
        let ahem = |display| {
            let mut s = ComputedStyle { box_style: BoxStyle { display, ..Default::default() }, ..Default::default() };
            let inh = Arc::make_mut(&mut s.inherited);
            (inh.font_size, inh.color, inh.font_family, inh.line_height) = (20.0, Color::BLACK, vec!["Ahem".into()], LineHeight::Px(20.0));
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
    fn text_shadow_emits_copies_under_the_text() {
        let red = Color::rgb(255, 0, 0);
        let shadows = [TextShadow { x: 1.0, y: 2.0, blur: 0.0, color: Some(red) }, TextShadow { x: 3.0, y: 4.0, blur: 0.0, color: None },
            TextShadow { x: 9.0, y: 9.0, blur: 0.0, color: Some(Color::TRANSPARENT) }];
        let runs: Vec<(Point, Color, Color)> = list(&shadows, vec![LayoutInputNode::text(2, "ab")]).items.iter().filter_map(|item| match item {
            DisplayItem::TextRun { pos, color, text, decoration, .. } if text == "ab" => Some((*pos, *color, decoration.color)),
            other => { assert!(!matches!(other, DisplayItem::PushFilter { .. }), "no layer without blur"); None }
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
            DisplayItem::PushFilter { ops, .. } => { assert_eq!(ops.as_slice(), [FilterOp::Blur(2.0)], "sigma is half the radius"); Some('(') }
            DisplayItem::PopFilter => Some(')'),
            DisplayItem::TextRun { .. } => Some('t'),
            _ => None,
        }).collect();
        assert_eq!(shape, "(ttt)ttt", "three fragments of one line share one layer, under all three");
        let (bounds, first, last) = items.iter().fold((None, None, None), |(b, f, l), item| match item {
            DisplayItem::PushFilter { bounds, .. } => (Some(*bounds), f, l),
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
                DisplayItem::PushFilter { bounds, .. } => { layers += 1; depth += 1; tall = tall.max(bounds.height); }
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
    fn ancestor_decoration_stays_on_decorating_baseline_across_vertical_align() {
        use makepad_web_css::{TextDecorationLine, VerticalAlign};
        let mut div_style = ComputedStyle {
            box_style: BoxStyle {
                display: Display::Block,
                text_decoration_line: TextDecorationLine { overline: true, ..Default::default() },
                ..Default::default()
            },
            ..Default::default()
        };
        Arc::make_mut(&mut div_style.inherited).font_size = 60.0;
        let span = |id, va: f32, txt| {
            let mut s = ComputedStyle {
                box_style: BoxStyle { display: Display::Inline, vertical_align: VerticalAlign::Length(va), ..Default::default() },
                ..Default::default()
            };
            Arc::make_mut(&mut s.inherited).font_size = 24.0;
            LayoutInputNode::element(id, "span", s, vec![LayoutInputNode::text(id + 10, txt)])
        };
        let root = LayoutInputNode::element(1, "div", div_style, vec![span(2, 12.0, "abc"), span(3, -12.0, "def")]);
        let tree = compute_layout(&root, Size::new(400.0, 200.0), &mut FixedTextMeasurer);
        let overline_ys: Vec<f32> = build_display_list(&tree, tree.viewport).items.iter().filter_map(|item| match item {
            DisplayItem::TextRun { pos, decoration, font, .. } if decoration.overline => {
                assert_eq!(font.size_px, 60.0, "ancestor overline uses decorating box font size");
                Some(pos.y)
            }
            _ => None,
        }).collect();
        assert_eq!(overline_ys.len(), 2);
        assert!((overline_ys[0] - overline_ys[1]).abs() < 1e-3, "vertical-align does not shift ancestor overline: {overline_ys:?}");
    }
}
