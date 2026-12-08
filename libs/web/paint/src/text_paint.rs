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
use crate::AhemTextMeasurer;
use makepad_web_css::{Display, Float, Position, TextShadow};
use makepad_web_layout::{LineItem, PaintableTree, TextFragment};
use makepad_web_types::{Color, DisplayItem, FilterOp, FontSpec, Point, Rect, TextDecoration, TextMeasurer};
use std::collections::HashMap;

fn text_fill_color(style: &makepad_web_css::ComputedStyle) -> Option<Color> {
    let value = style.inherited.ext.as_deref()?.extra(makepad_web_css::PropId::WebkitTextFillColor)?;
    if value == "currentcolor" { return None; }
    makepad_web_css::parse_color_str(value)
}

fn run_with_color(tree: &PaintableTree, t: &TextFragment, color: Color, decoration: TextDecoration) -> DisplayItem {
    DisplayItem::TextRun {
        pos: Point::new(t.rect.x, t.rect.y),
        max_width: t.rect.width,
        text: t.text.clone(),
        font: tree.fragment_font(t).clone(),
        color,
        decoration,
    }
}

fn run(tree: &PaintableTree, t: &TextFragment) -> DisplayItem {
    run_with_color(tree, t, text_fill_color(&tree.nodes[t.owner].style).unwrap_or(t.color), t.decoration)
}

fn blocks_decoration_propagation(node: &makepad_web_layout::PaintNode) -> bool {
    let bs = &node.style.box_style;
    matches!(bs.position, Position::Absolute | Position::Fixed)
        || bs.float != Float::None
        || matches!(bs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable)
}

/// Emits an opaque black text + decoration run for `background-clip: text` masks.
pub(crate) fn emit_mask_run(tree: &PaintableTree, block: usize, line: usize, t: &TextFragment, out: &mut Vec<DisplayItem>) {
    emit_decorated_run_inner(tree, block, line, t, true, out);
}

/// Resolves ancestor-propagated text decorations (CSS 2.1 §16.3.1 / Text Decoration 3 §3.1)
/// onto each decorating ancestor's baseline and font metrics so descendant `vertical-align`
/// and `font-size` changes do not shift or break the ancestor's decoration line.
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
    let fill = text_fill_color(owner);
    let mut color = fill.unwrap_or(t.color);
    let mut d = t.decoration;
    if line == 0 {
        if let Some((parent, fl)) = crate::painter::first_line_styles(tree, block) {
            if fill.is_none() && owner.inherited.color == parent.inherited.color && t.color == parent.inherited.color {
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
    if !(d.underline || d.overline || d.line_through) || t.rect.width <= 0.0 {
        out.push(run_with_color(tree, t, color, d));
        return;
    }
    let own = tree.nodes[t.owner].style.box_style.text_decoration_line;
    if (!d.underline || own.underline) && (!d.overline || own.overline) && (!d.line_through || own.line_through) {
        out.push(run_with_color(tree, t, color, d));
        return;
    }
    let mut rem_u = d.underline && !own.underline;
    let mut rem_o = d.overline && !own.overline;
    let mut rem_l = d.line_through && !own.line_through;
    let line_box = &tree.nodes[block].lines[line];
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
                LineItem::InlineBox { node: n, rect } if *n == cur && rect.x <= t.rect.x + 0.5 && rect.right() >= t.rect.x - 0.5 => {
                    Some(rect.y + (node.content_box.y - node.border_box.y))
                }
                _ => None,
            });
            let em_top = inline_top.unwrap_or(line_box.baseline - ascent);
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
    let needs_split = anc_runs.iter().any(|(y, f, _)| (y - t.rect.y).abs() > 1e-3 || (f.size_px - tree.fragment_font(t).size_px).abs() > 1e-3)
        || anc_runs.len() > 1
        || (!own.is_none() && !anc_runs.is_empty());
    if !needs_split {
        out.push(run_with_color(tree, t, color, d));
        return;
    }
    // Paint ancestor underlines and overlines beneath the glyphs (outermost first).
    for (em_top, font, deco) in anc_runs.iter().rev() {
        if deco.underline || deco.overline {
            out.push(DisplayItem::TextRun {
                pos: Point::new(t.rect.x, *em_top),
                max_width: t.rect.width,
                text: " ".into(),
                font: font.clone(),
                color: Color::TRANSPARENT,
                decoration: TextDecoration { line_through: false, ..*deco },
            });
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
    out.push(DisplayItem::TextRun {
        pos: Point::new(t.rect.x, t.rect.y),
        max_width: t.rect.width,
        text: t.text.clone(),
        font: tree.fragment_font(t).clone(),
        color,
        decoration: own_deco,
    });
    // Paint ancestor line-throughs over the glyphs.
    for (em_top, font, deco) in anc_runs.iter().rev() {
        if deco.line_through {
            out.push(DisplayItem::TextRun {
                pos: Point::new(t.rect.x, *em_top),
                max_width: t.rect.width,
                text: " ".into(),
                font: font.clone(),
                color: Color::TRANSPARENT,
                decoration: TextDecoration { underline: false, overline: false, ..*deco },
            });
        }
    }
}

/// The shadows of `fragments`, which share a style. Cost: shadows × fragments items.
fn shadows(tree: &PaintableTree, list: &[TextShadow], fragments: &[&TextFragment], out: &mut Vec<DisplayItem>) {
    for shadow in list.iter().rev() {
        let start = out.len();
        let mut ink: Option<Rect> = None;
        for t in fragments {
            let color = shadow.color.unwrap_or(t.color);
            if color.a == 0 {
                continue;
            }
            let rect = Rect::new(t.rect.x + shadow.x, t.rect.y + shadow.y, t.rect.width, t.rect.height);
            ink = Some(ink.map_or(rect, |r| {
                let (x, y) = (r.x.min(rect.x), r.y.min(rect.y));
                Rect::new(x, y, r.right().max(rect.right()) - x, r.bottom().max(rect.bottom()) - y)
            }));
            let mut decoration = t.decoration;
            decoration.color = color;
            out.push(DisplayItem::TextRun { pos: Point::new(rect.x, rect.y), max_width: rect.width, text: t.text.clone(),
                font: tree.fragment_font(t).clone(), color, decoration });
        }
        if let (Some(ink), true) = (ink, shadow.blur > 0.0) {
            let ops = vec![FilterOp::Blur(shadow.blur / 2.0)];
            out.insert(start, DisplayItem::PushFilter { bounds: filter_bounds(ink, &ops), ops });
            out.push(DisplayItem::PopFilter);
        }
    }
}

/// The shadowed text of `block`, by the element it belongs to. One pass over the block's lines.
fn shadowed_text(tree: &PaintableTree, block: usize) -> HashMap<usize, Vec<&TextFragment>> {
    let mut by_owner: HashMap<usize, Vec<&TextFragment>> = HashMap::new();
    for item in tree.nodes[block].lines.iter().flat_map(|line| &line.items) {
        if let LineItem::Text(t) = item {
            if !t.text.is_empty() && !tree.nodes[t.owner].style.inherited.text_shadow.is_empty() {
                by_owner.entry(t.owner).or_default().push(t);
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
    shadowed: HashMap<usize, HashMap<usize, Vec<&'t TextFragment>>>,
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
        emit_decorated_run(tree, block, line, t, out);
    }

    /// A list marker, which is a line of its own.
    pub(crate) fn marker(&mut self, tree: &PaintableTree, t: &TextFragment, out: &mut Vec<DisplayItem>) {
        let style = &tree.nodes[t.owner].style;
        if t.text.is_empty() || !visible(style) {
            return;
        }
        shadows(tree, &style.inherited.text_shadow, &[t], out);
        out.push(run(tree, t));
    }
}

#[cfg(test)]
mod tests {
    use crate::build_display_list;
    use makepad_web_css::{BoxStyle, ComputedStyle, Display, LengthOrAuto, TextShadow};
    use makepad_web_layout::{compute_layout, LayoutInputNode};
    use makepad_web_types::{Color, DisplayItem, DisplayList, FilterOp, FixedTextMeasurer, Point, Size};
    use std::sync::Arc;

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
