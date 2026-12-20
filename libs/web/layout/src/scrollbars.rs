#![forbid(unsafe_code)]
//! CSS Overflow 3 §4. Persistent scrollbars occupy the space between the
//! inner border edge and the padding edge. Native transient bars overlay it.

use crate::{LayoutNodeId, PaintableTree};
use makepad_web_css::{ComputedStyle, FastMap, Overflow};
use makepad_web_types::EdgeSizes;

#[derive(Clone, Copy, Default)]
pub(crate) struct Gutters {
    horizontal: bool,
    vertical: bool,
}

impl Gutters {
    /// The fixed tracks and the tracks determined by scrollable overflow.
    fn axes(style: &ComputedStyle, viewport: bool, propagated: Option<(Overflow, Overflow)>) -> (Self, Self) {
        let b = &style.box_style;
        if b.scrollbar_thickness(&style.inherited) == 0. { return Default::default(); }
        let (x, y) = propagated.unwrap_or((b.overflow_x, b.overflow_y));
        let (horizontal, vertical) = b.fixed_scrollbars(&style.inherited, x, y);
        let auto = |o| o == Overflow::Auto || (viewport && o == Overflow::Visible);
        (Self { horizontal, vertical }, Self {
            horizontal: !horizontal && auto(x),
            vertical: !vertical && auto(y),
        })
    }

    /// The padding edge is inset by both the border and gutter. Keep CSS
    /// border widths unchanged for painting and for box-sizing calculations.
    pub fn inset(self, style: &ComputedStyle, border: &mut EdgeSizes) -> EdgeSizes {
        if !self.horizontal && !self.vertical { return EdgeSizes::ZERO; }
        let g = self.edges(style);
        border.left += g.left;
        border.right += g.right;
        border.top += g.top;
        border.bottom += g.bottom;
        g
    }

    pub fn edges(self, style: &ComputedStyle) -> EdgeSizes {
        if !self.horizontal && !self.vertical { return EdgeSizes::ZERO; }
        style.box_style.scrollbar_edges(&style.inherited, self.horizontal, self.vertical)
    }
}

impl PaintableTree {
    /// Which viewport scrollbar tracks can appear or disappear after a content edit.
    pub fn conditional_viewport_scrollbars(&self) -> (bool, bool) {
        let Some(root) = self.root() else { return (false, false); };
        let (_, check) = Gutters::axes(&root.style, true, self.body_overflow);
        (check.horizontal, check.vertical)
    }
}

/// The axes that depend on the actual scrollable overflow of a box. A key
/// of None denotes the viewport, including overflow propagated from body.
#[derive(Default)]
pub(crate) struct Plan {
    conditional: FastMap<Option<LayoutNodeId>, (Gutters, Gutters)>,
}

impl Plan {
    pub fn reserve(&mut self, port: Option<LayoutNodeId>, style: &ComputedStyle,
        propagated: Option<(Overflow, Overflow)>) -> Gutters {
        let (mut fixed, check) = Gutters::axes(style, port.is_none(), propagated);
        if check.horizontal || check.vertical {
            let (needed, _) = self.conditional.entry(port).or_insert((Gutters::default(), check));
            fixed.horizontal |= needed.horizontal;
            fixed.vertical |= needed.vertical;
        }
        fixed
    }

    /// Resolve all conditional bars together. Each repeated pass reserves
    /// at least one new axis. Nesting scrollers never nests layout retries.
    pub fn resolve(&mut self, tree: &PaintableTree) -> bool {
        let mut changed = false;
        for (&port, (needed, check)) in &mut self.conditional {
            let (dx, dy) = if let Some(id) = port {
                let Some(n) = tree.find(id) else { continue };
                let delta = n.max_scroll();
                (delta.x, delta.y)
            } else {
                (tree.content_size.width - tree.viewport.width, tree.content_size.height - tree.viewport.height)
            };
            if check.horizontal && !needed.horizontal && dx > 0. {
                needed.horizontal = true;
                changed = true;
            }
            if check.vertical && !needed.vertical && dy > 0. {
                needed.vertical = true;
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_layout, LayoutInputNode as Node};
    use makepad_web_css::{Direction, LengthOrAuto, LengthPercentage, PropId};
    use makepad_web_types::{FixedTextMeasurer, Point, Rect, Size};
    use std::sync::Arc;

    #[test]
    fn gutter_insets_the_percentage_basis_inside_the_border() {
        for (writing, direction, width, gutter, expected) in [
            ("horizontal-tb", Direction::Rtl, "thin", "stable", Rect::new(8., 2., 94., 80.)),
            ("horizontal-tb", Direction::Ltr, "auto", "stable both-edges", Rect::new(14., 2., 76., 80.)),
            ("vertical-rl", Direction::Ltr, "thin", "stable", Rect::new(2., 2., 100., 74.)),
            ("vertical-lr", Direction::Ltr, "auto", "stable both-edges", Rect::new(2., 14., 100., 56.)),
            ("horizontal-tb", Direction::Ltr, "none", "stable both-edges", Rect::new(2., 2., 100., 80.)),
        ] {
            let mut style = ComputedStyle::default().anonymous_block();
            let inherited = Arc::make_mut(&mut style.inherited);
            inherited.direction = direction;
            let ext = Arc::make_mut(inherited.ext.get_or_insert_with(Default::default));
            ext.set_extra(PropId::WritingMode, Some(writing.into()));
            ext.set_extra(PropId::ScrollbarColor, Some("red blue".into()));
            let mut child = style.clone();
            child.box_style.width = LengthOrAuto::Length(LengthPercentage::Percent(100.));
            child.box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(100.));
            let b = &mut style.box_style;
            b.width = LengthOrAuto::px(100.);
            b.height = LengthOrAuto::px(80.);
            b.border_width = EdgeSizes::all(2.);
            b.overflow_x = Overflow::Auto;
            b.overflow_y = Overflow::Auto;
            let ext = b.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::ScrollbarWidth, Some(width.into()));
            ext.set_extra(PropId::ScrollbarGutter, Some(gutter.into()));
            let port = Node::element(1, "div", style, vec![Node::element(2, "div", child, vec![])]);
            let root = Node::element(0, "body", ComputedStyle::default().anonymous_block(), vec![port]);
            let tree = compute_layout(&root, Size::new(200., 200.), &mut FixedTextMeasurer);
            let n = tree.find(LayoutNodeId(1)).unwrap();
            assert_eq!(n.border_box, Rect::new(0., 0., 104., 84.), "{writing} {width}");
            assert_eq!(n.padding_box, expected, "{writing} {width}");
            assert_eq!(tree.border_box(LayoutNodeId(2)), Some(expected), "{writing} {width}");
            assert_eq!(n.max_scroll(), Point::ZERO);
        }
    }

    #[test]
    fn intrinsic_gutters_count_towards_max_size() {
        let mut style = ComputedStyle::default().anonymous_block();
        let mut child = style.clone();
        child.box_style.width = LengthOrAuto::px(30.);
        child.box_style.height = LengthOrAuto::px(100.);
        let b = &mut style.box_style;
        b.display = makepad_web_css::Display::InlineBlock;
        b.overflow_x = Overflow::Scroll;
        b.overflow_y = Overflow::Scroll;
        b.limits_mut().max_height = LengthOrAuto::px(80.);
        b.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("thin".into()));
        let port = Node::element(1, "div", style, vec![Node::element(2, "div", child, vec![])]);
        let root = Node::element(0, "body", ComputedStyle::default().anonymous_block(), vec![port]);
        let tree = compute_layout(&root, Size::new(200., 200.), &mut FixedTextMeasurer);
        let n = tree.find(LayoutNodeId(1)).unwrap();
        assert_eq!((n.border_box.width, n.border_box.height), (36., 80.));
        assert_eq!((n.padding_box.width, n.padding_box.height), (30., 74.));
    }

    #[test]
    fn overflowing_one_axis_can_make_the_other_scroll() {
        let mut style = ComputedStyle::default().anonymous_block();
        let mut child = style.clone();
        child.box_style.width = LengthOrAuto::px(95.);
        child.box_style.height = LengthOrAuto::px(101.);
        let b = &mut style.box_style;
        b.width = LengthOrAuto::px(100.);
        b.height = LengthOrAuto::px(100.);
        b.overflow_x = Overflow::Auto;
        b.overflow_y = Overflow::Auto;
        b.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("thin".into()));
        let port = Node::element(1, "div", style, vec![Node::element(2, "div", child, vec![])]);
        let root = Node::element(0, "body", ComputedStyle::default().anonymous_block(), vec![port]);
        let tree = compute_layout(&root, Size::new(200., 200.), &mut FixedTextMeasurer);
        assert_eq!(tree.find(LayoutNodeId(1)).unwrap().max_scroll(), Point::new(1., 7.));
    }

    #[test]
    fn rtl_viewport_can_scroll_to_the_edge_behind_the_left_gutter() {
        let mut html = ComputedStyle::default().anonymous_block();
        Arc::make_mut(&mut html.inherited).direction = Direction::Rtl;
        let b = &mut html.box_style;
        b.width = LengthOrAuto::px(150.);
        b.height = LengthOrAuto::px(30.);
        b.overflow_x = Overflow::Hidden;
        b.overflow_y = Overflow::Scroll;
        b.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("thin".into()));
        let root = Node::element(0, "html", html, vec![]);
        let mut tree = compute_layout(&root, Size::new(100., 90.), &mut FixedTextMeasurer);
        assert_eq!(tree.viewport_rect(), Rect::new(6., 0., 94., 90.));
        assert_eq!(tree.root().unwrap().border_box.right(), 100.);
        assert_eq!(tree.set_viewport_scroll(Point::new(-200., 0.)), Point::new(-56., 0.));
    }

    #[test]
    fn viewport_rectangle_keeps_the_mirrored_gutter_origin() {
        assert_eq!(PaintableTree::default().viewport_rect(), Rect::ZERO);
        for (writing, expected) in [
            ("horizontal-tb", Rect::new(6., 0., 108., 90.)),
            ("vertical-rl", Rect::new(0., 6., 120., 78.)),
        ] {
            let mut style = ComputedStyle::default().anonymous_block();
            let inherited = Arc::make_mut(&mut style.inherited);
            Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).set_extra(PropId::WritingMode, Some(writing.into()));
            let ext = style.box_style.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::ScrollbarWidth, Some("thin".into()));
            ext.set_extra(PropId::ScrollbarGutter, Some("stable both-edges".into()));
            let root = Node::element(0, "html", style, vec![]);
            let tree = compute_layout(&root, Size::new(120., 90.), &mut FixedTextMeasurer);
            assert_eq!(tree.viewport_rect(), expected, "{writing}");
        }
    }

    #[test]
    fn body_propagates_overflow_but_root_sets_the_viewport_bar_width() {
        let mut html = ComputedStyle::default().anonymous_block();
        let mut body = html.clone();
        html.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("thin".into()));
        body.box_style.overflow_x = Overflow::Scroll;
        body.box_style.overflow_y = Overflow::Scroll;
        body.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("none".into()));
        let root = Node::element(0, "html", html, vec![Node::element(1, "body", body, vec![])]);
        let tree = compute_layout(&root, Size::new(120., 90.), &mut FixedTextMeasurer);
        assert_eq!(tree.conditional_viewport_scrollbars(), (false, false));
        assert_eq!(tree.viewport_rect(), Rect::new(0., 0., 114., 84.));
        assert_eq!(tree.viewport, Size::new(114., 84.));
        assert_eq!(tree.root().unwrap().border_box.width, 114.);
        assert_eq!(tree.find(LayoutNodeId(1)).unwrap().padding_box.width, 114.);
    }
}
