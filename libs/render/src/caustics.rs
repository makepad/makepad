//! The projected-grid caustic tile of the cookie atlas (cookies.rs).
//!
//! A grid laid over the water's surface around the eye (`GRID_CELLS` a
//! side) takes the water's own swell (the WaterWaves the surface displaces
//! by: one wave source of truth), bends the sun's ray through each vertex's
//! normal and follows it to a receiver plane: refracted to `DEPTH_A` and
//! `DEPTH_B` below the still level (red and green), reflected up to
//! `CEILING` above it (blue). Each triangle lands on the tile carrying the
//! light its surface area caught: the texel's irradiance is that area over
//! the area it lands on (the screen derivatives of the source position),
//! capped at `PEAK`, summed additively. Flat water lands everywhere at 1;
//! the tile stores a quarter of it, so an RGBA8 target holds focus up to 4
//! on every backend, WebGL2 included.
//!
//! The pass renders the whole atlas: the static cookies copied first, the
//! grid's three layers over the caustic tile, the levels rebuilt after. The
//! lit lanes then read it through the atlas's slot (no slot of its own):
//! the sun under the level is focused by `caustic_gain`, and what faces back
//! down the mirrored sun above it takes `cookie_lift`.

use crate::cookies::{CausticLink, ATLAS, CAUSTIC_SPAN};
use makepad_draw::*;

/// Grid cells a side over the tile.
pub const GRID_CELLS: usize = 160;
/// Metres a side of the tile around the eye.
pub const TILE: f32 = 24.0;
/// The tile moves in steps of this many metres.
const SNAP: f32 = TILE / 8.0;
/// The grid reaches this share of the tile past each edge, so bent rays
/// still cover it.
pub const MARGIN: f32 = 0.1;
/// Receiver planes: metres below the level (red, green), above it (blue).
pub const DEPTH_A: f32 = 1.0;
pub const DEPTH_B: f32 = 4.0;
pub const CEILING: f32 = 2.5;
/// The most a texel may focus (the target stores a quarter: 1 at PEAK).
pub const PEAK: f32 = 4.0;
/// Air to water.
const ETA: f32 = 1.0 / 1.333;

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawCookieCopy {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawCausticGrid {
    #[deref]
    pub draw_super: DrawQuad,
    /// The receiver plane's distance (m), the layer (0, 1 refracted; 2
    /// reflected) and the flat water's mean ray offset to it (x, z).
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub caustic_layer: Vec4f,
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    // The static cookies into the target, as they are.
    mod.draw.DrawCookieCopy = mod.std.set_type_default() do #(DrawCookieCopy::script_shader(vm)){
        ..mod.draw.DrawQuad,
        color_format: @Bgra8NoBlend
        alpha_blend: false
        source: texture_2d(float)
        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }
        pixel: fn() -> vec4 {
            return self.source.sample_nearest(self.pos)
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }

    // One layer of the grid (caustic_layer), added into the tile.
    mod.draw.DrawCausticGrid = mod.std.set_type_default() do #(DrawCausticGrid::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.WaterWaves,
        // The tile: (x0, z0, side m, the sim's time)
        caustic_tile: uniform(vec4(0.0, 0.0, 24.0, 0.0))
        // Toward the sun (unit) and the grid's cell (m: the waves it can show)
        caustic_sun: uniform(vec4(0.0, 1.0, 0.0, 0.2))
        // The tile in the atlas: (u0, v0, side) and texels per square metre.
        caustic_atlas: uniform(vec4(0.0, 0.0, 0.5, 1.0))
        v_src: varying(vec2f)
        v_tile: varying(vec2f)
        vertex: fn() {
            let span = self.caustic_tile.z
            let margin = #(crate::caustics::MARGIN_F)
            let g = self.geom.pos * (1.0 + 2.0 * margin) - vec2(margin, margin)
            let src = self.caustic_tile.xy + g * span - self.caustic_layer.zw
            let s = self.swell(src, self.caustic_tile.w, self.caustic_sun.w)
            let n = normalize(vec3(0.0 - s.y, 1.0, 0.0 - s.z))
            let d = vec3(0.0, 0.0, 0.0) - self.caustic_sun.xyz
            let cosi = 0.0 - dot(n, d)
            // Up off the surface to the ceiling, or bent down into the water.
            var dir = d + n * (2.0 * cosi)
            var reach = (self.caustic_layer.x - s.x) / max(dir.y, 0.05)
            if self.caustic_layer.y < 1.5 {
                let eta = #(crate::caustics::ETA_F)
                let k = 1.0 - eta * eta * (1.0 - cosi * cosi)
                dir = d * eta + n * (eta * cosi - sqrt(max(k, 0.0)))
                reach = (self.caustic_layer.x + s.x) / max(0.0 - dir.y, 0.05)
            }
            let uv = (src + dir.xz * reach - self.caustic_tile.xy) / span
            self.v_src = src
            self.v_tile = uv
            let at = self.caustic_atlas.xy + uv * self.caustic_atlas.z
            self.pos = at
            self.world = vec4(at.x, at.y, 0.0, 1.0)
            self.vertex_pos = vec4(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0.0, 1.0)
        }
        pixel: fn() -> vec4 {
            // The surface area whose light lands on this texel, over the
            // texel's: the source position's screen derivatives.
            let a = dFdx(self.v_src)
            let b = dFdy(self.v_src)
            let focus = min(abs(a.x * b.y - a.y * b.x) * self.caustic_atlas.w, #(crate::caustics::PEAK_F))
            let inside = step(0.0, self.v_tile.x) * step(self.v_tile.x, 1.0) * step(0.0, self.v_tile.y) * step(self.v_tile.y, 1.0)
            let c = self.caustic_layer.y
            let mask = vec3(1.0 - step(0.5, c), step(0.5, c) * (1.0 - step(1.5, c)), step(1.5, c))
            // Additive: alpha 0 over the premultiplied blend.
            return vec4(mask * (focus * 0.25 * inside), 0.0)
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }
}

pub const MARGIN_F: f64 = MARGIN as f64;
pub const ETA_F: f64 = ETA as f64;
pub const PEAK_F: f64 = PEAK as f64;

/// The tile around `eye` on water at `level`: (x0, z0, 1 / side, level),
/// in `SNAP` steps.
pub fn caustic_rect(eye: Vec3f, level: f32) -> [f32; 4] {
    let start = |x: f32| (x / SNAP).floor() * SNAP - TILE * 0.5;
    [start(eye.x), start(eye.z), 1.0 / TILE, level]
}

/// The sun's ray down off flat water, refracted (`refract`) or mirrored up.
fn flat_ray(toward: Vec3f, refract: bool) -> Vec3f {
    let d = vec3f(-toward.x, -toward.y, -toward.z);
    let cosi = toward.y;
    if !refract {
        return vec3f(d.x, -d.y, d.z);
    }
    let k = 1.0 - ETA * ETA * (1.0 - cosi * cosi);
    vec3f(d.x * ETA, d.y * ETA - (ETA * cosi - k.max(0.0).sqrt()), d.z * ETA)
}

/// A layer's receiver distance, index and flat water's mean offset to it:
/// the grid draws shifted back by that, so its light lands on the tile.
pub fn caustic_layers(toward: Vec3f) -> [[f32; 4]; 3] {
    let down = flat_ray(toward, true);
    let up = flat_ray(toward, false);
    let shift = |dir: Vec3f, reach: f32| [dir.x * reach, dir.z * reach];
    let a = shift(down, DEPTH_A / (-down.y).max(0.05));
    let b = shift(down, DEPTH_B / (-down.y).max(0.05));
    let c = shift(up, CEILING / up.y.max(0.05));
    [[DEPTH_A, 0.0, a[0], a[1]], [DEPTH_B, 1.0, b[0], b[1]], [CEILING, 2.0, c[0], c[1]]]
}

/// The water's own Fresnel reflectance of the sun (Schlick, water's F0).
pub fn water_fresnel(toward: Vec3f) -> f32 {
    let c = toward.y.clamp(0.0, 1.0);
    0.02 + 0.98 * (1.0 - c).powi(5)
}

/// Whether `volume` throws caustics the eye at `eye` can see: clear water
/// with a caustic strength, drawn from its box or as the sea (a Sierra
/// river and a mesh liquid keep the water shader's own).
pub fn casts(volume: &makepad_scene::WaterSurface, eye: Vec3f) -> bool {
    let near = |lo: f32, hi: f32, x: f32| x >= lo - TILE * 0.5 && x <= hi + TILE * 0.5;
    volume.draw_sheet && volume.mesh.is_none() && volume.sierra.is_none() && volume.look.caustics > 0.0 && volume.look.glow == [0.0; 3]
        && (volume.unbounded || (near(volume.min.x, volume.max.x, eye.x) && near(volume.min.z, volume.max.z, eye.z)))
}

/// What one frame's caustics are cast from.
pub struct CausticFrame<'a> {
    /// Toward the sun (unit, above the horizon).
    pub toward: Vec3f,
    /// The tile (`caustic_rect`) the lanes read this frame.
    pub rect: [f32; 4],
    /// The sim's time of the swell.
    pub time: f32,
    /// The volume's caustic strength (SeaLook::caustics).
    pub strength: f32,
    /// The static cookies the target starts from.
    pub atlas: Option<&'a Texture>,
    pub scene_time: Option<f32>,
}

struct CausticGpu {
    pass: DrawPass,
    list: DrawList,
    copy: Box<DrawCookieCopy>,
    grid: Box<DrawCausticGrid>,
    geometry: Geometry,
    target: Texture,
}

/// The pass that writes the caustic tile (renderer/water.rs runs it for the
/// main view's water).
#[derive(Default)]
pub struct CausticPass {
    gpu: Option<CausticGpu>,
    drawing: Option<u64>,
}

/// The grid as QuadVertex positions (0..1 a side) and its triangles.
fn grid_geometry(cells: usize) -> (Vec<u32>, Vec<f32>) {
    let side = cells + 1;
    let mut vertices = Vec::with_capacity(side * side * 2);
    for j in 0..side {
        for i in 0..side {
            vertices.extend_from_slice(&[i as f32 / cells as f32, j as f32 / cells as f32]);
        }
    }
    let mut indices = Vec::with_capacity(cells * cells * 6);
    let at = |i: usize, j: usize| (j * side + i) as u32;
    for j in 0..cells {
        for i in 0..cells {
            indices.extend_from_slice(&[at(i, j), at(i + 1, j), at(i, j + 1), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1)]);
        }
    }
    (indices, vertices)
}

impl CausticPass {
    /// Whether this is the drawing's first cast (a drawing's later views
    /// keep its tile).
    pub(crate) fn first_in(&mut self, drawing: u64) -> bool {
        self.drawing.replace(drawing) != Some(drawing)
    }

    /// Record this frame's tile into the atlas target: `bind` puts the
    /// water's swell (and its seabed stand-in) on the grid. None until the
    /// grid's shader is ready.
    pub(crate) fn record(&mut self, cx: &mut CxDraw, frame: CausticFrame<'_>, bind: impl FnOnce(&Cx, &mut DrawVars)) -> Option<CausticLink> {
        if self.gpu.is_none() {
            let (copy, grid) = cx.try_with_vm(|vm| {
                (Box::new(DrawCookieCopy::script_new_with_default(vm)), Box::new(DrawCausticGrid::script_new_with_default(vm)))
            })?;
            let target = Texture::new_with_format(cx.cx, TextureFormat::RenderBGRAu8 {
                size: TextureSize::Fixed { width: ATLAS, height: ATLAS }, initial: true,
            });
            target.set_render_mips(cx.cx, true);
            let geometry = Geometry::new(cx.cx);
            let (indices, vertices) = grid_geometry(GRID_CELLS);
            geometry.update(cx.cx, indices, vertices);
            self.gpu = Some(CausticGpu {
                pass: crate::renderer::new_scene_pass(cx.cx, "caustics", frame.scene_time),
                list: DrawList::new(cx.cx),
                copy, grid, geometry, target,
            });
        }
        let g = self.gpu.as_mut().unwrap();
        let toward = frame.toward;
        let span = TILE;
        let px = CAUSTIC_SPAN as f32 * ATLAS as f32 / span;
        let dv = &mut g.grid.draw_vars;
        dv.ensure_compiled(cx.cx);
        g.copy.draw_vars.ensure_compiled(cx.cx);
        bind(cx.cx, dv);
        dv.set_uniform(cx.cx, live_id!(caustic_tile), &[frame.rect[0], frame.rect[1], span, frame.time]);
        dv.set_uniform(cx.cx, live_id!(caustic_sun), &[toward.x, toward.y, toward.z, span * (1.0 + 2.0 * MARGIN) / GRID_CELLS as f32]);
        dv.set_uniform(cx.cx, live_id!(caustic_atlas), &[0.0, 0.0, CAUSTIC_SPAN as f32, px * px]);
        g.grid.draw_vars.geometry_id = Some(g.geometry.geometry_id());
        if let Some(atlas) = frame.atlas {
            crate::fast_gi::bind_texture(cx.cx, &mut g.copy.draw_vars, live_id!(source), atlas);
        }
        let size = dvec2(ATLAS as f64, ATLAS as f64);
        let mut cx2 = Cx2d::new(cx);
        cx2.make_child_pass(&g.pass);
        cx2.begin_pass(&g.pass, Some(1.0));
        g.pass.set_size(cx2.cx, size);
        g.pass.set_own_time(cx2.cx, frame.scene_time);
        g.pass.clear_color_textures(cx2.cx);
        g.pass.set_color_texture(cx2.cx, &g.target, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
        let ready = g.grid.draw_vars.draw_shader_id.is_some_and(|id| cx2.draw_shader_ready_here(id))
            && (frame.atlas.is_none() || g.copy.draw_vars.draw_shader_id.is_some_and(|id| cx2.draw_shader_ready_here(id)));
        g.list.begin_always(&mut cx2);
        cx2.begin_root_turtle(size, Layout::flow_overlay());
        if frame.atlas.is_some() {
            g.copy.draw_abs(&mut cx2, Rect { pos: dvec2(0.0, 0.0), size });
        }
        for layer in caustic_layers(toward) {
            g.grid.caustic_layer = vec4(layer[0], layer[1], layer[2], layer[3]);
            g.grid.draw_abs(&mut cx2, Rect { pos: dvec2(0.0, 0.0), size });
        }
        cx2.end_pass_sized_turtle();
        g.list.end(&mut cx2);
        cx2.end_pass(&g.pass);
        ready.then(|| CausticLink {
            target: g.target.clone(),
            rect: frame.rect,
            ctl: [1.0, DEPTH_A, DEPTH_B, CEILING],
            look: [frame.strength.clamp(0.0, 1.0), water_fresnel(toward), 0.0, 0.0],
        })
    }
}

/// CPU twin of WaterWaves `swell`: (height, dh/dx, dh/dz) at `p`.
#[cfg(test)]
fn swell(waves: &[makepad_scene::WaterWave], p: [f32; 2], t: f32, f: f32) -> [f32; 3] {
    let mut acc = [0.0f32; 3];
    for w in waves {
        let phase = w.k * (w.dir_x * p[0] + w.dir_z * p[1]) - w.omega * t + w.phase;
        let env = if w.group > 0.0 { let e = 0.5 + 0.5 * (phase / w.group).cos(); e * e } else { 1.0 };
        let fade = (2.0 - w.k * f / 0.785_398_2).clamp(0.0, 1.0);
        let slope = w.amp * env * phase.cos() * w.k;
        acc[0] += w.amp * env * phase.sin() * fade;
        acc[1] += slope * w.dir_x * fade;
        acc[2] += slope * w.dir_z * fade;
    }
    acc
}

/// CPU twin of DrawCausticGrid's vertex: where the ray through grid source
/// `src` lands on `layer`'s plane.
#[cfg(test)]
fn land(waves: &[makepad_scene::WaterWave], toward: Vec3f, layer: [f32; 4], src: [f32; 2], t: f32, f: f32) -> [f32; 2] {
    let s = swell(waves, src, t, f);
    let n = vec3f(-s[1], 1.0, -s[2]).normalize();
    let d = vec3f(-toward.x, -toward.y, -toward.z);
    let cosi = -n.dot(d);
    let (dir, reach) = if layer[1] < 1.5 {
        let k = 1.0 - ETA * ETA * (1.0 - cosi * cosi);
        let dir = d * ETA + n * (ETA * cosi - k.max(0.0).sqrt());
        (dir, (layer[0] + s[0]) / (-dir.y).max(0.05))
    } else {
        let dir = d + n * (2.0 * cosi);
        (dir, (layer[0] - s[0]) / dir.y.max(0.05))
    };
    [src[0] + dir.x * reach, src[1] + dir.z * reach]
}

/// The light landing inside the tile, per square metre of it (1: flat
/// water's), over the grid's triangles as the GPU draws them: each carries
/// its surface area's light; and the same with each held to PEAK times its
/// landed area (what the tile stores), and the brightest focus.
#[cfg(test)]
fn tile_irradiance(waves: &[makepad_scene::WaterWave], toward: Vec3f, layer: [f32; 4], rect: [f32; 4], t: f32) -> (f32, f32, f32) {
    let span = 1.0 / rect[2];
    let f = span * (1.0 + 2.0 * MARGIN) / GRID_CELLS as f32;
    let side = GRID_CELLS + 1;
    let mut src = Vec::with_capacity(side * side);
    let mut hit = Vec::with_capacity(side * side);
    for j in 0..side {
        for i in 0..side {
            let g = [i as f32 / GRID_CELLS as f32, j as f32 / GRID_CELLS as f32].map(|g| g * (1.0 + 2.0 * MARGIN) - MARGIN);
            let s = [rect[0] + g[0] * span - layer[2], rect[1] + g[1] * span - layer[3]];
            src.push(s);
            hit.push(land(waves, toward, layer, s, t, f));
        }
    }
    let area = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() * 0.5;
    let (mut light, mut held, mut peak) = (0.0f64, 0.0f64, 0.0f32);
    for j in 0..GRID_CELLS {
        for i in 0..GRID_CELLS {
            let at = |i: usize, j: usize| j * side + i;
            for tri in [[at(i, j), at(i + 1, j), at(i, j + 1)], [at(i + 1, j), at(i + 1, j + 1), at(i, j + 1)]] {
                let landed = area(hit[tri[0]], hit[tri[1]], hit[tri[2]]);
                let caught = area(src[tri[0]], src[tri[1]], src[tri[2]]);
                let mid = [0, 1].map(|k| (hit[tri[0]][k] + hit[tri[1]][k] + hit[tri[2]][k]) / 3.0);
                let inside = (mid[0] - rect[0]) * rect[2];
                let inside_z = (mid[1] - rect[1]) * rect[2];
                if !(0.0..1.0).contains(&inside) || !(0.0..1.0).contains(&inside_z) { continue; }
                let focus = caught / landed.max(1.0e-9);
                peak = peak.max(focus);
                light += caught as f64;
                held += (focus.min(PEAK) * landed) as f64;
            }
        }
    }
    let tile = (span * span) as f64;
    ((light / tile) as f32, (held / tile) as f32, peak)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave(dir: f32, wavelength: f32, amp: f32, phase: f32) -> makepad_scene::WaterWave {
        let k = std::f32::consts::TAU / wavelength;
        makepad_scene::WaterWave { dir_x: dir.cos(), dir_z: dir.sin(), amp, k, omega: (9.81 * k).sqrt(), phase, group: 0.0 }
    }

    #[test]
    fn flat_water_lands_evenly_and_waves_conserve_the_light() {
        let toward = vec3f(0.3, 0.9, 0.2).normalize();
        let rect = caustic_rect(vec3f(3.7, 0.0, -11.2), 0.0);
        for layer in caustic_layers(toward) {
            let (mean, held, peak) = tile_irradiance(&[], toward, layer, rect, 0.0);
            assert!((mean - 1.0).abs() < 0.03 && (mean - held).abs() < 1.0e-4 && (peak - 1.0).abs() < 1.0e-3, "flat water, layer {}: mean {mean} peak {peak}", layer[1]);
        }
        // A gentle swell focuses the light into a network without making or
        // losing any of it; the cap only trims the brightest focus.
        let sea = [wave(0.3, 3.1, 0.012, 0.0), wave(1.7, 2.3, 0.009, 1.1), wave(-0.9, 1.7, 0.005, 2.3)];
        for layer in caustic_layers(toward) {
            let (mean, held, peak) = tile_irradiance(&sea, toward, layer, rect, 1.5);
            assert!((mean - 1.0).abs() < 0.04, "layer {}: the tile's light is conserved, mean {mean}", layer[1]);
            assert!(held <= mean + 1.0e-6 && held > 0.85, "layer {}: the cap trims little, {held} of {mean}", layer[1]);
            assert!(peak > 1.01, "layer {}: the waves focus the light, peak {peak}", layer[1]);
        }
        let deep = tile_irradiance(&sea, toward, caustic_layers(toward)[1], rect, 1.5).2;
        let shallow = tile_irradiance(&sea, toward, caustic_layers(toward)[0], rect, 1.5).2;
        assert!(deep > shallow, "the focus sharpens with depth: {deep} > {shallow}");
    }

    #[test]
    fn the_tile_follows_the_eye_in_steps_and_layers_shift_with_the_sun() {
        let a = caustic_rect(vec3f(0.1, 5.0, 0.1), 2.0);
        assert_eq!(a, caustic_rect(vec3f(SNAP - 0.2, 9.0, 1.0), 2.0), "moving inside a step keeps the tile");
        assert_ne!(a, caustic_rect(vec3f(SNAP + 0.1, 0.0, 0.0), 2.0));
        assert!(a[0] <= 0.1 && a[0] + TILE > 0.1 && a[3] == 2.0);
        // An overhead sun lands straight down and up; a low one far along.
        let high = caustic_layers(vec3f(0.0, 1.0, 0.0));
        assert!(high.iter().all(|l| l[2].abs() < 1.0e-6 && l[3].abs() < 1.0e-6));
        let low = caustic_layers(vec3f(1.0, 1.0, 0.0).normalize());
        assert!(low[0][2] < 0.0 && low[1][2] < low[0][2], "refracted light lands away from the sun, further when deeper");
        assert!(low[2][2] < 0.0, "the mirrored ray runs away from the sun too");
        assert!(water_fresnel(vec3f(0.0, 1.0, 0.0)) < 0.03 && water_fresnel(vec3f(1.0, 0.1, 0.0).normalize()) > 0.3);
        let (indices, vertices) = grid_geometry(4);
        assert_eq!((indices.len(), vertices.len()), (4 * 4 * 6, 5 * 5 * 2));
    }
}
