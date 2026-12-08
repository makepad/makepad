//! Hit testing: the paint-order list walked with the point, so the hit is
//! the last thing painted under it.

use crate::stacking::{build_ops, Op};
use makepad_web_css::{ComputedStyle, Cursor, PointerEvents, Visibility};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintableTree};
use makepad_web_types::{CursorKind, DisplayItem, Point};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitResult {
    /// The innermost element under the point.
    pub node: LayoutNodeId,
    /// The text node, when the point is on text.
    pub text_node: Option<LayoutNodeId>,
    /// The point in document coordinates: all scrolling above the hit undone.
    pub point: Point,
    /// The point relative to the top-left of `node`'s border box.
    pub local: Point,
    pub cursor: CursorKind,
}

fn hittable(style: &ComputedStyle) -> bool {
    style.inherited.pointer_events != PointerEvents::None && style.inherited.visibility == Visibility::Visible
}

/// Finds what is under `point`, given in viewport coordinates.
///
/// Honours paint order (z-index and stacking contexts), overflow clips,
/// scroll offsets, rounded overflow corners, `pointer-events: none` and `visibility`.
///
/// Cost: one walk of the tree per call.
pub fn hit_test(tree: &PaintableTree, point: Point) -> Option<HitResult> {
    if !(0.0..tree.viewport.width).contains(&point.x) || !(0.0..tree.viewport.height).contains(&point.y) {
        return None;
    }
    // The point in the coordinates of what is being painted, and whether
    // it is inside every open clip.
    let (mut p, mut inside) = (point, true);
    let mut saved: Vec<(Point, bool)> = Vec::new();
    // Box index, text node, point.
    let mut hit: Option<(usize, Option<LayoutNodeId>, Point)> = None;
    for op in build_ops(tree) {
        match op {
            Op::PushRootScroll => {
                saved.push((p, inside));
                p = Point::new(p.x + tree.viewport_scroll.x, p.y + tree.viewport_scroll.y);
            }
            Op::PushFixed => {
                saved.push((p, inside));
                p = Point::new(p.x - tree.viewport_scroll.x, p.y - tree.viewport_scroll.y);
            }
            Op::PushSticky(i) => {
                saved.push((p, inside));
                let s = tree.sticky_offset(i);
                p = Point::new(p.x - s.x, p.y - s.y);
            }
            Op::PushTransform(i) => {
                saved.push((p, inside));
                match tree.node_transform(i).and_then(makepad_web_css::invert_affine) {
                    Some(m) => p = makepad_web_css::map_point(m, p),
                    None => inside = false,
                }
            }
            Op::PushClip(i) => {
                saved.push((p, inside));
                let (rect, radii) = crate::painter::overflow_clip(&tree.nodes[i]);
                inside &= rect.contains(p) && crate::rounded_rect_sdf(p, rect, radii) <= 0.0;
            }
            Op::PushScroll(i) => {
                saved.push((p, inside));
                let s = tree.nodes[i].scroll_offset;
                p = Point::new(p.x + s.x, p.y + s.y);
            }
            Op::PushClipPath(i) => {
                saved.push((p, inside));
                if inside {
                    let n = &tree.nodes[i];
                    inside = match crate::effects::box_clip_item(&n.style.box_style, n.border_box) {
                        Some(DisplayItem::PushClip { rect, radii }) =>
                            rect.contains(p) && crate::rounded_rect_sdf(p, rect, radii) <= 0.0,
                        Some(DisplayItem::PushClipShape(shape)) => crate::effects::shape_contains(&shape, p),
                        _ => unreachable!("clip path established by stacking"),
                    };
                }
            }
            Op::PushOpacity(_) | Op::PushFilter(_) | Op::PushMask(_) | Op::PushBlend(_) | Op::PushIsolate => saved.push((p, inside)),
            Op::Pop => {
                if let Some(state) = saved.pop() {
                    (p, inside) = state;
                }
            }
            Op::Decor(i) | Op::Content(i) => {
                let n = &tree.nodes[i];
                if inside && hittable(&n.style) && n.border_box.contains(p) {
                    hit = Some((i, None, p));
                }
            }
            Op::InlineDecor { block, line, item } => {
                if let LineItem::InlineBox { node, rect } = &tree.nodes[block].lines[line].items[item] {
                    if inside && hittable(&tree.nodes[*node].style) && rect.contains(p) {
                        hit = Some((*node, None, p));
                    }
                }
            }
            Op::Text { block, line, item } => {
                if let LineItem::Text(t) = &tree.nodes[block].lines[line].items[item] {
                    if inside && hittable(&tree.nodes[t.owner].style) && t.rect.contains(p) {
                        hit = Some((t.owner, t.node, p));
                    }
                }
            }
            Op::Marker(_) | Op::Outline { .. } | Op::TableEdges(_) => {}
        }
    }
    let (mut index, text_node, at) = hit?;
    // An anonymous box stands for the element that holds it.
    let node = loop {
        let n = &tree.nodes[index];
        match (n.id, n.parent) {
            (Some(id), _) => break id,
            (None, Some(parent)) => index = parent,
            (None, None) => return None,
        }
    };
    let n = &tree.nodes[index];
    let cursor = match n.style.inherited.cursor {
        Cursor::Auto if text_node.is_some() => CursorKind::Text,
        Cursor::Auto | Cursor::Default => CursorKind::Default,
        Cursor::Pointer => CursorKind::Pointer,
        Cursor::Text => CursorKind::Text,
        Cursor::Move => CursorKind::Move,
        Cursor::Crosshair => CursorKind::Crosshair,
        Cursor::NotAllowed => CursorKind::NotAllowed,
    };
    Some(HitResult {
        node,
        text_node,
        point: at,
        local: Point::new(at.x - n.border_box.x, at.y - n.border_box.y),
        cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{BackgroundPosition, BoxStyle, ClipPath, Display, LengthOrAuto, LengthPercentage, ShapeRadius};
    use makepad_web_layout::{compute_layout, LayoutInputNode};
    use makepad_web_types::{FixedTextMeasurer, Size};

    #[test]
    fn circle_clip_hits_inside_and_misses_outside() {
        let path = ClipPath::Circle { r: ShapeRadius::Length(LengthPercentage::Percent(25.)),
            at: BackgroundPosition { x: LengthPercentage::Percent(50.), y: LengthPercentage::Percent(50.) } };
        let bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(80.),
            height: LengthOrAuto::px(60.), clip_path: path, ..Default::default() };
        let child = LayoutInputNode::element(2, "div", ComputedStyle { box_style: bs, ..Default::default() }, vec![]);
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![child]);
        let tree = compute_layout(&root, Size::new(100.,100.), &mut FixedTextMeasurer);
        let hit = |x,y| hit_test(&tree, Point::new(x,y)).unwrap().node;
        assert_eq!(hit(57.,30.), LayoutNodeId(2), "radius uses the normalized diagonal");
        assert_eq!(hit(58.,30.), LayoutNodeId(1));
        assert_eq!(hit(55.,45.), LayoutNodeId(1), "inside the bounding square but outside the circle");
    }
}
