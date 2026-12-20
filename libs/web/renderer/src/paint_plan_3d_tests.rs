use super::super::{plan_paint, PaintOp, PaintPlan};
use super::*;
use wt::DisplayItem::{self, *};

const V: wt::Rect = wt::Rect::new(0., 0., 100., 100.);
const CARD: wt::Rect = wt::Rect::new(10., 10., 20., 20.);

fn page(items: Vec<DisplayItem>) -> wt::DisplayList {
    wt::DisplayList { viewport: wt::Size::new(V.width, V.height), items, ..Default::default() }
}
fn fill(rect: wt::Rect, g: u8) -> DisplayItem {
    FillRect { rect, color: wt::Color::rgb(0, g, 0), radii: wt::BorderRadii::ZERO }
}
fn identity() -> [f32; 16] {
    std::array::from_fn(|i| if i % 5 == 0 { 1. } else { 0. })
}
/// `perspective(d) translateZ(z)` about the origin.
fn deep(d: f32, z: f32) -> [f32; 16] {
    let mut m = identity();
    (m[11], m[14], m[15]) = (-1. / d, z, 1. - z / d);
    m
}
fn plane(matrix: [f32; 16], backface_hidden: bool) -> DisplayItem {
    DisplayItem::from(wt::Plane3DData { matrix, bounds: CARD, backface_hidden })
}
/// The ops as `(plane, green of the fill)` for draws and `B`/`E` marks for planes.
fn trace(p: &PaintPlan) -> Vec<String> {
    p.ops.iter().map(|op| match op {
        PaintOp::BeginPlane(i) => format!("B{i}"),
        PaintOp::EndPlane => "E".into(),
        PaintOp::Draw(d) => match d.item { FillRect { color, .. } => format!("{}", color.g), _ => "?".into() },
        PaintOp::BeginLayer(i) => format!("L{i}"),
        PaintOp::EndLayer(_) => "/L".into(),
        PaintOp::PushClip(_) => "C".into(),
        PaintOp::PopClip => "/C".into(),
        _ => "op".into(),
    }).collect()
}

#[test]
fn homographies_compose_row_major() {
    let t = translation3(wt::Point::new(3., 4.));
    let s = [2., 0., 0., 0., 2., 0., 0., 0., 1.];
    assert_eq!(mul3(&t, &s), [2., 0., 3., 0., 2., 4., 0., 0., 1.], "scale first, then move");
    assert_eq!(mul3(&IDENTITY3, &t), t);
    assert_eq!(flat(homography(&deep(200., 50.).map(f64::from))), [1., 0., 0., 0., 1., 0., 0., 0., 0.75]);
}

#[test]
fn a_context_draws_its_planes_back_to_front() {
    // The near plane comes first in the list; the far one is drawn first.
    let list = page(vec![PushScene3D, plane(deep(200., 50.), false), fill(CARD, 1), EndPlane3D,
        plane(deep(200., -50.), false), fill(CARD, 2), EndPlane3D, PopScene3D]);
    let p = plan_paint(&list);
    assert_eq!(trace(&p), ["B1", "2", "E", "B0", "1", "E"]);
    assert_eq!(p.planes[0].homography[8], 0.75, "nearer is larger: w = 1 - z / d");
    assert_eq!(p.ops.iter().filter(|op| matches!(op, PaintOp::Draw(d) if d.transform == crate::affine::Affine::IDENTITY)).count(), 2,
        "draws keep their own map in the plane's space");
}

#[test]
fn a_parent_plane_is_cut_where_its_child_plane_interrupts_it() {
    let list = page(vec![PushScene3D, plane(identity(), false), fill(CARD, 1),
        plane(deep(200., -10.), false), fill(CARD, 2), EndPlane3D, fill(CARD, 3), EndPlane3D, PopScene3D]);
    assert_eq!(trace(&plan_paint(&list)), ["B1", "2", "E", "B0", "1", "E", "B0", "3", "E"]);
    // In front, the child covers both parts of its parent, which keep their order.
    let list = page(vec![PushScene3D, plane(identity(), false), fill(CARD, 1),
        plane(deep(200., 10.), false), fill(CARD, 2), EndPlane3D, fill(CARD, 3), EndPlane3D, PopScene3D]);
    assert_eq!(trace(&plan_paint(&list)), ["B0", "1", "E", "B0", "3", "E", "B1", "2", "E"]);
}

#[test]
fn turned_away_hidden_and_off_screen_planes_draw_nothing() {
    let mut turned = identity();
    (turned[0], turned[10], turned[12]) = (-1., -1., 40.);
    for (hidden, expect) in [(true, vec![]), (false, vec!["B0", "1", "E"])] {
        let list = page(vec![PushScene3D, plane(turned, hidden), fill(CARD, 1), EndPlane3D, PopScene3D]);
        assert_eq!(trace(&plan_paint(&list)), expect, "backface-visibility: hidden = {hidden}");
    }
    let lone = page(vec![DisplayItem::from(wt::Transform3DData { matrix: turned, backface_hidden: true }), fill(CARD, 1), PopTransform3D]);
    assert!(plan_paint(&lone).ops.iter().all(|op| !matches!(op, PaintOp::Draw(_))), "a lone turned-away transform");
    let mut far = identity();
    far[12] = 500.;
    let list = page(vec![PushScene3D, plane(far, false), fill(CARD, 1), EndPlane3D, PopScene3D]);
    assert!(trace(&plan_paint(&list)).is_empty(), "a plane outside the viewport");
    let behind = deep(200., 300.);
    let list = page(vec![PushScene3D, plane(behind, false), fill(CARD, 1), EndPlane3D, PopScene3D]);
    assert!(trace(&plan_paint(&list)).is_empty(), "a plane behind the viewer");
}

#[test]
fn a_plane_clips_and_layers_in_its_own_space() {
    let clip = wt::Rect::new(12., 12., 5., 5.);
    let list = page(vec![PushScene3D, plane(deep(200., 20.), false), PushClip { rect: clip, radii: wt::BorderRadii::ZERO },
        fill(CARD, 1), PopClip, PushOpacity(0.5), fill(CARD, 2), fill(CARD, 3), PopOpacity, EndPlane3D, PopScene3D]);
    let p = plan_paint(&list);
    assert_eq!(trace(&p), ["B0", "1", "L0", "2", "3", "/L", "E"], "no viewport clip");
    let PaintOp::Draw(clipped) = &p.ops[1] else { unreachable!() };
    assert_eq!(clipped.rounded_clip.map(|c| c.rect), Some(clip), "the clip is the draw's, in the plane's space");
    assert_eq!(p.layers[0].extent, CARD, "the layer is the plane's, flat");
}

#[test]
fn flat_lists_plan_no_planes() {
    let list = page(vec![fill(CARD, 1), PushTransform([2., 0., 0., 2., 0., 0.]), fill(CARD, 2), PopTransform]);
    let p = plan_paint(&list);
    assert!(p.planes.is_empty());
    assert_eq!(trace(&p), ["1", "2"]);
}

#[test]
fn a_child_plane_drawn_inside_its_parent_is_given_relative_to_it() {
    let moved = |x: f32| { let mut m = identity(); m[12] = x; m };
    // The clip between the two keeps the child in its parent's piece.
    let list = page(vec![PushScene3D, plane(moved(10.), false), PushClip { rect: V, radii: wt::BorderRadii::ZERO },
        plane(moved(30.), false), fill(CARD, 2), EndPlane3D, PopClip, EndPlane3D, PopScene3D]);
    let p = plan_paint(&list);
    assert_eq!(trace(&p), ["B0", "B1", "2", "E", "E"]);
    assert_eq!(p.planes[1].homography, [1., 0., 20., 0., 1., 0., 0., 0., 1.]);
}
