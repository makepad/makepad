//! 3D rendering contexts from layout to pixels and hits, with `perspective` and
//! `transform-style` supplied through `test_overrides` until the CSS crate computes them.

use super::*;
use crate::{build_display_list, build_display_list_windowed, hit_test, hit_test_indexed, rasterize_display_list, PaintIndex};
use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, Position};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{Color, FixedTextMeasurer, Size};
use std::collections::HashMap;

const RED: Color = Color::rgb(255, 0, 0);
const GREEN: Color = Color::rgb(0, 128, 0);
const VIEW: Size = Size::new(120.0, 120.0);

fn rotate_y(deg: f32) -> Vec<TransformOp> {
    vec![TransformOp::RotateAxis { axis: [0.0, 1.0, 0.0], angle: deg.to_radians() }]
}

/// A 100×100 box at the top left of its containing block.
fn card(id: u32, transform: Vec<TransformOp>, color: Color, backface_hidden: bool) -> LayoutInputNode {
    let bs = BoxStyle {
        display: Display::Block,
        position: Position::Absolute,
        width: LengthOrAuto::px(100.0),
        height: LengthOrAuto::px(100.0),
        background_color: color,
        transform,
        backface_hidden,
        ..Default::default()
    };
    LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, vec![])
}

/// Box 2, a 100×100 container at (10, 10), holding `children`, with the 3D style `style`.
fn page(style: (Option<f32>, bool), children: Vec<LayoutInputNode>) -> makepad_web_layout::PaintableTree {
    let px = LengthOrAuto::px;
    let bs = BoxStyle {
        display: Display::Block,
        position: Position::Relative,
        width: LengthOrAuto::px(100.0),
        height: LengthOrAuto::px(100.0),
        margin: makepad_web_css::Edges { top: px(10.0), right: px(10.0), bottom: px(10.0), left: px(10.0) },
        ..Default::default()
    };
    let container = LayoutInputNode::element(2, "div", ComputedStyle { box_style: bs, ..Default::default() }, children);
    let root_bs = BoxStyle { display: Display::Block, ..Default::default() };
    let root = LayoutInputNode::element(1, "div", ComputedStyle { box_style: root_bs, ..Default::default() }, vec![container]);
    test_overrides::set(HashMap::from([(LayoutNodeId(2), style)]));
    compute_layout(&root, VIEW, &mut FixedTextMeasurer)
}

fn column(fb: &crate::RgbaFramebuffer, x: u32, color: Color) -> usize {
    (0..fb.height).filter(|&y| fb.pixel(x, y) == color).count()
}

#[test]
fn matrices_follow_css_transforms_2() {
    let flat = perspective_matrix(0.0, Point::new(0.0, 0.0));
    assert_eq!(flat[11], -1.0, "perspective below 1px is used as 1px");
    let mirror = from_affine([-1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    assert!(!shows_back(&mirror), "scaleX(-1) mirrors but keeps the front facing the viewer");
    let mut turned = IDENTITY4;
    (turned[0], turned[10]) = (-1.0, -1.0);
    assert!(shows_back(&turned), "rotateY(180deg) turns the back to the viewer");
    let (c, s) = (100f64.to_radians().cos(), 100f64.to_radians().sin());
    let mut tilt = IDENTITY4;
    (tilt[0], tilt[2], tilt[8], tilt[10]) = (c, -s, s, c);
    let seen = mul4(&perspective_matrix(50.0, Point::new(0.0, 0.0)), &tilt);
    assert!(shows_back(&seen) && !shows_back(&mul4(&perspective_matrix(50.0, Point::new(0.0, 0.0)), &IDENTITY4)),
        "past 90 degrees the back faces the viewer under perspective too");
    let mut flat_z = IDENTITY4;
    flat_z[10] = 0.0;
    assert!(is_singular_4x4(&flat_z) && det4(&IDENTITY4) == 1.0, "scaleZ(0) is singular even though the plane looks unchanged");
    let p = mul4(&perspective_matrix(200.0, Point::new(0.0, 0.0)), &tilt);
    let (local, _) = unproject(&p, Point::new(-3.0, 4.0)).expect("in front");
    let back = project(&p, f64::from(local.x), f64::from(local.y));
    assert!((back[0] / back[3] + 3.0).abs() < 1e-3 && (back[1] / back[3] - 4.0).abs() < 1e-3, "unproject inverts the projection");
}

#[test]
fn preserve_3d_sorts_intersecting_planes_and_hits_the_nearer_one() {
    let tree = page((Some(400.0), true), vec![card(3, rotate_y(30.0), RED, false), card(4, rotate_y(-30.0), GREEN, false)]);
    let index = |id| tree.index_of(LayoutNodeId(id)).unwrap();
    assert_eq!([role(&tree, index(2)), role(&tree, index(3))],
        [Role3d { scene_root: true, plane: true }, Role3d { scene_root: false, plane: true }]);
    let list = build_display_list(&tree, VIEW);
    let planes = list.items.iter().filter(|i| matches!(i, DisplayItem::BeginPlane3D { .. })).count();
    assert_eq!(planes, 3, "the context's root and both children are planes");
    let fb = rasterize_display_list(&list, &Default::default());
    // Box 3 swings its left edge toward the viewer, box 4 its right edge: each is in front on that side,
    // though box 4 paints later.
    assert_eq!([fb.pixel(30, 60), fb.pixel(90, 60)], [RED, GREEN], "intersecting planes are split and drawn back to front");
    let hit = |x| hit_test(&tree, Point::new(x, 60.0)).map(|h| h.node.0);
    assert_eq!([hit(30.0), hit(90.0)], [Some(3), Some(4)], "the hit is on the nearer plane");
    let pi = PaintIndex::build(&tree);
    assert_eq!(hit_test_indexed(&tree, &pi, Point::new(30.0, 60.0)).map(|h| h.node.0), Some(3), "the indexed hit test agrees");
    let windowed = build_display_list_windowed(&tree, &pi, VIEW, Size::new(0.0, 0.0));
    assert_eq!(windowed.list.items, list.items, "windowed painting takes the full walk for 3D");
}

#[test]
fn a_parent_perspective_projects_its_transformed_child() {
    let tree = page((Some(200.0), false), vec![card(3, rotate_y(45.0), GREEN, false)]);
    assert_eq!(role(&tree, tree.index_of(LayoutNodeId(3)).unwrap()), Role3d { scene_root: true, plane: true },
        "a lone projective transform is a context of one plane");
    let fb = rasterize_display_list(&build_display_list(&tree, VIEW), &Default::default());
    let (near, far) = (column(&fb, 25, GREEN), column(&fb, 85, GREEN));
    assert!(near > far + 20 && far > 40, "the edge turned toward the viewer is taller: {near} against {far}");
    let flat = page((None, false), vec![card(3, rotate_y(45.0), GREEN, false)]);
    let fb = rasterize_display_list(&build_display_list(&flat, VIEW), &Default::default());
    assert_eq!(column(&fb, 25, GREEN), column(&fb, 85, GREEN), "without perspective the turn only narrows the box");
}

#[test]
fn a_hidden_back_face_in_a_context_is_not_drawn_or_hit() {
    let tree = page((None, true), vec![card(3, rotate_y(180.0), RED, true), card(4, rotate_y(180.0), GREEN, false)]);
    let fb = rasterize_display_list(&build_display_list(&tree, VIEW), &Default::default());
    assert_eq!(fb.pixel(60, 60), GREEN, "the turned box with a hidden back face is skipped, the other shows its back");
    let tree = page((None, true), vec![card(3, rotate_y(180.0), RED, true)]);
    let fb = rasterize_display_list(&build_display_list(&tree, VIEW), &Default::default());
    assert_eq!(fb.pixel(60, 60), Color::WHITE);
    assert_eq!(hit_test(&tree, Point::new(60.0, 60.0)).map(|h| h.node.0), Some(2), "the pointer passes through to the container");
}
