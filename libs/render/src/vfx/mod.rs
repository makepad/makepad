//! Real-time VFX in the renderer: billboard particles expanded on the GPU
//! from burst records (particles.rs), soft against the scene's depth,
//! additive or alpha, HDR-emissive so they bloom, flipbook-textured from a
//! generated atlas, lit by the sun and by the frame's brightest nearby
//! lights (a blast's own flash) where they are smoke, dust or debris; plus
//! device-local surface decals, the volumetric smoke clouds (smoke.rs) and
//! a blast's refracting pressure wave in the composite.
//!
//! Two ways to draw, chosen per host (fab and Stage need nothing):
//! * **In the scene pass** (the default): particles and smoke clouds join
//!   the late transparent layer, hardware depth-tested, without the soft
//!   fade.
//! * **In their own pass** (`Renderer::set_vfx_pass(true)` + `run_vfx`
//!   after the scene pass): drawn over the finished scene target while
//!   sampling its depth, so every particle fades softly into what it
//!   touches and a cloud's march stops at the surface behind it. The
//!   sandbox opts in.

pub mod atlas;
pub mod shader;

pub use shader::{DrawSceneVfx, DrawSceneVfxDecal};

use crate::lightmap::LmLight;
use crate::particles::{ParticleInstance, VfxDecalInstance, VfxShockwave, BOUNCE_FRICTION, BOUNCE_RESTITUTION};
use crate::smoke::{DrawSceneSmoke, SmokeVolume};
use makepad_draw::*;
use makepad_draw::makepad_platform::thread::{Class, FrameJob};

/// Everything the VFX lanes keep between frames.
#[derive(Default)]
pub(crate) struct VfxState {
    /// This frame's burst / explicit records (host-set, then consumed).
    pub records: Vec<ParticleInstance>,
    pub decals: Vec<VfxDecalInstance>,
    /// Evaluate particles on the CPU instead of in the vertex shader.
    pub cpu_sim: bool,
    /// The host draws particles in their own pass after the scene.
    pub pass_enabled: bool,
    /// Set by `draw_scene_full` when it left this frame's particles for the
    /// pass; `run_vfx` consumes it.
    pub pending: Option<VfxFrame>,
    pub draw_scene: Option<Box<DrawSceneVfx>>,
    pub draw_pass: Option<Box<DrawSceneVfx>>,
    pub draw_decal: Option<Box<DrawSceneVfxDecal>>,
    /// The particle sheets built so far, by quads per instance.
    pub sheets: Vec<(usize, Geometry)>,
    pub atlas: Option<Texture>,
    pub atlas_job: Option<FrameJob<Vec<u32>>>,
    pub placeholder: Option<Texture>,
    pub pass: Option<(DrawPass, DrawList)>,
    pub gpu_ms: f64,
    gpu_log: (u32, f64),
    /// Log the mean pass GPU time every 120 frames (`HostSettings::vfx_stats`).
    pub stats: bool,
    /// Scratch: (sort key, chunk) of this frame.
    pub chunks: Vec<(f32, ParticleInstance)>,
    /// This frame's effect plumes (set_vfx), drawn with the host's smoke
    /// clouds and consumed.
    pub plumes: Vec<SmokeVolume>,
    /// This frame's pressure waves (set_vfx), consumed by the draw that
    /// projects them.
    pub shockwaves: Vec<VfxShockwave>,
    /// The strongest pressure wave on screen, as `DrawSceneTexture::shockwave`
    /// takes it (zero = none).
    pub shockwave: Vec4f,
    /// The smoke clouds' draw in the separate pass.
    pub smoke_pass: Option<Box<DrawSceneSmoke>>,
    /// Scratch: (distance, cloud) of this frame, far to near.
    pub smoke_order: Vec<(f32, SmokeVolume)>,
}

/// What `draw_scene_full` saw, for the separate pass.
#[derive(Clone, Copy)]
pub(crate) struct VfxFrame {
    pub scene: SceneState3D,
    pub stage: Mat4f,
    pub light: VfxLight,
    pub scale: f32,
    /// The lights that reach this frame's effects.
    pub locals: VfxLocalLights,
}

/// The frame's light as the VFX shaders take it.
#[derive(Clone, Copy)]
pub(crate) struct VfxLight {
    pub dir: Vec3f,
    pub sun: Vec3f,
    pub sky: Vec3f,
    pub fog: Vec3f,
    pub fog_density: f32,
    pub lin: [f32; 4],
}

/// How many of the frame's lights reach the effects' shaders
/// (`mod.draw.VfxFlashLights`, smoke.rs).
pub(crate) const VFX_LIGHTS: usize = 4;

/// The frame's lights that reach the effects, strongest first: what lights
/// smoke, dust and debris besides the sun — a blast's own flash above all.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct VfxLocalLights {
    /// xyz position, w 1 / radius.
    pub pos: [[f32; 4]; VFX_LIGHTS],
    /// rgb colour in the lane's units.
    pub color: [[f32; 4]; VFX_LIGHTS],
    pub count: usize,
}

impl VfxLocalLights {
    /// Rank `lights` by what each delivers to the box `bounds` around the
    /// effects (its luminance through the lamps' `(1 - d/r)²` falloff to
    /// the box's nearest point) and keep the strongest. Per frame:
    /// O(lights), no allocation.
    pub fn pick(lights: &[LmLight], bounds: Option<(Vec3f, Vec3f)>) -> Self {
        let mut out = Self::default();
        let Some((lo, hi)) = bounds else { return out };
        let mut best = [(0.0f32, 0usize); VFX_LIGHTS];
        for (i, l) in lights.iter().enumerate() {
            if !(l.radius > 0.0 && l.radius.is_finite()) {
                continue;
            }
            let near = vec3f(l.pos.x.clamp(lo.x, hi.x), l.pos.y.clamp(lo.y, hi.y), l.pos.z.clamp(lo.z, hi.z));
            let fade = (1.0 - (near - l.pos).length() / l.radius).max(0.0);
            let score = (0.2126 * l.color.x + 0.7152 * l.color.y + 0.0722 * l.color.z) * fade * fade;
            if !(score > 0.0 && score.is_finite()) {
                continue;
            }
            let Some(slot) = best.iter().position(|b| score > b.0) else { continue };
            best.copy_within(slot..VFX_LIGHTS - 1, slot + 1);
            best[slot] = (score, i);
        }
        for &(_, i) in best.iter().take_while(|b| b.0 > 0.0) {
            let l = &lights[i];
            out.pos[out.count] = [l.pos.x, l.pos.y, l.pos.z, 1.0 / l.radius];
            out.color[out.count] = [l.color.x, l.color.y, l.color.z, 0.0];
            out.count += 1;
        }
        out
    }

    pub fn bind(&self, cx: &mut Cx, dv: &mut DrawVars) {
        for (i, (pos, color)) in [
            (live_id!(vfx_lpos0), live_id!(vfx_lcol0)),
            (live_id!(vfx_lpos1), live_id!(vfx_lcol1)),
            (live_id!(vfx_lpos2), live_id!(vfx_lcol2)),
            (live_id!(vfx_lpos3), live_id!(vfx_lcol3)),
        ]
        .into_iter()
        .enumerate()
        {
            dv.set_uniform(cx, pos, &self.pos[i]);
            dv.set_uniform(cx, color, &self.color[i]);
        }
        dv.set_uniform(cx, live_id!(vfx_lcount), &[self.count as f32]);
    }
}

/// The box around this frame's effects: every burst's reach and every
/// smoke cloud. None without any.
pub(crate) fn effects_bounds<'a>(
    records: &[ParticleInstance],
    clouds: impl Iterator<Item = &'a SmokeVolume>,
) -> Option<(Vec3f, Vec3f)> {
    let spheres = records
        .iter()
        .map(|r| (vec3f(r.origin.x, r.origin.y, r.origin.z), record_radius(r)))
        .chain(clouds.map(|c| (c.center, c.radius)));
    spheres.fold(None, |acc, (c, r)| {
        let (lo, hi) = (c - Vec3f::all(r), c + Vec3f::all(r));
        Some(match acc {
            None => (lo, hi),
            Some((a, b)) => (
                vec3f(a.x.min(lo.x), a.y.min(lo.y), a.z.min(lo.z)),
                vec3f(b.x.max(hi.x), b.y.max(hi.y), b.z.max(hi.z)),
            ),
        })
    })
}

/// `DrawSceneVfx::vfx_ctl`: x = 1 when the atlas is resident, yzw the
/// floor bounce `eval_particle` uses (restitution base and spread, the
/// share of speed along the floor kept).
pub(crate) fn vfx_ctl(atlas_on: bool) -> [f32; 4] {
    [if atlas_on { 1.0 } else { 0.0 }, BOUNCE_RESTITUTION.0, BOUNCE_RESTITUTION.1, BOUNCE_FRICTION]
}

/// The largest picture shift a pressure wave makes, in view heights.
const SHOCKWAVE_MAX_SHIFT: f32 = 0.006;

/// The strongest of `waves` on screen, as `DrawSceneTexture::shockwave`
/// takes it: uv centre, ring radius and picture shift in view heights. A
/// ring's shift grows with its size on screen (a far blast barely bends the
/// view) up to [`SHOCKWAVE_MAX_SHIFT`]. Zero when none is in front of the
/// camera.
pub(crate) fn shockwave_on_screen(waves: &[VfxShockwave], view: &Mat4f, projection: &Mat4f, stage: &Mat4f) -> Vec4f {
    let to_view = Mat4f::mul(view, stage);
    let unit = to_view.transform_vec4(vec4(1.0, 0.0, 0.0, 0.0));
    let scale = vec3f(unit.x, unit.y, unit.z).length();
    let mut best = Vec4f::default();
    for w in waves {
        let v = to_view.transform_vec4(vec4(w.center.x, w.center.y, w.center.z, 1.0));
        if v.z > -0.05 || !(w.strength > 0.0) {
            continue;
        }
        let clip = projection.transform_vec4(v);
        let (u, t) = (clip.x / clip.w * 0.5 + 0.5, 0.5 - clip.y / clip.w * 0.5);
        let radius = w.radius * scale * projection.v[5] * 0.5 / -v.z;
        let aspect = (projection.v[5] / projection.v[0]).abs().max(1.0e-3);
        let outside = |c: f32, r: f32| c < -r || c > 1.0 + r;
        if !radius.is_finite() || outside(u, radius / aspect) || outside(t, radius) {
            continue;
        }
        let shift = w.strength * (radius * 0.12).min(SHOCKWAVE_MAX_SHIFT);
        if shift > best.w {
            best = vec4(u, t, radius, shift);
        }
    }
    best
}

impl VfxState {
    /// What the frame's per-frame effect lists hold is gone (a realm
    /// boundary): the next host frame refills them.
    pub fn clear_frame(&mut self) {
        self.records.clear();
        self.decals.clear();
        self.plumes.clear();
        self.shockwaves.clear();
        self.shockwave = Vec4f::default();
    }

    /// The shared particle sheets: `n` quads (a burst sheet, or 1 for
    /// explicit particles) in the CubeVertex layout, `geom_id` = the quad's
    /// index in the sheet.
    pub fn sheet_geometry(&mut self, cx: &mut Cx, n: usize) -> GeometryId {
        if let Some((_, g)) = self.sheets.iter().find(|(quads, _)| *quads == n) {
            return g.geometry_id();
        }
        let mut vertices: Vec<f32> = Vec::with_capacity(n * 4 * 12);
        let mut indices: Vec<u32> = Vec::with_capacity(n * 6);
        for i in 0..n {
            let base = (i * 4) as u32;
            for (qx, qy) in [(-0.5f32, -0.5f32), (0.5, -0.5), (0.5, 0.5), (-0.5, 0.5)] {
                // geom_pos(3), geom_id(1), geom_normal(3), geom_pad(1),
                // geom_uv(2), tail_pad(2) — the spark-sheet layout.
                vertices.extend_from_slice(&[qx, qy, 0.0, i as f32, 0.0, 0.0, 1.0, 0.0, qx + 0.5, 0.5 - qy, 0.0, 0.0]);
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        let geometry = Geometry::new(cx);
        geometry.update(cx, indices, vertices);
        let id = geometry.geometry_id();
        self.sheets.push((n, geometry));
        id
    }

    /// The flipbook atlas once it has been generated (kicked off on first
    /// use, on a worker thread), else a 1×1 placeholder and `false`.
    pub fn atlas_texture(&mut self, cx: &mut Cx) -> (Texture, bool) {
        if self.atlas.is_none() {
            if self.atlas_job.is_none() {
                let pool = cx.task_pool();
                let worker = pool.clone();
                let job = pool.submit_stepped_frame_job(Class::Visible, move || atlas::build_job(worker, atlas::CELL));
                self.atlas_job = match job {
                    Ok(job) => Some(job),
                    Err(error) => {
                        log!("VFX atlas: {error}, using inline frames");
                        let worker = pool.clone();
                        pool.with_inline_frame_jobs().submit_stepped_frame_job(Class::Visible, move || atlas::build_job(worker, atlas::CELL)).ok()
                    }
                };
            }
            if let Some(result) = self.atlas_job.as_mut().and_then(FrameJob::try_take) {
                self.atlas_job = None;
                let texels = match result {
                    Ok(data) => data,
                    Err(error) => {
                        log!("VFX atlas: {error}");
                        return (self.placeholder_texture(cx), false);
                    }
                };
                self.atlas = Some(Texture::new_with_format(
                    cx,
                    TextureFormat::VecMipBGRAu8_32 {
                        width: atlas::ATLAS_SIZE,
                        height: atlas::ATLAS_SIZE,
                        data: Some(texels.into()),
                        max_level: Some(atlas::ATLAS_MIPS),
                        wrap: TextureWrap::ClampToEdge,
                        updated: TextureUpdated::Full,
                    },
                ));
            }
        }
        if let Some(t) = &self.atlas {
            return (t.clone(), true);
        }
        (self.placeholder_texture(cx), false)
    }

    /// A 1×1 clear texture for slots a draw binds but does not read.
    pub fn placeholder_texture(&mut self, cx: &mut Cx) -> Texture {
        self.placeholder
            .get_or_insert_with(|| {
                Texture::new_with_format(
                    cx,
                    TextureFormat::VecBGRAu8_32 { width: 1, height: 1, data: Some(vec![0]), updated: TextureUpdated::Full },
                )
            })
            .clone()
    }

    pub fn note_gpu_ms(&mut self, ms: f64) {
        self.gpu_ms = ms;
        if self.stats {
            self.gpu_log.0 += 1;
            self.gpu_log.1 += ms;
            if self.gpu_log.0 >= 120 {
                log!("vfx pass GPU: mean {:.3} ms over {} frames", self.gpu_log.1 / self.gpu_log.0 as f64, self.gpu_log.0);
                self.gpu_log = (0, 0.0);
            }
        }
    }
}

/// A conservative bounding radius of a burst record around its origin.
pub(crate) fn record_radius(r: &ParticleInstance) -> f32 {
    if r.is_explicit() {
        return r.size.x.max(r.size.y) + r.look.z * vec3f(r.dir.x, r.dir.y, r.dir.z).length();
    }
    let t = r.end();
    let k = r.size.w.max(0.001);
    // Flight under drag is bounded by v0/k; gravity adds ½gt² at most.
    let flight = (r.life.w / k).min(r.life.w * t) + 0.5 * r.size.z.abs() * t * t;
    let path = vec3f(r.path.x, r.path.y, r.path.z).length() * r.path.w
        + vec3f(r.inherit.x, r.inherit.y, r.inherit.z).length() * t;
    flight + path + r.extra.x + r.extra2.z + r.size.x.max(r.size.y) * 1.25
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::particles::eval_particle;

    #[test]
    fn the_shader_bounces_with_the_cpu_constants() {
        let ctl = vfx_ctl(true);
        assert_eq!(ctl, [1.0, BOUNCE_RESTITUTION.0, BOUNCE_RESTITUTION.1, BOUNCE_FRICTION]);
        assert_eq!(vfx_ctl(false)[0], 0.0);
        // The bounce keeps less than it had and never pushes off the floor
        // harder than it landed.
        assert!(BOUNCE_RESTITUTION.0 > 0.0 && BOUNCE_RESTITUTION.0 + BOUNCE_RESTITUTION.1 < 1.0);
        assert!(BOUNCE_FRICTION > 0.0 && BOUNCE_FRICTION < 1.0);
    }

    #[test]
    fn the_lights_reaching_the_effects_win_brightest_first() {
        let lamp = |x: f32, power: f32, radius: f32| LmLight::omni(vec3f(x, 1.0, 0.0), Vec3f::all(power), radius);
        let lights = [
            lamp(0.0, 1.0, 5.0),
            lamp(100.0, 50.0, 10.0), // bright but nowhere near
            lamp(1.0, 8.0, 20.0),    // a blast's flash
            lamp(2.0, 2.0, 6.0),
            lamp(-2.0, 0.5, 6.0),
            lamp(3.0, 0.3, 6.0),
        ];
        let around = Some((vec3f(-1.0, 0.0, -1.0), vec3f(1.0, 2.0, 1.0)));
        let picked = VfxLocalLights::pick(&lights, around);
        assert_eq!(picked.count, VFX_LIGHTS);
        assert_eq!(picked.pos[0], [1.0, 1.0, 0.0, 1.0 / 20.0], "the flash first");
        assert!(picked.pos[..picked.count].iter().all(|p| p[0] < 50.0), "a light that cannot reach is never picked");
        assert_eq!(VfxLocalLights::pick(&lights, None).count, 0, "no effects, no lights");
        assert_eq!(VfxLocalLights::pick(&[], around).count, 0);
    }

    #[test]
    fn a_pressure_wave_lands_on_screen_where_the_blast_is() {
        let view = Mat4f::look_at(vec3f(0.0, 1.0, 10.0), vec3f(0.0, 1.0, 0.0), vec3f(0.0, 1.0, 0.0));
        let projection = Mat4f::perspective(60.0, 16.0 / 9.0, 0.1, 500.0);
        let wave = |center: Vec3f| VfxShockwave { center, radius: 2.0, strength: 1.0 };
        let on = shockwave_on_screen(&[wave(vec3f(0.0, 1.0, 0.0))], &view, &projection, &Mat4f::identity());
        assert!((on.x - 0.5).abs() < 1.0e-3 && (on.y - 0.5).abs() < 1.0e-3, "centred: {on:?}");
        assert!(on.z > 0.05 && on.z < 0.5 && on.w > 0.0 && on.w <= SHOCKWAVE_MAX_SHIFT);
        // Farther away, smaller and weaker; behind the camera, nothing.
        let far = shockwave_on_screen(&[wave(vec3f(0.0, 1.0, -60.0))], &view, &projection, &Mat4f::identity());
        assert!(far.z < on.z && far.w < on.w);
        let both = shockwave_on_screen(&[wave(vec3f(0.0, 1.0, -60.0)), wave(vec3f(0.0, 1.0, 0.0))], &view, &projection, &Mat4f::identity());
        assert_eq!(both, on, "the strongest on screen wins");
        assert_eq!(shockwave_on_screen(&[wave(vec3f(0.0, 1.0, 20.0))], &view, &projection, &Mat4f::identity()), Vec4f::default());
    }

    #[test]
    fn bounds_cover_every_burst_and_cloud() {
        let mut ps = crate::particles::ParticleSystem::default();
        ps.apply(&[crate::particles::ParticleRequest::Vfx(crate::particles::VfxRequest::named("explosion", vec3f(5.0, 0.0, 0.0)))]);
        ps.step(0.1, &|_| None);
        let records = ps.instances();
        let clouds: Vec<_> = ps.smoke_volumes().collect();
        let (lo, hi) = effects_bounds(&records, clouds.iter()).unwrap();
        for r in &records {
            for i in 0..r.count() {
                if let Some(p) = eval_particle(r, i) {
                    assert!(p.pos.x >= lo.x && p.pos.y >= lo.y && p.pos.z >= lo.z && p.pos.x <= hi.x && p.pos.y <= hi.y && p.pos.z <= hi.z);
                }
            }
        }
        assert!(clouds.iter().all(|c| c.center.y + c.radius <= hi.y));
        assert!(effects_bounds(&[], std::iter::empty()).is_none());
    }
}
