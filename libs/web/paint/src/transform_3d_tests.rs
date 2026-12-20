#![forbid(unsafe_code)]
//! 3D rendering contexts from layout to pixels and hits, with `perspective` and
//! `transform-style` supplied through `test_overrides` until the CSS crate computes them.

use super::*;
use crate::{build_display_list, build_display_list_windowed, hit_test, hit_test_indexed, rasterize_display_list, PaintIndex};
use makepad_web_css::{BoxStyle, ComputedStyle, Display, LengthOrAuto, Position, TransformOp};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{Color, FixedTextMeasurer, Size};
use std::collections::HashMap;

const RED: Color = Color::rgb(255, 0, 0);
const GREEN: Color = Color::rgb(0, 128, 0);
const VIEW: Size = Size::new(120.0, 120.0);

#[test]
fn projected_bounds_match_all_four_corners_at_fractional_and_extreme_edges() {
    let reference = |m: &Mat4, r: Rect| {
        let image = corners(r).map(|(x, y)| project(m, x, y));
        if !image.iter().all(|c| c[3] > NEAR_W && c.iter().all(|v| v.is_finite())) { return None; }
        let b = bounding_box(image.iter().map(|c| (c[0] / c[3], c[1] / c[3])))?;
        [b.x, b.y, b.width, b.height].iter().all(|v| v.is_finite()).then_some(b)
    };
    for r in [Rect::ZERO, Rect::new(-8., 1.25, 16., 0.5), Rect::new(5.1, -3.2, 0.125, 3.2),
        Rect::new(16_777_216., -40_000., 1., 0.001), Rect::new(f32::MAX, f32::MIN, f32::MAX, 1.)] {
        for scale in [0., 1., -1., 0.37, -2.05, f64::MAX, f64::NAN] {
            let mut m = IDENTITY4;
            (m[0], m[5], m[12], m[13]) = (scale, -scale, 0.175, 40_000.005);
            assert_eq!(projected_bounds(&m, r), reference(&m, r));
            for (slot, value) in [(1, 0.25), (4, -0.75), (2, f64::MAX), (3, 0.25), (7, -1.), (14, f64::NAN), (15, NEAR_W)] {
                let mut projection = m;
                projection[slot] = value;
                assert_eq!(projected_bounds(&projection, r), reference(&projection, r));
            }
        }
    }
}

fn rotate_y(deg: f32) -> Vec<TransformOp> {
    vec![TransformOp::RotateAxis { axis: [0.0, 1.0, 0.0], angle: deg.to_radians() }]
}

/// A 100×100 box at the top left of its containing block.
fn card(id: u32, transform: Vec<TransformOp>, color: Color, backface_hidden: bool) -> LayoutInputNode {
    let bs = BoxStyle { display: Display::Block, position: Position::Absolute, width: LengthOrAuto::px(100.0), height: LengthOrAuto::px(100.0), ..Default::default() }.with_paint(|g| g.background_color = color).with_fx(|g| {
        g.transform = transform;
        g.backface_hidden = backface_hidden;
    });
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
    let planes = list.items.iter().filter(|i| matches!(i, DisplayItem::BeginPlane3D(_))).count();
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
    assert_eq!(windowed.list.items, list.items, "windowed painting keeps the complete intersecting scene");
    assert!(windowed.can_compositor_shift());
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

/// Nested planes compose their matrices down the context, a device point maps back to the local
/// point it shows, and a plane that crosses the viewer's eye plane (`w = 0`) keeps only the part
/// in front of it.
#[test]
fn transform_3d_nested_point_mapping_and_zero_w_clip() {
    let mut outer = card(3, rotate_y(30.0), RED, false);
    if let LayoutInputNode::Element { children, .. } = &mut outer {
        children.push(card(4, rotate_y(20.0), GREEN, false));
    }
    let tree = page((Some(200.0), true), vec![outer]);
    test_overrides::set(HashMap::from([(LayoutNodeId(2), (Some(200.0), true)), (LayoutNodeId(3), (None, true))]));
    let (i3, i4) = (tree.index_of(LayoutNodeId(3)).unwrap(), tree.index_of(LayoutNodeId(4)).unwrap());
    let (m3, m4) = (plane_matrix(&tree, i3), plane_matrix(&tree, i4));
    let own = node_transform_4x4(&tree.nodes[i4]).expect("box 4 turns");
    let composed = mul4(&m3, &own);
    assert!(m4.iter().zip(composed.iter()).all(|(a, b)| (a - b).abs() < 1e-9), "the inner plane is the outer plane times its own turn");
    for (u, v) in [(10.0, 20.0), (50.0, 50.0), (90.0, 80.0)] {
        let c = project(&m4, u, v);
        let device = Point::new((c[0] / c[3]) as f32, (c[1] / c[3]) as f32);
        let (local, _) = hit_plane(&tree, i4, device).expect("the inner plane faces the viewer");
        assert!((f64::from(local.x) - u).abs() < 1e-2 && (f64::from(local.y) - v).abs() < 1e-2,
            "device {device:?} maps back to local ({u}, {v}), got {local:?}");
    }

    // rotateY(80deg) under a 50px perspective: the far side of a wide plane passes behind the eye.
    let (c, s) = (80f64.to_radians().cos(), 80f64.to_radians().sin());
    let mut tilt = IDENTITY4;
    (tilt[0], tilt[2], tilt[8], tilt[10]) = (c, -s, s, c);
    let m = mul4(&perspective_matrix(50.0, Point::new(0.0, 0.0)), &tilt);
    let w = |(u, v): (f64, f64)| m[3] * u + m[7] * v + m[15];
    let r = Rect::new(-400.0, 0.0, 800.0, 100.0);
    assert!(corners(r).iter().any(|&p| w(p) <= 0.0) && corners(r).iter().any(|&p| w(p) > 0.0), "the plane crosses w = 0");
    let poly = visible_polygon(&m, r, [-1e6, -1e6, 1e6, 1e6]);
    assert!(poly.len() >= 3, "the part in front of the eye is kept: {poly:?}");
    assert!(poly.iter().all(|&p| w(p) >= NEAR_W - 1e-9), "nothing at or behind the eye plane is drawn: {poly:?}");
    let behind = corners(r).into_iter().find(|&p| w(p) <= 0.0).unwrap();
    assert!(!poly.contains(&behind), "the corner behind the eye is cut off");
    let horizon = project(&m, behind.0, behind.1);
    assert!(horizon[3] <= 0.0, "a point behind the eye has w <= 0, which device space cannot show");
}

#[test]
fn only_children_with_a_plane_of_their_own_join_the_context_and_mirrors_stay_on_the_pixel_grid() {
    let tree = page((None, true), vec![card(3, rotate_y(30.0), GREEN, false), card(4, Vec::new(), RED, false)]);
    let node = |id| tree.nodes.iter().find(|n| n.id == Some(LayoutNodeId(id))).expect("box");
    assert!(in_parent_context(&tree, node(3)), "a transformed child is a plane of the context");
    assert!(!in_parent_context(&tree, node(4)), "a plain child paints flat into its parent's plane");

    // A mirror moved by a fraction of a pixel: device pixel corners land on layer pixel corners.
    let mut flip = IDENTITY4;
    (flip[5], flip[10], flip[12], flip[13]) = (-1.0, -1.0, 10.25, 60.5);
    let local = Rect::new(3.0, 4.0, 20.0, 20.0);
    let (ox, oy) = device_aligned_origin(&flip, 1.0, local).expect("a mirror is device aligned");
    assert!(ox <= 3.0 && oy <= 4.0 && 3.0 - ox < 1.0 && 4.0 - oy < 1.0, "the origin is at or before the plane: {ox} {oy}");
    for d in [0.0, 7.0, 13.0] {
        assert_eq!(((d - 10.25) - ox).fract(), 0.0, "x corner {d}");
        assert_eq!(((60.5 - d) - oy).fract(), 0.0, "y corner {d}");
    }
    let mut turned = flip;
    (turned[1], turned[4]) = (0.5, -0.5);
    assert!(device_aligned_origin(&turned, 1.0, local).is_none(), "a rotation resamples");
    assert!(device_aligned_origin(&flip, 2.0, local).is_none(), "a magnified layer resamples");
}

/// A point the projected plane shows hits the box drawn there: a positioned child of the plane
/// as well as a static one, with the plane's own `transform-origin` and its parent's
/// `perspective-origin`. A rounded `overflow: hidden` clip on the plane cuts its content's
/// corners from the hit area too.
#[test]
fn hit_test_3d_nested_origins_and_border_radius_perspective_clip() {
    let px = LengthOrAuto::px;
    let child = |id: u32, position: Position, top: f32| {
        let bs = BoxStyle { display: Display::Block, position, width: px(40.0), height: px(30.0), margin: makepad_web_css::Edges { top: px(top), ..Default::default() }, ..Default::default() }.with_paint(|g| g.background_color = GREEN);
        LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, vec![])
    };
    let mut plane = card(3, vec![TransformOp::TranslateZ(20.0), TransformOp::RotateAxis { axis: [0.0, 1.0, 0.0], angle: (-30f32).to_radians() }], RED, false);
    if let LayoutInputNode::Element { children, style, .. } = &mut plane {
        children.push(child(4, Position::Static, 5.0));
        children.push(child(5, Position::Relative, 10.0));
        let bs = &mut std::sync::Arc::make_mut(style).box_style;
        bs.overflow_x = makepad_web_css::Overflow::Hidden;
        bs.overflow_y = makepad_web_css::Overflow::Hidden;
        bs.paint_mut().border_radius = std::array::from_fn(|_| makepad_web_css::LengthPercentage::Px(30.0));
    }
    let tree = page((Some(150.0), false), vec![plane]);
    let i3 = tree.index_of(LayoutNodeId(3)).unwrap();
    let m = plane_matrix(&tree, i3);
    let device = |id: u32, du: f64, dv: f64| {
        let b = tree.nodes[tree.index_of(LayoutNodeId(id)).unwrap()].border_box;
        let c = project(&m, f64::from(b.x) + du, f64::from(b.y) + dv);
        Point::new((c[0] / c[3]) as f32, (c[1] / c[3]) as f32)
    };
    let hit = |p: Point| hit_test(&tree, p).map(|h| h.node.0);
    assert_eq!(hit(device(4, 20.0, 15.0)), Some(4), "the static child is hit where the plane shows it");
    assert_eq!(hit(device(5, 20.0, 15.0)), Some(5), "the positioned child is hit where the plane shows it");
    assert_eq!(hit(device(3, 60.0, 90.0)), Some(3), "the plane's own background is hit");
    assert_eq!(hit(device(4, 2.0, 2.0)), Some(4), "inside the curve the static child is hit");
    assert_ne!(hit(device(3, 2.0, 2.0)), Some(4), "the plane's rounded overflow clip cuts its content from the hit area");
}

/// A polygon that crosses the viewer's plane is cut at `w = NEAR_W` before the perspective
/// division: the kept part divides to finite points, the cut lands exactly on the plane, a
/// polygon wholly in front is kept as it is, and one wholly behind is dropped.
#[test]
fn transform_3d_clip_near_plane_splits_zero_w_polygon_cleanly() {
    // A quad whose left edge lies behind the eye (w = -1) and right edge in front (w = 1).
    let quad = [[0.0, 0.0, 0.0, -1.0], [10.0, 0.0, 0.0, 1.0], [10.0, 10.0, 0.0, 1.0], [0.0, 10.0, 0.0, -1.0]];
    let kept = clip_polygon_w_positive(&quad, NEAR_W);
    assert_eq!(kept.len(), 4, "one corner pair is cut, two cut points are added: {kept:?}");
    assert!(kept.iter().all(|v| v[3] >= NEAR_W - 1e-12), "nothing behind the near plane is kept: {kept:?}");
    let cuts: Vec<_> = kept.iter().filter(|v| (v[3] - NEAR_W).abs() < 1e-12).collect();
    assert_eq!(cuts.len(), 2, "both crossing edges are cut on the near plane: {kept:?}");
    assert!(cuts.iter().all(|v| (v[0] - 5.0 * (1.0 + NEAR_W)).abs() < 1e-9), "cuts interpolate x along the edge: {cuts:?}");
    assert!(kept.iter().all(|v| (v[0] / v[3]).is_finite() && (v[1] / v[3]).is_finite()), "every kept vertex divides to a finite point");
    let front = [[0.0, 0.0, 0.0, 1.0], [1.0, 0.0, 0.0, 2.0], [1.0, 1.0, 0.0, 2.0]];
    assert_eq!(clip_polygon_w_positive(&front, NEAR_W), front.to_vec(), "a polygon in front of the eye is unchanged");
    let behind = [[0.0, 0.0, 0.0, -1.0], [1.0, 0.0, 0.0, 0.0], [1.0, 1.0, 0.0, -2.0]];
    assert!(clip_polygon_w_positive(&behind, NEAR_W).is_empty(), "a polygon behind the eye is dropped");
}
