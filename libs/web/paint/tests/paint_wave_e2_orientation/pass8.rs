#![forbid(unsafe_code)]
//! Wave E2 pass 8: a background that splits a shared ligature, sticky boxes inside sticky
//! effect boxes, a context's background under its negative children, one mask over a sliced
//! box with reparented children, and hit testing through a sliced mask's fragments.

use super::*;
use makepad_web_css::{ClipPath, Edges, LengthPercentage, Position};
use makepad_web_paint::{hit_test, hit_test_indexed};

fn row() -> ComputedStyle {
    sized(style(Display::Block, 20.0, &[]), 100.0, 20.0)
}

pub(super) fn sticky() -> ComputedStyle {
    let mut s = style(Display::Inline, 20.0, &[]);
    s.box_style.position = Position::Sticky;
    s
}

fn masked() -> ComputedStyle {
    let stop = |color| GradientStopSpec { color, pos: None, hint: None };
    let fade = BackgroundImage::Gradient(Gradient { shape: GradientShape::Linear { angle_deg: 90.0 }, repeating: false, stops: vec![stop(Color::BLACK), stop(Color::TRANSPARENT)] });
    let mut s = style(Display::Inline, 20.0, &[]);
    s.box_style.fx_mut().mask = Some(Arc::new(MaskStyle { images: vec![fade], ..Default::default() }));
    s
}

pub(super) fn centre(r: Rect) -> Point {
    Point::new(r.x + r.width / 2.0, r.y + r.height / 2.0)
}

/// The text node both hit tests find at `p`, after checking that they agree.
pub(super) fn text_at(tree: &PaintableTree, p: Point) -> Option<LayoutNodeId> {
    let full = hit_test(tree, p).and_then(|h| h.text_node);
    assert_eq!(full, hit_test_indexed(tree, &PaintIndex::build(tree), p).and_then(|h| h.text_node), "both hit tests agree at {p:?}");
    full
}

/// What each top-level group opened by `open` draws, in list order: `bg` for a blue fill, else
/// the trimmed text; a mask's own source is left out.
fn group_items(list: &DisplayList, mask: bool) -> Vec<Vec<String>> {
    let (mut out, mut open): (Vec<Vec<String>>, Vec<bool>) = (Vec::new(), Vec::new());
    for item in &list.items {
        match item {
            DisplayItem::PushOpacity(_) if !mask => { if open.is_empty() { out.push(Vec::new()); } open.push(true); }
            DisplayItem::PushMask { .. } if mask => { if open.is_empty() { out.push(Vec::new()); } open.push(true); }
            DisplayItem::MaskSource { .. } if mask => *open.last_mut().unwrap() = false,
            DisplayItem::PopOpacity if !mask => { open.pop(); }
            DisplayItem::PopMask if mask => { open.pop(); }
            DisplayItem::FillRect { color, .. } if *color == BLUE && open.last() == Some(&true) => out.last_mut().unwrap().push("bg".into()),
            DisplayItem::TextRun { span, .. } if open.last() == Some(&true) => out.last_mut().unwrap().push(list.text(*span).trim().to_owned()),
            _ => {}
        }
    }
    out
}

#[test]
fn a_background_given_to_one_run_of_a_shared_ligature_splits_it_and_one_around_it_does_not() {
    let (ain, lam, alef) = ("\u{0639}", "\u{0644}", "\u{0627}");
    // `ع<span>ل</span>ا` gets a blue background on the span without relayout: the lam inks
    // itself after that background, not under it as part of the alef's glyph.
    let tree = layout(Node::element(1, "div", row(), vec![Node::text(2, ain),
        Node::element(3, "span", style(Display::Inline, 20.0, &[]), vec![Node::text(4, lam)]), Node::text(5, alef)]));
    assert_eq!(fragment(&tree, lam).shaping_text.as_deref(), Some(""), "one glyph over both runs");
    let mut painted = tree.clone();
    let span = painted.index_of(LayoutNodeId(3)).unwrap();
    Arc::make_mut(&mut painted.nodes[span].style).box_style.paint_mut().background_color = BLUE;
    for list in lists(&painted) {
        let texts: Vec<String> = text_runs(&list).into_iter().filter(|t| t.contains(lam) || t.contains(alef)).collect();
        assert_eq!(texts, ["\u{200D}\u{0627}", "\u{200D}\u{0644}\u{200D}"], "each run inks its own letters");
        let at = |f: &dyn Fn(&DisplayItem) -> bool| list.items.iter().position(|i| f(i)).unwrap();
        let bg = at(&|i| matches!(i, DisplayItem::FillRect { color, .. } if *color == BLUE));
        let ink = at(&|i| list.text_run_of(i).is_some_and(|run| run.text.contains(lam)));
        assert!(bg < ink, "the lam inks over its span's background");
    }
    // A background on a box around the whole group paints under all of it: the pair stays one glyph.
    let tree = layout(Node::element(1, "div", row(), vec![Node::element(2, "span", style(Display::Inline, 20.0, &[]), vec![Node::text(3, ain),
        Node::element(4, "b", style(Display::Inline, 20.0, &[]), vec![Node::text(5, lam)]), Node::text(6, alef)])]));
    let mut painted = tree.clone();
    let span = painted.index_of(LayoutNodeId(2)).unwrap();
    Arc::make_mut(&mut painted.nodes[span].style).box_style.paint_mut().background_color = BLUE;
    for list in lists(&painted) {
        let texts = text_runs(&list);
        assert!(texts.iter().any(|t| t.contains(lam) && t.contains(alef)), "one run draws the pair: {texts:?}");
        assert!(!texts.iter().any(|t| t == "\u{200D}\u{0644}\u{200D}"), "the lam does not ink alone: {texts:?}");
    }
}

fn text_runs(list: &DisplayList) -> Vec<String> {
    list.text_runs().map(|run| run.text.to_owned()).collect()
}

#[test]
fn a_sticky_box_inside_a_sticky_effect_box_paints_and_hits_inside_its_group() {
    let mut outer = faded();
    outer.box_style.position = Position::Sticky;
    let tree = layout(Node::element(1, "div", row(), vec![
        Node::element(2, "span", outer, vec![Node::text(3, "A"), Node::element(4, "b", sticky(), vec![Node::text(5, "B")]), Node::text(6, "C")]),
        Node::text(7, "D")]));
    for list in lists(&tree) {
        // The outer box is positioned: its group paints after the in-flow `D`, the inner box in it.
        assert_eq!(nesting(&list), "D(ACB)", "the inner sticky box paints under the outer one's opacity, after its flow");
    }
    assert_eq!(text_at(&tree, centre(fragment(&tree, "B").rect)), Some(LayoutNodeId(5)), "the inner sticky text is hit");
    assert_eq!(text_at(&tree, centre(fragment(&tree, "C").rect)), Some(LayoutNodeId(6)), "the outer box's own text is hit");
}

#[test]
fn a_contexts_background_paints_under_its_negative_sticky_child() {
    let mut span = faded();
    span.box_style.paint_mut().background_color = BLUE;
    let mut under = sticky();
    under.box_style.pos_mut().z_index = Some(-1);
    let tree = layout(Node::element(1, "div", row(), vec![
        Node::element(2, "span", span, vec![Node::text(3, "A"), Node::element(4, "b", under, vec![Node::text(5, "B")])])]));
    for list in lists(&tree) {
        assert_eq!(group_items(&list, false), [["bg", "B", "A"]], "background, then the child below zero, then the flow");
    }
}

#[test]
fn one_mask_over_a_sliced_box_wraps_its_reparented_children_and_backgrounds() {
    let mut relative = sized(style(Display::Block, 20.0, &[]), 40.0, 60.0);
    relative.box_style.position = Position::Relative;
    let abs = |z| {
        let mut s = style(Display::Inline, 20.0, &[]);
        (s.box_style.position, s.box_style.pos_mut().z_index) = (Position::Absolute, Some(z));
        s
    };
    let mut span = masked();
    span.box_style.paint_mut().background_color = BLUE;
    let mut tree = layout(Node::element(1, "div", relative, vec![Node::element(2, "span", span, vec![Node::text(3, "XX XX"),
        Node::element(4, "i", abs(-1), vec![Node::text(5, "N")]), Node::element(6, "u", abs(1), vec![Node::text(7, "P")])])]));
    let span = tree.index_of(LayoutNodeId(2)).unwrap();
    let decorations = tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter(|i| matches!(i, LineItem::InlineBox { node, .. } if tree.nodes[*node].id == Some(LayoutNodeId(2)))).count();
    assert_eq!(decorations, 2, "the masked box wraps");
    // Layout does not yet hand an out-of-flow box to an inline stacking context: set it as
    // layout would, as the pass 6 test does.
    for id in [4, 6] {
        let c = tree.index_of(LayoutNodeId(id)).unwrap();
        tree.nodes[c].set_stacking_parent(Some(span));
    }
    for list in lists(&tree) {
        assert_eq!(group_items(&list, true), [["bg", "bg", "N", "XX", "XX", "P"]],
            "one mask: the box's backgrounds, the child below zero, both lines, the child above");
        let tiles = list.items.iter().filter(|i| matches!(i, DisplayItem::FillGradient(_))).count();
        assert_eq!(tiles, 2, "its source holds each fragment's slice");
    }
}

#[test]
fn a_clipped_box_inside_a_sliced_mask_is_hit_on_each_of_its_lines() {
    let zero = || LengthPercentage::Px(0.0);
    let mut clipped = style(Display::Inline, 20.0, &[]);
    clipped.box_style.fx_mut().clip_path = ClipPath::Inset { edges: Edges { top: zero(), right: zero(), bottom: zero(), left: zero() }, radii: std::array::from_fn(|_| zero()) };
    let tree = layout(Node::element(1, "div", sized(style(Display::Block, 20.0, &[]), 40.0, 40.0),
        vec![Node::element(2, "span", masked(), vec![Node::element(3, "b", clipped, vec![Node::text(4, "XX XX")])])]));
    let inner = tree.index_of(LayoutNodeId(3)).unwrap();
    let frags: Vec<Rect> = tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::InlineBox { node, rect } if tree.nodes[*node].id == tree.nodes[inner].id => Some(*rect),
        _ => None,
    }).collect();
    assert_eq!(frags.len(), 2, "one fragment per line: {frags:?}");
    for (line, f) in frags.iter().enumerate() {
        assert_eq!(text_at(&tree, centre(*f)), Some(LayoutNodeId(4)), "line {line}: inside its own fragment's clip");
    }
}
