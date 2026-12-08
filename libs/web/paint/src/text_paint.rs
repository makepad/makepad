//! Text runs and their shadows (CSS Text Decoration 3 §4).
//!
//! A shadow is a copy of the run, moved by its offset. The copies of one element's text in one
//! block go out together, under all of that text: last shadow first, so the first is on top. A
//! shadow without blur is a plain `TextRun`; a blurred one puts its copies in one `PushFilter`,
//! so an element costs one layer per blurred shadow in each block, however many lines and
//! fragments its text has there. A paragraph of twenty lines takes one layer, not twenty.

use crate::effects::filter_bounds;
use crate::painter::visible;
use makepad_web_css::TextShadow;
use makepad_web_layout::{LineItem, PaintableTree, TextFragment};
use makepad_web_types::{DisplayItem, FilterOp, Point, Rect};
use std::collections::HashMap;

fn run(t: &TextFragment) -> DisplayItem {
    DisplayItem::TextRun {
        pos: Point::new(t.rect.x, t.rect.y),
        max_width: t.rect.width,
        text: t.text.clone(),
        font: t.font.clone(),
        color: t.color,
        decoration: t.decoration,
    }
}

/// The shadows of `fragments`, which share a style. Cost: shadows × fragments items.
fn shadows(list: &[TextShadow], fragments: &[&TextFragment], out: &mut Vec<DisplayItem>) {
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
                font: t.font.clone(), color, decoration });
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
                shadows(list, &fragments, out);
            }
        }
        out.push(run(t));
    }

    /// A list marker, which is a line of its own.
    pub(crate) fn marker(&mut self, tree: &PaintableTree, t: &TextFragment, out: &mut Vec<DisplayItem>) {
        let style = &tree.nodes[t.owner].style;
        if t.text.is_empty() || !visible(style) {
            return;
        }
        shadows(&style.inherited.text_shadow, &[t], out);
        out.push(run(t));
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
}
