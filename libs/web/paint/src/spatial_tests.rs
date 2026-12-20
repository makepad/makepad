#![forbid(unsafe_code)]

use super::*;
use crate::{build_display_list_windowed, hit_test_indexed, rasterize_display_list};
use makepad_web_css::{BoxStyle, LengthOrAuto, Overflow};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{Color, FixedTextMeasurer, Size};

fn element(id: u32, bs: BoxStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, children)
}

fn block(height: f32) -> BoxStyle {
    BoxStyle { display: Display::Block, height: LengthOrAuto::px(height), ..Default::default() }
}

fn layout(children: Vec<LayoutInputNode>) -> PaintableTree {
    compute_layout(&element(1, block(4000.0), children), Size::new(120.0, 60.0), &mut FixedTextMeasurer)
}

fn assert_bvh(actual: &IntervalBvh, expected: &IntervalBvh) {
    assert_eq!(actual.nodes.len(), expected.nodes.len());
    for (a, b) in actual.nodes.iter().zip(&expected.nodes) {
        assert_eq!((a.start, a.end, a.right), (b.start, b.end, b.right));
        assert_eq!((a.min_y.to_bits(), a.max_y.to_bits()), (b.min_y.to_bits(), b.max_y.to_bits()),
            "interval for slots {}..{}", b.start, b.end);
    }
}

fn pixels(tree: &PaintableTree, index: &PaintIndex) -> Vec<u8> {
    let win = build_display_list_windowed(tree, index, tree.viewport, Size::new(0.0, 0.0));
    rasterize_display_list(&win.list, &Default::default()).rgba
}

fn assert_matches_build(tree: &PaintableTree, index: &PaintIndex) {
    let fresh = PaintIndex::build(tree);
    assert_eq!(index.node_count, fresh.node_count);
    assert_eq!(index.reparented, fresh.reparented);
    assert_eq!(index.backdrop_descendant, fresh.backdrop_descendant);
    assert_eq!(index.flex_order, fresh.flex_order);
    assert_eq!(index.flags, fresh.flags);
    assert_eq!(index.has_any_fixed, fresh.has_any_fixed);
    assert_eq!(index.has_any_sticky, fresh.has_any_sticky);
    assert_eq!(index.has_any_fixed_bg, fresh.has_any_fixed_bg);
    assert_eq!(index.has_any_inner_scroll, fresh.has_any_inner_scroll);
    for i in 0..fresh.node_count {
        assert!(bounds_eq(index.own_bounds[i], fresh.own_bounds[i]), "own bounds at {i}");
        assert!(bounds_eq(index.subtree_bounds[i], fresh.subtree_bounds[i]), "subtree bounds at {i}");
    }
    for (actual, expected) in [(&index.line_bvh, &fresh.line_bvh), (&index.child_bvh, &fresh.child_bvh)] {
        assert_eq!(actual.len(), expected.len());
        for (i, bvh) in expected {
            assert_bvh(&actual[i], bvh);
        }
    }
    assert_eq!(index.planes, fresh.planes, "3D planes");
    assert_eq!(index.stacking.len(), fresh.stacking.len());
    for (sc, entry) in &fresh.stacking {
        let actual = &index.stacking[sc];
        assert_eq!(actual.hoisted, entry.hoisted);
        assert_eq!((actual.hoisted_blends, actual.split), (entry.hoisted_blends, entry.split));
        for (i, &expected) in entry.hoisted_bounds.iter().enumerate() {
            assert!(bounds_eq(actual.hoisted_bounds[i], expected), "hoisted bounds at {sc}, slot {i}");
        }
        for (a, b) in [(&actual.neg_bvh, &entry.neg_bvh), (&actual.pos_bvh, &entry.pos_bvh)] {
            assert_eq!(a.is_some(), b.is_some());
            if let (Some(a), Some(b)) = (a, b) { assert_bvh(a, b); }
        }
    }
    assert!(pixels(tree, index) == pixels(tree, &fresh), "windowed pixels at {:?}", tree.viewport_scroll);
    for y in [1.0, 12.0, 32.0, 57.0] {
        for x in [2.0, 32.0, 100.0] {
            let p = Point::new(x, y);
            assert_eq!(hit_test_indexed(tree, index, p), hit_test_indexed(tree, &fresh, p), "hit at {p:?}");
        }
    }
}

#[test]
fn tail_updates_keep_order_flags_bounds_pixels_and_hits() {
    let rows = || (0..96).map(|i| {
        let mut b = block(3.125);
        if i % 2 == 0 { b.position = Position::Relative; }
        b.paint_mut().background_color = Color::rgb(20, i, 160);
        element(10 + u32::from(i), b, vec![])
    }).collect::<Vec<_>>();
    let mut before = layout(rows());
    let tail = before.nodes.len();
    let mut index = PaintIndex::build(&before);
    let mut children = rows();
    let mut fixed = block(18.);
    fixed.position = Position::Fixed;
    fixed.pos_mut().inset.left = LengthOrAuto::px(4.);
    fixed.pos_mut().inset.top = LengthOrAuto::px(8.);
    fixed.pos_mut().z_index = Some(-2);
    fixed.display = Display::Flex;
    let mut item = block(6.);
    item.pos_mut().order = 2;
    let mut overlay = block(12.);
    overlay.fx_mut().opacity = 0.6;
    children.push(element(201, fixed, vec![element(203, item, vec![]), element(204, overlay, vec![])]));
    let mut tree = layout(children);
    assert_eq!(tree.index_of(LayoutNodeId(201)), Some(tail));
    assert!(index.refresh_tail(&tree, 0, tail, &[]));
    assert!(index.has_any_fixed);
    assert_matches_build(&tree, &index);
    let moved = tree.nodes[0].children[5..tail - 1].to_vec();
    for &i in &moved {
        let n = &mut tree.nodes[i];
        n.border_box.y += 15.375;
        n.padding_box.y += 15.375;
        n.content_box.y += 15.375;
        n.overflow_rect.y += 15.375;
    }
    assert!(index.refresh_tail(&tree, 0, tree.nodes.len(), &moved));
    assert_matches_build(&tree, &index);
    before.set_viewport_scroll(Point::new(0., 81.125));
    assert!(index.refresh_tail(&before, 0, tail, &moved));
    assert!(!index.has_any_fixed);
    assert_matches_build(&before, &index);
    assert!(!index.refresh_tail(&before, 0, tail + 1, &[]));
    assert_matches_build(&before, &index);
}

#[test]
fn tail_updates_extend_a_stationary_sticky_box_and_respect_hoisted_item_order() {
    let rows = |count| {
        let mut sticky = block(16.);
        sticky.position = Position::Sticky;
        sticky.pos_mut().inset.top = LengthOrAuto::px(4.);
        sticky.paint_mut().background_color = Color::rgb(20, 100, 160);
        let mut flex = block(14.);
        flex.display = Display::Flex;
        let mut item = block(10.);
        item.fx_mut().opacity = 0.6;
        let mut late = item.clone();
        late.pos_mut().order = 2;
        let mut children = vec![
            element(2, sticky, vec![]),
            element(3, flex, vec![element(4, late, vec![]), element(5, item, vec![])]),
        ];
        children.extend((0..count).map(|k| element(10 + k, block(13.875), vec![])));
        let root = element(1, BoxStyle { display: Display::Block, ..Default::default() }, children);
        compute_layout(&root, Size::new(120., 60.), &mut FixedTextMeasurer)
    };
    let short = rows(3);
    let mut tall = rows(46);
    tall.set_viewport_scroll(Point::new(0., 342.5));
    let mut index = PaintIndex::build(&short);
    assert!(index.refresh_tail(&tall, 0, short.nodes.len(), &[]));
    assert_matches_build(&tall, &index);
    assert!(index.refresh_tail(&short, 0, short.nodes.len(), &[]));
    assert_matches_build(&short, &index);
}

#[test]
fn nested_opacity_changes_regroup_z_levels_and_reordered_flex_items() {
    let mut rail = block(44.);
    rail.display = Display::Flex;
    let mut item = block(36.);
    item.width = LengthOrAuto::px(55.);
    item.pos_mut().order = 2;
    item.fx_mut().opacity = 0.6;
    let mut pos = block(3.);
    pos.position = Position::Relative;
    pos.paint_mut().background_color = Color::rgb(20, 100, 160);
    let mut tree = layout(vec![element(2, rail, vec![
        element(3, item, vec![element(4, block(35.), (10..52).map(|id| element(id, pos.clone(), vec![])).collect())]),
        element(5, block(32.), vec![element(6, pos, vec![])]),
    ])]);
    let mut index = PaintIndex::build(&tree);
    let changed = [4, 3, 5, 2].map(|id| tree.index_of(LayoutNodeId(id)).unwrap());
    for next in [[0.4, 1., 0.6, 0.3], [0.4, 0.6, 1., 1.], [1.; 4], [1., 0.6, 1., 1.]] {
        for (&i, opacity) in changed.iter().zip(next) {
            std::sync::Arc::make_mut(&mut tree.nodes[i].style).box_style.fx_mut().opacity = opacity;
        }
        assert!(index.restack_opacity(&tree, &changed));
        assert_matches_build(&tree, &index);
    }
}

#[test]
fn refresh_subtree_matches_full_paint_index_build() {
    let mut children: Vec<_> = (0..200).map(|i| element(10 + i, block(2.0), vec![])).collect();
    let text = LayoutInputNode::text(301, &"paragraph ".repeat(48));
    children.push(element(300, block(80.0), vec![text]));
    let mut tree = layout(children);
    let i = tree.index_of(LayoutNodeId(300)).unwrap();
    let mut index = PaintIndex::build(&tree);
    assert!(tree.nodes.len() >= 200 && index.child_bvh[&0].len() >= 40 && index.line_bvh[&i].len() >= 40);

    let line = tree.nodes[i].lines.last_mut().unwrap();
    let LineItem::Text(run) = &mut line.items[0] else { panic!("expected a text line") };
    let mut font = tree.font_table[run.font_id as usize].clone();
    font.weight = 700;
    font.size_px *= 2.0;
    run.font_id = tree.font_table.len() as u32;
    tree.font_table.push(font);
    run.rect.width *= 2.0;
    run.rect.height *= 2.0;
    run.rect.y += 120.0;
    line.rect.width = run.rect.width;
    line.rect.height = run.rect.height;
    line.rect.y += 120.0;
    line.baseline += 120.0;
    let y = line.rect.y - 4.0;
    tree.set_viewport_scroll(Point::new(0.0, y));
    let stale = pixels(&tree, &index);
    index.refresh_subtree(&tree, i);
    assert_matches_build(&tree, &index);
    assert!(stale != pixels(&tree, &index), "refreshed window includes the moved bold line");
}

#[test]
fn refresh_subtree_finds_a_box_patched_into_a_projected_plane() {
    // A 2D transform stacks it already, as a patch needs.
    let mut flat = block(20.0);
    flat.fx_mut().transform = vec![makepad_web_css::TransformOp::Matrix([1., 0., 0., 1., 0., 0.])];
    let mut tree = layout(vec![element(10, flat, vec![element(11, block(10.0), vec![])])]);
    let i = tree.index_of(LayoutNodeId(10)).unwrap();
    let mut index = PaintIndex::build(&tree);
    assert!(!index.has_3d());
    // `perspective(400px) translateZ(40px)`: its plane maps affinely, yet paint projects it.
    let fx = std::sync::Arc::make_mut(&mut tree.nodes[i].style).box_style.fx_mut();
    fx.transform = vec![makepad_web_css::TransformOp::Matrix3d([
        1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., -0.0025, 0., 0., 40., 0.9,
    ])];
    index.refresh_subtree(&tree, i);
    assert!(index.has_3d(), "a projected plane is added to the index");
    assert_matches_build(&tree, &index);
}

#[test]
fn refresh_subtree_updates_hoisted_child_inside_overflow_hidden_root() {
    let children = (0..64).map(|i| element(10 + i, BoxStyle { position: Position::Relative, ..block(2.0) }.with_pos(|g| g.z_index = Some(if i < 32 { -1 } else { 1 })).with_paint(|g| g.background_color = Color::rgb(70, 90, 130)), vec![])).collect();
    let clip = element(2, BoxStyle { overflow_x: Overflow::Hidden, overflow_y: Overflow::Hidden, position: Position::Relative, ..block(180.0) }.with_pos(|g| g.z_index = Some(0)), children);
    let mut tree = layout(vec![clip]);
    let root = tree.index_of(LayoutNodeId(2)).unwrap();
    let mut index = PaintIndex::build(&tree);
    let old = index.subtree_bounds[root];
    let entry = &index.stacking[&root];
    assert!(entry.neg_bvh.is_some() && entry.pos_bvh.is_some());
    for id in [41, 73] {
        let c = tree.index_of(LayoutNodeId(id)).unwrap();
        tree.nodes[c].border_box.height += 56.0;
    }
    tree.set_viewport_scroll(Point::new(0.0, 140.0));
    let stale = pixels(&tree, &index);
    index.refresh_subtree(&tree, root);
    assert!(bounds_eq(old, index.subtree_bounds[root]), "clipping keeps the root bounds stable");
    assert_matches_build(&tree, &index);
    assert!(stale != pixels(&tree, &index), "grown hoisted box enters the window");
}

#[test]
fn refresh_subtree_updates_ancestor_line_bvh_for_atomic_child_and_guards() {
    let atomic = element(3, BoxStyle { display: Display::InlineBlock, width: LengthOrAuto::px(30.0), ..block(10.0) }.with_paint(|g| g.background_color = Color::rgb(130, 47, 21)), vec![]);
    let text = LayoutInputNode::text(4, &"paragraph ".repeat(48));
    let mut tree = layout(vec![element(2, block(2500.0), vec![atomic, text])]);
    let child = tree.index_of(LayoutNodeId(3)).unwrap();
    let parent = tree.nodes[child].parent.unwrap();
    assert!(tree.nodes[parent].lines.iter().flat_map(|l| &l.items)
        .any(|item| matches!(item, LineItem::Atomic { node } if *node == child)));
    let mut index = PaintIndex::build(&tree);
    assert!(index.line_bvh[&parent].len() >= 36);
    let old = index.subtree_bounds[parent];
    tree.nodes[child].border_box.height = 2000.0;
    tree.set_viewport_scroll(Point::new(0.0, 1800.0));
    let stale = pixels(&tree, &index);
    index.refresh_subtree(&tree, child);
    assert!(bounds_eq(old, index.subtree_bounds[parent]), "ancestor early exit");
    assert_matches_build(&tree, &index);
    assert!(stale != pixels(&tree, &index), "line BVH finds the grown atomic child");

    let smaller = layout(vec![]);
    assert_ne!(smaller.nodes.len(), index.node_count);
    index.refresh_subtree(&smaller, usize::MAX);
    assert_matches_build(&smaller, &index);
    index.refresh_subtree(&smaller, index.node_count);
    assert_matches_build(&smaller, &index);
}

#[test]
fn interval_bvh_update_index_matches_build() {
    let mut ranges: Vec<_> = (0..49).map(|i| (i as f32, i as f32 + 1.0)).collect();
    let mut bvh = IntervalBvh::build(&ranges).unwrap();
    for (i, range) in [(0, (-20.0, 100.0)), (0, (0.0, 0.5)), (48, (f32::INFINITY, f32::NEG_INFINITY)),
        (34, (f32::NEG_INFINITY, f32::INFINITY)), (34, (34.0, 35.0))] {
        ranges[i] = range;
        assert!(bvh.update_index(i, |k| ranges[k]));
        let fresh = IntervalBvh::build(&ranges).unwrap();
        assert_bvh(&bvh, &fresh);
        for y in [-100.0, -5.0, 0.0, 26.0, 48.0, 80.0] {
            let visit = |b: &IntervalBvh| {
                let mut hits = Vec::new();
                b.visit_y(y, y, |i| hits.push(i));
                hits
            };
            assert_eq!(visit(&bvh), visit(&fresh), "query at {y}");
        }
    }
    assert!(!bvh.update_index(ranges.len(), |_| panic!("out-of-range update read a slot")));
}
