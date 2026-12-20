//! Per-view shutter. Only two camera matrices survive a frame. The colour
//! and hardware depth both come from the scene currently being composited.

use super::*;
use makepad_render_graph::DrawSceneTexture;

#[derive(Clone, Copy)]
pub(super) struct Camera {
    view: Mat4f,
    projection: Mat4f,
    time: f64,
}

impl Camera {
    fn shutter(&self, previous: &Self, inverse_view: &Mat4f, amount: f32) -> Option<(Mat4f, f32)> {
        let dt = (self.time - previous.time) as f32;
        let p = self.projection.v;
        // Standard perspective with depth = -p[10] + p[14] / distance.
        // Reject pauses, stale frames and projection changes such as a resize.
        if !(dt > 0.0 && dt < 0.125 && amount > 0.0 && amount.is_finite())
            || p[11] != -1.0 || p[15] != 0.0 || p[14] >= 0.0
            || self.view == previous.view
            || [0, 5].into_iter().any(|i| (p[i] - previous.projection.v[i]).abs() > 0.05 * p[i].abs())
        {
            return None;
        }
        // Combine the views first, keeping large world coordinates out of
        // the shader. An origin snap is a cut, as is a teleport or hard pan.
        let relative = Mat4f::mul(&previous.view, inverse_view);
        let r = relative.v;
        let metres = vec3f(r[12], r[13], r[14]).length();
        if metres > dt * 180.0 || r[0] + r[5] + r[10] < 2.93 { return None; }
        let old_clip = Mat4f::mul(&previous.projection, &relative);
        let transform = Mat4f::mul(&old_clip, &self.projection.invert());
        if !transform.v.iter().all(|n| n.is_finite()) { return None; }
        // A fixed exposure in seconds gives the same trail at 60 and 120 Hz.
        Some((transform, amount.min(1.0) / (90.0 * dt)))
    }
}

/// Whether a view's composite smears by camera motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutterPolicy {
    /// The grade's motion blur, from this view's previous camera.
    Live,
    /// A paused or inspected picture: no smear, and no history to carry on.
    Still,
}

impl Renderer {
    /// [`Self::bind_camera_effects`] with a live shutter.
    pub fn bind_motion_blur(&mut self, cx: &Cx2d, draw: &mut DrawSceneTexture, pass: &DrawPass, depth: Option<&Texture>) {
        self.bind_camera_effects(cx, draw, pass, depth, ShutterPolicy::Live);
    }

    /// Call after `bind_composite` for a perspective view, whether or not
    /// motion blur is on: it binds the depth the shutter and the depth of
    /// field read. Supply the scene's sampled depth, or None (no lens, and
    /// this view's shutter history is reset).
    pub fn bind_camera_effects(&mut self, cx: &Cx2d, draw: &mut DrawSceneTexture, pass: &DrawPass, depth: Option<&Texture>, shutter: ShutterPolicy) {
        let amount = match shutter { ShutterPolicy::Live => self.grade.motion_blur, ShutterPolicy::Still => 0.0 };
        let depth = depth.filter(|_| self.hdr_output);
        if let Some(depth) = depth {
            self.bind_depth_of_field(draw, &cx.passes[pass.draw_pass_id()].pass_uniforms.camera_projection, depth);
        }
        let Some(depth) = depth.filter(|_| amount > 0.0) else {
            self.shutter_camera = None;
            return;
        };
        let u = &cx.passes[pass.draw_pass_id()].pass_uniforms;
        let camera = Camera {
            view: u.camera_view, projection: u.camera_projection,
            time: self.scene_time.map_or_else(|| cx.time(), f64::from),
        };
        let Some(previous) = self.shutter_camera.replace(camera) else { return };
        let Some((clip, scale)) = camera.shutter(&previous, &u.camera_inv, amount) else { return };
        let row = |i: usize| vec4(clip.v[i], clip.v[i+4], clip.v[i+8], clip.v[i+12]);
        let p = camera.projection.v;
        draw.shutter = vec4(scale, p[10], 1.0 / p[14], draw.texel.y / draw.texel.x);
        draw.shutter_x = row(0);
        draw.shutter_y = row(1);
        draw.shutter_w = row(3);
        draw.draw_vars.set_texture(3, depth);
    }
}

impl Renderer {
    /// The grade's lens alone, for a perspective `projection` and its sampled
    /// `depth`, sized by `draw.texel`. Reads nothing but the grade and touches
    /// no history.
    pub fn bind_depth_of_field(&self, draw: &mut DrawSceneTexture, projection: &Mat4f, depth: &Texture) {
        if !self.hdr_output { return; }
        let Some(lens) = lens(&self.grade, projection, 1.0 / draw.texel.y) else { return };
        let p = projection.v;
        draw.shutter.y = p[10];
        draw.shutter.z = 1.0 / p[14];
        draw.dof = lens;
        draw.draw_vars.set_texture(3, depth);
    }
}

/// `DrawSceneTexture::dof` for a thin lens of the grade's aperture diameter
/// seen by `projection` into a target `height` pixels tall; None when the
/// lens is off or the projection is not a standard perspective.
fn lens(grade: &makepad_scene::ColorGrade, projection: &Mat4f, height: f32) -> Option<Vec4f> {
    let p = projection.v;
    let positive = |v: f32| v.is_finite() && v > 0.0;
    if !(positive(grade.dof_strength) && positive(grade.dof_focus_dist) && positive(grade.dof_aperture))
        || p[11] != -1.0 || p[15] != 0.0 || !(p[14] < 0.0 && p[14].is_finite())
    {
        return None;
    }
    let scale = grade.dof_strength * grade.dof_aperture * p[5].abs() * height * 0.25;
    let focus = 1.0 / grade.dof_focus_dist;
    (positive(scale) && positive(focus)).then(|| vec4(scale, focus, 0.0, 0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(x: f32, time: f64) -> Camera {
        let eye = vec3f(x, 2.0, 3.0);
        Camera {
            view: Mat4f::look_at(eye, eye + vec3f(0.0, 0.0, -1.0), vec3f(0.0, 1.0, 0.0)),
            projection: Mat4f::perspective(65.0, 1.7, 0.05, 500.0),
            time,
        }
    }

    #[test]
    fn lens_circle_is_signed_and_zero_at_focus() {
        // 1000 px tall, P[5] = 2, 20 mm aperture focused at 2 m.
        let mut projection = Mat4f::perspective(65.0, 1.7, 0.05, 500.0);
        projection.v[5] = 2.0;
        let grade = makepad_scene::ColorGrade { dof_strength: 1.0, dof_focus_dist: 2.0, dof_aperture: 0.02, ..Default::default() };
        let dof = lens(&grade, &projection, 1000.0).unwrap();
        assert!((dof.x - 10.0).abs() < 1e-4);
        for (iz, radius) in [(1.0, 5.0), (0.5, 0.0), (0.0, -5.0)] {
            assert!((dof.x * (iz - dof.y) - radius).abs() < 1e-4, "iz {iz}");
        }
        let off = makepad_scene::ColorGrade { dof_aperture: 0.0, ..grade };
        assert!(lens(&off, &projection, 1000.0).is_none());
        assert!(lens(&grade, &Mat4f::identity(), 1000.0).is_none(), "no lens without a perspective");
    }

    #[test]
    fn shutter_reprojects_hardware_depth_and_preserves_exposure_across_frame_rates() {
        let start = camera(0.0, 0.0);
        let trail = |hz: f32, distance: f32| {
            let now = camera(30.0 / hz, 1.0 / f64::from(hz));
            let (clip, scale) = now.shutter(&start, &now.view.invert(), 0.75).unwrap();
            let point = vec4(1.0, 0.0, 3.0 - distance, 1.0);
            let project = |cam: Camera| Mat4f::mul(&cam.projection, &cam.view).transform_vec4(point);
            let q = project(now);
            let raw = q.z / q.w;
            let inv = (raw + now.projection.v[10]) / now.projection.v[14];
            assert!((inv * distance - 1.0).abs() < 0.0001);
            let old = clip.transform_vec4(vec4(q.x/q.w, q.y/q.w, raw, 1.0));
            let expected = project(start);
            assert!((old.x/old.w - expected.x/expected.w).abs() < 0.00001);
            assert!((old.y/old.w - expected.y/expected.w).abs() < 0.00001);
            (old.x/old.w - q.x/q.w) * scale
        };
        let near = trail(60.0, 5.0);
        assert!(near > 0.02);
        assert!((near - trail(120.0, 5.0)).abs() < 0.00001);
        assert!((near - 4.0 * trail(60.0, 20.0)).abs() < 0.00001);
    }

    #[test]
    fn shutter_rejects_stops_cuts_resizes_invalid_frames_and_orthographic_views() {
        let start = camera(0.0, 0.0);
        let now = camera(0.3, 0.01);
        let open = |c: Camera, amount| c.shutter(&start, &c.view.invert(), amount).is_some();
        assert!(open(now, 1.0));
        assert!(!open(now, 0.0));
        assert!(!open(now, f32::NAN));
        assert!(!open(camera(0.0, 0.01), 1.0));
        assert!(!open(camera(1024.0, 0.01), 1.0));
        assert!(!open(camera(0.3, 0.0), 1.0));
        assert!(!open(camera(0.3, -0.02), 1.0));
        assert!(!open(camera(0.3, 1.0), 1.0));
        assert!(!open(Camera { projection: Mat4f::identity(), ..now }, 1.0));
        let mut resized = now;
        resized.projection.v[0] *= 0.5;
        assert!(!open(resized, 1.0));
        let turned = Mat4f::look_at(vec3f(0.0, 2.0, 3.0), vec3f(1.0, 2.0, 3.0), vec3f(0.0, 1.0, 0.0));
        assert!(!open(Camera { view: turned, ..now }, 1.0));
    }
}
