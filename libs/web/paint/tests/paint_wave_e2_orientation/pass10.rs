#![forbid(unsafe_code)]
//! Wave E2 pass 10: a sliced mask with reparented children still meets a nested group one
//! fragment at a time, and a context's nested sticky and reparented children share one z order.

use super::pass8::{centre, sticky, text_at};
use super::*;
use makepad_web_css::{ClipPath, Edges, LengthPercentage, Position};

/// An inline box whose mask is opaque everywhere: it hides nothing, so a pixel tells what paints.
fn opaque_mask() -> ComputedStyle {
    let stop = |color| GradientStopSpec { color, pos: None, hint: None };
    let solid = BackgroundImage::Gradient(Gradient { shape: GradientShape::Linear { angle_deg: 90.0 }, repeating: false, stops: vec![stop(Color::BLACK), stop(Color::BLACK)] });
    let mut s = style(Display::Inline, 20.0, &[]);
    s.box_style.mask = Some(Arc::new(MaskStyle { images: vec![solid], ..Default::default() }));
    s
}

fn absolute(z: i32) -> ComputedStyle {
    let mut s = style(Display::Inline, 20.0, &[]);
    (s.box_style.position, s.box_style.z_index) = (Position::Absolute, Some(z));
    s
}

fn relative(w: f32, h: f32) -> ComputedStyle {
    let mut s = sized(style(Display::Block, 20.0, &[]), w, h);
    s.box_style.position = Position::Relative;
    s
}

/// Hands the out-of-flow box `id` to inline stacking context `parent`, as layout would.
fn reparent(tree: &mut PaintableTree, id: u32, parent: u32) {
    let (c, p) = (tree.index_of(LayoutNodeId(id)).unwrap(), tree.index_of(LayoutNodeId(parent)).unwrap());
    tree.nodes[c].stacking_parent = Some(p);
}

#[test]
fn a_clipped_box_in_a_sliced_mask_with_a_reparented_child_paints_and_hits_both_lines() {
    let zero = || LengthPercentage::Px(0.0);
    let mut clipped = style(Display::Inline, 20.0, &[]);
    clipped.box_style.clip_path = ClipPath::Inset { edges: Edges { top: zero(), right: zero(), bottom: zero(), left: zero() }, radii: std::array::from_fn(|_| zero()) };
    let mut tree = layout(Node::element(1, "div", relative(40.0, 60.0), vec![Node::element(2, "span", opaque_mask(), vec![
        Node::element(3, "b", clipped, vec![Node::text(4, "XX XX")]), Node::element(6, "u", absolute(1), vec![Node::text(7, "P")])])]));
    reparent(&mut tree, 6, 2);
    let inner = tree.index_of(LayoutNodeId(3)).unwrap();
    let frags: Vec<Rect> = tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::InlineBox { node, rect } if tree.nodes[*node].id == tree.nodes[inner].id => Some(*rect),
        _ => None,
    }).collect();
    assert_eq!(frags.len(), 2, "the clipped box wraps: {frags:?}");
    for (walk, list) in lists(&tree).iter().enumerate() {
        let masks = list.items.iter().filter(|i| matches!(i, DisplayItem::PushMask { .. })).count();
        assert_eq!(masks, 1, "walk {walk}: one mask wraps the sliced box with its reparented child");
        let fb = raster(list);
        for (line, f) in frags.iter().enumerate() {
            let (x, y) = ((f.x + 5.0) as u32, (f.y + f.height / 2.0) as u32);
            assert!(dark(fb.pixel(x, y)), "walk {walk}, line {line}: inside its own fragment's clip: {:?}", fb.pixel(x, y));
        }
    }
    for (line, f) in frags.iter().enumerate() {
        assert_eq!(text_at(&tree, Point::new(f.x + 5.0, f.y + f.height / 2.0)), Some(LayoutNodeId(4)), "line {line}: hit inside its own fragment's clip");
    }
}

#[test]
fn a_nested_sticky_child_and_a_reparented_child_paint_and_hit_in_one_z_order() {
    let mut span = style(Display::Inline, 20.0, &[]);
    span.box_style.opacity = 0.5;
    let mut high = sticky();
    high.box_style.z_index = Some(10);
    // `P` stands where `B` does: an out-of-flow box takes no room on the line.
    let mut tree = layout(Node::element(1, "div", relative(100.0, 20.0), vec![Node::element(2, "span", span, vec![Node::text(3, "A"),
        Node::element(6, "u", absolute(1), vec![Node::text(7, "P")]), Node::element(4, "b", high, vec![Node::text(5, "B")])])]));
    reparent(&mut tree, 6, 2);
    let (b, p) = (fragment(&tree, "B").rect, fragment(&tree, "P").rect);
    assert!(b.intersects(p), "the two boxes overlap: {b:?} {p:?}");
    for list in lists(&tree) {
        let texts: Vec<&str> = list.items.iter().filter_map(|i| match i { DisplayItem::TextRun { text, .. } => Some(text.trim()), _ => None }).collect();
        assert_eq!(texts, ["A", "P", "B"], "the flow, then z-index 1, then z-index 10");
    }
    assert_eq!(text_at(&tree, centre(b)), Some(LayoutNodeId(5)), "the z-index 10 sticky text is on top");
    assert_eq!(text_at(&tree, centre(fragment(&tree, "A").rect)), Some(LayoutNodeId(3)), "the flow text is hit");
}
