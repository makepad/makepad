#![forbid(unsafe_code)]
use super::*;

#[test]
fn paint_node_records_grid_explicit_track_range_with_leading_implicit_tracks() {
    use crate::{compute_layout, LayoutInputNode as Node};
    use makepad_web_css::{ComputedStyle, PropId};
    use makepad_web_types::{FixedTextMeasurer, Size};
    for vertical_mode in [false, true] {
        for lanes in [false, true] {
            for empty in [false, true] {
                let mut grid = grid_style();
                grid.box_style.grid_mut().grid_template_columns = vec![fixed(20.)];
                grid.box_style.grid_mut().grid_template_rows = vec![fixed(17.)];
                if vertical_mode { vertical(&mut grid); }
                if lanes {
                    let ext = grid.box_style.ext.get_or_insert_with(Default::default);
                    ext.display_css = Some("grid-lanes");
                    ext.set_extra(PropId::GridLanesDirection, Some("column".into()));
                }
                let mut items = Vec::new();
                if !empty {
                    for (id, line) in [(1, -3), (2, 2)] {
                        let mut item = ComputedStyle::default();
                        item.box_style.grid_mut().grid_column_start = GridLine::Line(line);
                        items.push(Node::element(id, "div", item, vec![]));
                    }
                }
                let tree = compute_layout(&Node::element(0, "div", grid, items),
                    Size::new(200., 100.), &mut FixedTextMeasurer);
                let node = &tree.nodes[0];
                let explicit = node.grid_tracks().unwrap();
                let all = node.grid_all_tracks().unwrap();
                let range = node.grid_explicit_range().unwrap();
                assert_eq!(all.0[range.0.clone()], explicit.0);
                assert_eq!(all.1[range.1.clone()], explicit.1);
                assert_eq!(range.0, if empty { 0..1 } else { 1..2 });
                assert_eq!(all.0.len(), if empty { 1 } else { 3 });
                for leaf in tree.nodes.iter().skip(1) {
                    assert!(leaf.grid_tracks().is_none() && leaf.grid_all_tracks().is_none() && leaf.grid_explicit_range().is_none());
                }
            }
        }
    }
}

#[test]
fn grid_final_pass_relayouts_stretch_min_max_block_size_children() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    let mut grid = grid_style();
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(40.0); 2];
    grid.box_style.grid_mut().grid_template_rows = vec![fixed(55.0)];
    let items = [true, false].into_iter().enumerate().map(|(i, is_min)| {
        let mut s = makepad_web_css::ComputedStyle::default();
        let bs = &mut s.box_style;
        bs.height = LengthOrAuto::px(if is_min { 0.0 } else { 200.0 });
        bs.margin.bottom = LengthOrAuto::px(5.0);
        if is_min { bs.limits_mut().min_height = LengthOrAuto::Stretch(None); }
        else { bs.limits_mut().max_height = LengthOrAuto::Stretch(None); }
        Node::element(1 + i as u32, "div", s, vec![])
    }).collect();
    let input = Node::element(0, "div", grid, items);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 80., None);
    for f in &result.children { assert_eq!(f.size.height, 50.); }
}

#[test]
fn replaced_column_flex_items_fill_the_main_axis_with_fractional_shares() {
    use crate::{compute_layout, LayoutInputNode as Node, LayoutNodeId};
    use makepad_web_css::{ComputedStyle, Display, FlexDirection};
    use makepad_web_types::{BorderStyle, FixedTextMeasurer, Size};
    let mut parent = ComputedStyle::default();
    parent.box_style.display = Display::Flex;
    parent.box_style.flex_direction = FlexDirection::Column;
    parent.box_style.height = LengthOrAuto::px(200.0);
    let items = [5.0, 4.0].into_iter().enumerate().map(|(i, grow)| {
        let mut style = ComputedStyle::default();
        let bs = &mut style.box_style;
        bs.limits_mut().flex_grow = grow;
        bs.limits_mut().flex_shrink = 0.0;
        bs.limits_mut().flex_basis = LengthOrAuto::px(0.0);
        bs.limits_mut().min_height = LengthOrAuto::px(0.0);
        bs.paint_mut().border_style = [BorderStyle::Dotted; 4];
        bs.border_width.top = 1.0;
        bs.border_width.bottom = 1.0;
        bs.border_width.left = 1.0;
        bs.border_width.right = 1.0;
        let mut item = Node::element(i as u32 + 1, "canvas", style, vec![]);
        if let Node::Element { replaced, .. } = &mut item {
            replaced.content = Some(crate::PaintContent::Canvas(makepad_web_types::CanvasHandle(i as u64 + 1)));
        }
        item
    }).collect();
    let tree = compute_layout(&Node::element(0, "div", parent, items), Size::new(100., 240.), &mut FixedTextMeasurer);
    let first = tree.border_box(LayoutNodeId(1)).unwrap();
    let second = tree.border_box(LayoutNodeId(2)).unwrap();
    assert_eq!(first.height, 2.0 + 196.0 * 5.0 / 9.0);
    assert_eq!(second.y, first.bottom());
    assert_eq!(second.bottom(), 200.0);
}

#[test]
fn zero_natural_size_transfers_minimums_through_the_preferred_ratio() {
    use crate::{compute_layout, LayoutInputNode as Node, LayoutNodeId};
    use makepad_web_css::{AspectRatio, BoxSizing, ComputedStyle};
    use makepad_web_types::{FixedTextMeasurer, Size};
    for (sizing, min_width, min_height, max_width, expected) in [
        (BoxSizing::ContentBox, 0., 30., 100., (70., 30.)),
        (BoxSizing::ContentBox, 90., 30., 100., (100., 45.)),
        (BoxSizing::ContentBox, 0., 30., 40., (50., 30.)),
        (BoxSizing::BorderBox, 0., 30., 100., (60., 30.)),
    ] {
        let mut style = ComputedStyle::default();
        let bs = &mut style.box_style;
        bs.limits_mut().box_sizing = sizing;
        bs.limits_mut().aspect_ratio = AspectRatio { auto: false, ratio: Some((2., 1.)) };
        bs.padding.left = LengthPercentage::Px(10.);
        bs.limits_mut().min_width = LengthOrAuto::px(min_width);
        bs.limits_mut().min_height = LengthOrAuto::px(min_height);
        bs.limits_mut().max_width = LengthOrAuto::px(max_width);
        let mut img = Node::element(1, "img", style, vec![]);
        if let Node::Element { replaced, .. } = &mut img {
            replaced.intrinsic_size = Some(Size::ZERO);
        }
        let root = Node::element(0, "div", Default::default(), vec![img]);
        let tree = compute_layout(&root, Size::new(200., 100.), &mut FixedTextMeasurer);
        let rect = tree.border_box(LayoutNodeId(1)).unwrap();
        assert_eq!((rect.width, rect.height), expected, "{sizing:?}, minimum {min_width} × {min_height}");
    }
}
