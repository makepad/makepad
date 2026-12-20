//! Eulerian foam for the open sea. One camera-centred patch per renderer,
//! 25 cm texels over 96 m. Two RGBA16F targets cost 2.25 MiB. The outer
//! strip blends back to the instantaneous surface used in the distance.
//! Only the main scene writes. Other cameras can sample the published patch.

use super::*;
use crate::shaders::water::DrawSeaFoam;

const SIDE: usize = 384;
const CELL: f32 = 0.25;
const WIDTH: f32 = SIDE as f32 * CELL;

#[derive(Clone, Copy, PartialEq)]
struct Patch {
    corner: [f32; 2],
    time: f32,
    rev: u64,
}

impl Patch {
    fn new(eye: Vec3f, time: f32, rev: u64) -> Self {
        let start = |x: f32| (x / CELL).floor() * CELL - WIDTH * 0.5;
        Self { corner: [start(eye.x), start(eye.z)], time, rev }
    }

    fn carry(self, old: Option<Self>, current: Vec3f, decay: f32) -> [f32; 4] {
        let reset = [0.0, 0.0, 0.0, CELL];
        let Some(old) = old.filter(|p| p.rev == self.rev && p.time <= self.time) else { return reset };
        let dt = self.time - old.time;
        // A destination texel looks up where its water was at the last
        // simulation time. Stationary foam scrolls by whole texels.
        let dx = (self.corner[0] - old.corner[0] - current.x * dt) / WIDTH;
        let dz = (self.corner[1] - old.corner[1] - current.z * dt) / WIDTH;
        if !(dx.abs() < 1.0 && dz.abs() < 1.0) { return reset; }
        [dx, dz, 3.0f32.powf(-dt / decay.max(0.1)), CELL]
    }

    fn rect(self) -> [f32; 4] { [self.corner[0], self.corner[1], 1.0 / WIDTH, 1.0] }
}

struct Resources {
    pass: DrawPass,
    list: DrawList,
    draw: Box<DrawSeaFoam>,
    history: [Texture; 2],
    front: usize,
}

#[derive(Default)]
pub(super) struct FoamField {
    gpu: Option<Resources>,
    last: Option<Patch>,
    drawing: Option<u64>,
    mirror: Option<(Texture, [f32; 4])>,
}

impl FoamField {
    pub(super) fn invalidate(&mut self) {
        self.last = None;
        self.drawing = None;
    }

    pub(super) fn reset(&mut self) {
        self.invalidate();
        self.mirror = None;
    }

    pub(super) fn read(&self) -> Option<(&Texture, [f32; 4])> {
        if let Some((texture, rect)) = &self.mirror { return Some((texture, *rect)); }
        let gpu = self.gpu.as_ref()?;
        Some((&gpu.history[gpu.front], self.last?.rect()))
    }

    pub(super) fn mirror_from(&mut self, live: &Self) {
        self.reset();
        self.mirror = live.read().map(|(texture, rect)| (texture.clone(), rect));
    }

    pub(super) fn record(&mut self, cx: &mut CxDraw, volume: &WaterSurface, bed: Option<&Bed>, blank: &Texture,
        eye: Vec3f, time: f32, rev: u64, scene_time: Option<f32>) {
        if self.mirror.is_some() || self.drawing == Some(cx.drawing_id()) { return; }
        self.drawing = Some(cx.drawing_id());
        if !time.is_finite() || !eye.x.is_finite() || !eye.z.is_finite() { self.last = None; return; }
        let patch = Patch::new(eye, time, rev);
        if self.last == Some(patch) { return; }
        if self.gpu.is_none() {
            let Some(draw) = cx.try_with_vm(|vm| Box::new(DrawSeaFoam::script_new_with_default(vm))) else { return };
            let target = |cx: &mut Cx| Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 {
                size: TextureSize::Fixed { width: SIDE, height: SIDE }, initial: true,
            });
            self.gpu = Some(Resources {
                pass: crate::renderer::new_scene_pass(cx.cx, "sea foam", scene_time),
                list: DrawList::new(cx.cx),
                draw, history: [target(cx.cx), target(cx.cx)], front: 0,
            });
        }
        let g = self.gpu.as_mut().unwrap();
        let dv = &mut g.draw.quad.draw_vars;
        dv.ensure_compiled(cx.cx);
        let carry = patch.carry(self.last, volume.current, volume.look.foam_decay);
        let old = if carry[2] > 0.0 { &g.history[g.front] } else { blank };
        bind_bed(cx, dv, bed, blank);
        bind_waves(cx, dv, volume, eye.x, eye.z);
        crate::fast_gi::bind_texture(cx, dv, live_id!(previous), old);
        dv.set_uniform(cx, live_id!(patch), &[patch.corner[0], patch.corner[1], WIDTH, time]);
        dv.set_uniform(cx, live_id!(carry), &carry);

        let mut cx = Cx2d::new(cx);
        let size = dvec2(SIDE as f64, SIDE as f64);
        g.front ^= 1;
        cx.make_child_pass(&g.pass);
        cx.begin_pass(&g.pass, Some(1.0));
        g.pass.set_size(cx.cx, size);
        g.pass.set_own_time(cx.cx, scene_time);
        g.pass.clear_color_textures(cx.cx);
        g.pass.set_color_texture(cx.cx, &g.history[g.front], DrawPassClearColor::ClearWith(vec4(0., 0., 0., 0.)));
        let ready = dv.draw_shader_id.is_some_and(|id| cx.draw_shader_ready_here(id));
        g.list.begin_always(&mut cx);
        cx.begin_root_turtle(size, Layout::flow_overlay());
        g.draw.quad.draw_abs(&mut cx, Rect { pos: dvec2(0., 0.), size });
        cx.end_pass_sized_turtle();
        g.list.end(&mut cx);
        cx.end_pass(&g.pass);
        self.last = ready.then_some(patch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backtrace_tracks_the_current_across_texel_snapped_camera_motion() {
        let a = Patch::new(vec3f(-0.02, 0., 0.), 1., 3);
        assert_eq!(a.corner, [-48.25, -48.0]);
        let b = Patch::new(vec3f(1., 0., -2.), 3., 3);
        let current = vec3f(0.25, 0., -1.);
        let offset = b.carry(Some(a), current, 2.);
        assert_eq!([offset[0] * WIDTH, offset[1] * WIDTH], [0.75, 0.]);
        assert!((offset[2] - 1.0 / 3.0).abs() < 1.0e-6);
        let mid = Patch { time: 2., ..a };
        let half = mid.carry(Some(a), current, 2.);
        assert!((half[2] * half[2] - offset[2]).abs() < 1.0e-6);
        assert_eq!(a.carry(Some(a), current, 2.), [0., 0., 1., CELL]);
    }

    #[test]
    fn foam_never_wraps_or_survives_rewinds_or_a_replaced_sea() {
        let a = Patch::new(Vec3f::default(), 0., 3);
        let far = Patch::new(vec3f(0., 1., WIDTH), 0., 3);
        for old in [None, Some(far), Some(Patch { rev: 4, ..a }), Some(Patch { time: 1., ..a })] {
            assert_eq!(a.carry(old, Vec3f::default(), 2.)[2], 0.);
        }
    }
}
