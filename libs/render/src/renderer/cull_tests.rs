use super::*;

/// The camera the sandbox actually flies: perspective like scene.rs
/// builds (near 1, far 500), eye at +10z looking at the origin down -z.
fn frustum() -> Frustum {
    let view = Mat4f::look_at(vec3f(0.0, 0.0, 10.0), vec3f(0.0, 0.0, 0.0), vec3f(0.0, 1.0, 0.0));
    let projection = Mat4f::perspective(60.0, 1.0, 1.0, 500.0);
    Frustum::from_clip_matrix(&Mat4f::mul(&projection, &view))
}

fn unit_box_at(pos: Vec3f) -> (Vec3f, Vec3f, Mat4f) {
    let mut t = Mat4f::identity();
    t.v[12] = pos.x;
    t.v[13] = pos.y;
    t.v[14] = pos.z;
    (vec3f(-1.0, -1.0, -1.0), vec3f(1.0, 1.0, 1.0), t)
}

/// The plane extraction is validated against the definition of clip
/// space rather than against itself: a point is in the frustum iff its
/// clip coordinates satisfy |x|,|y| <= w and -w <= z <= w, and the
/// extracted planes must agree (via a zero-size box at that point).
/// Margins make the plane side a touch looser — never tighter.
#[test]
fn planes_agree_with_clip_space() {
    let view = Mat4f::look_at(vec3f(3.0, 2.0, 10.0), vec3f(0.0, 1.0, 0.0), vec3f(0.0, 1.0, 0.0));
    let projection = Mat4f::perspective(72.0, 1.6, 1.0, 500.0);
    let clip = Mat4f::mul(&projection, &view);
    let fr = Frustum::from_clip_matrix(&clip);
    for i in 0..125 {
        let p = vec3f(
            ((i % 5) as f32 - 2.0) * 40.0,
            (((i / 5) % 5) as f32 - 2.0) * 40.0,
            ((i / 25) as f32 - 2.0) * 40.0,
        );
        let c = clip.transform_vec4(vec4(p.x, p.y, p.z, 1.0));
        let inside = c.x.abs() <= c.w && c.y.abs() <= c.w && c.z.abs() <= c.w && c.w > 0.0;
        if inside {
            assert!(
                fr.intersects_obb(p, p, &Mat4f::identity()),
                "visible point culled at {:?}",
                p
            );
        }
    }
}

#[test]
fn a_box_behind_the_camera_culls() {
    let fr = frustum();
    // Eye is at z=10 looking toward -z; z=20 is squarely behind it.
    let (min, max, t) = unit_box_at(vec3f(0.0, 0.0, 20.0));
    assert!(!fr.intersects_obb(min, max, &t));
    assert!(!fr.intersects_sphere(vec3f(0.0, 0.0, 20.0), 1.0));
}

#[test]
fn a_box_in_front_does_not_cull() {
    let fr = frustum();
    let (min, max, t) = unit_box_at(vec3f(0.0, 0.0, 0.0));
    assert!(fr.intersects_obb(min, max, &t));
    assert!(fr.intersects_sphere(vec3f(0.0, 0.0, 0.0), 1.0));
}

#[test]
fn a_box_straddling_a_plane_does_not_cull() {
    let fr = frustum();
    // At 10 units depth with a 60-degree fov the left plane sits at
    // x ~= -5.77; a box spanning -100..0 in x straddles it.
    let t = Mat4f::identity();
    assert!(fr.intersects_obb(
        vec3f(-100.0, -1.0, -1.0),
        vec3f(0.0, 1.0, 1.0),
        &t
    ));
    // And one that swallows the whole frustum stays, too.
    assert!(fr.intersects_obb(
        vec3f(-1000.0, -1000.0, -1000.0),
        vec3f(1000.0, 1000.0, 1000.0),
        &t
    ));
}

#[test]
fn a_box_fully_beside_the_frustum_culls() {
    let fr = frustum();
    let (min, max, t) = unit_box_at(vec3f(-100.0, 0.0, 0.0));
    assert!(!fr.intersects_obb(min, max, &t));
    // …and past the far plane (far = 500 from the eye at z=10).
    let (min, max, t) = unit_box_at(vec3f(0.0, 0.0, -600.0));
    assert!(!fr.intersects_obb(min, max, &t));
}

/// The rotation path: bounds are model-space, so the corners must go
/// through the instance transform before the plane test. This box is
/// beside the frustum if only its translation were applied (x 10..500 at
/// ~10 units depth, right plane at ~6.3), but yaw 90 lays it along -z,
/// straddling the far plane dead ahead — it must survive.
#[test]
fn a_rotated_box_is_tested_in_world_space() {
    let fr = frustum();
    let t = Mat4f::rotation(vec3f(0.0, std::f32::consts::FRAC_PI_2, 0.0));
    assert!(fr.intersects_obb(
        vec3f(10.0, -0.5, -0.5),
        vec3f(500.0, 0.5, 0.5),
        &t
    ));
    // Sanity of the premise: unrotated it culls.
    assert!(!fr.intersects_obb(
        vec3f(10.0, -0.5, -0.5),
        vec3f(500.0, 0.5, 0.5),
        &Mat4f::identity()
    ));
}

#[test]
fn aabb_test_matches_the_corner_test() {
    let fr = frustum();
    // In front stays, behind culls, straddler stays — the same contract
    // the OBB corners give, via the positive-vertex shortcut.
    assert!(fr.intersects_aabb(vec3f(-1.0, -1.0, -1.0), vec3f(1.0, 1.0, 1.0)));
    assert!(!fr.intersects_aabb(vec3f(-1.0, -1.0, 19.0), vec3f(1.0, 1.0, 21.0)));
    assert!(fr.intersects_aabb(vec3f(-100.0, -1.0, -1.0), vec3f(0.0, 1.0, 1.0)));
    assert!(!fr.intersects_aabb(vec3f(-101.0, -1.0, -1.0), vec3f(-99.0, 1.0, 1.0)));
}

/// A stereo frame's frustum is the union of its eyes: a box only the right
/// eye sees still draws, a box neither sees is culled.
#[test]
fn stereo_frustum_keeps_what_either_eye_sees() {
    let eye = |x: f32| {
        let view = Mat4f::look_at(vec3f(x, 0.0, 10.0), vec3f(x, 0.0, 0.0), vec3f(0.0, 1.0, 0.0));
        Mat4f::mul(&Mat4f::perspective(30.0, 1.0, 1.0, 500.0), &view)
    };
    let (left, right) = (eye(-20.0), eye(20.0));
    let stereo = Frustum::from_clip_matrices(&left, &right);
    let only_right = unit_box_at(vec3f(20.0, 0.0, -10.0));
    assert!(!Frustum::from_clip_matrix(&left).intersects_obb(only_right.0, only_right.1, &only_right.2));
    assert!(stereo.intersects_obb(only_right.0, only_right.1, &only_right.2));
    assert!(stereo.intersects_aabb(vec3f(-21.0, -1.0, -11.0), vec3f(-19.0, 1.0, -9.0)));
    let neither = unit_box_at(vec3f(0.0, 80.0, -10.0));
    assert!(!stereo.intersects_obb(neither.0, neither.1, &neither.2));
    assert!(!stereo.intersects_sphere(vec3f(0.0, 80.0, -10.0), 1.0));
}

#[test]
fn raster_cull_keeps_sample_crossings_odd_sizes_and_stereo() {
    let identity = Mat4f::identity();
    let fr = Frustum::from_clip_matrix(&identity);
    let half = Vec3f::all(0.0001);
    let between = Vec3f::default();
    let on_sample = vec3f(1.0 / 128.0, 1.0 / 64.0, 0.0);
    let hits = |f: Frustum, p: Vec3f| f.intersects_obb(p - half, p + half, &identity);
    assert!(hits(fr, between));
    assert!(!hits(fr.rasterized(128, 64), between));
    assert!(hits(fr.rasterized(128, 64), on_sample));
    assert!(hits(fr.rasterized(128, 64).geometric(), between));
    assert!(hits(fr.rasterized(127, 65), between));
    let offset = crate::jittered_projection(identity, (0.25, -0.25), (128.0, 64.0));
    let quarter = on_sample * 0.5;
    assert!(!hits(fr.rasterized(128, 64), quarter));
    assert!(hits(Frustum::from_clip_matrix(&offset).rasterized(128, 64), quarter));
    assert!(hits(Frustum::from_clip_matrices(&identity, &identity).rasterized(128, 64), between));
    assert!(hits_sample(-0.02, 0.02, 64.0));
    assert!(!hits_sample(-0.01, 0.01, 64.0));
    assert!(hits_sample(0.014, 0.015, 64.0));
}

#[test]
fn slab_visibility_selects_only_populated_cells_and_coalesces_adjacent_rows() {
    let mut slab = SlabStream {
        chunks: vec![(0, 0..2), (2, 2..6), (3, 6..9), (4, 9..10)],
        ..Default::default()
    };
    assert!(slab.select(&[true, false, true, false, true]));
    assert_eq!(slab.ranges, [0..6, 9..10]);
    assert!(!slab.select(&[false, true, false, false, false]));
    assert!(slab.ranges.is_empty());
    assert!(slab.select(&[true; 5]));
    assert_eq!(slab.ranges, [0..10]);
}
