//! One drifting cloud layer, marched into an octahedral picture of the sky.
//!
//! [`CloudSky`] is the layer as light: noise over a thin shell, lit by the sun
//! through itself. The dome holds it for every direction above the horizon as
//! (light the clouds send, share of the sky behind them they cover), so it goes
//! over any sky, authored, analytic or photographed. The square's border is the
//! horizon, where the layer has faded out: a lookup never crosses a seam.
//!
//! - A dome is marched a few rows a frame ([`SLICES`]) and faded in over the one
//!   before it. Meanwhile the wind and the eye move the lookup ([`shift`]), so the
//!   clouds drift every frame however slowly they are marched.
//! - The sky pass, the reflections' miss and the sun's shadow term read it
//!   (`mod.draw.CloudDome`). The environment's prefilter reads [`CloudSky::seen`],
//!   the same march on its worker.

use makepad_draw::*;
use makepad_scene::CloudLayer;

/// Frames a dome is marched over.
pub const SLICES: usize = 64;
/// Frames a finished dome takes to replace the one before it.
const FADE: f32 = 48.0;
const STEPS: usize = 10;
const OCTAVES: usize = 5;
/// How much of an octave the next one keeps.
const GAIN: f32 = 0.56;
/// The noise between a cloud's edge and its core.
const CORE: f32 = 0.26;
/// The octaves the light's own march reads.
const LIGHT_OCTAVES: usize = 3;
/// The shell's radius (m): how soon the layer bends to the horizon.
const BEND: f32 = 600_000.0;
/// Cell indices are taken from here, so they stay positive.
const CELLS: f32 = 32768.0;
/// The layer fades out between these heights of a direction.
const HORIZON: [f32; 2] = [0.02, 0.16];
/// How far up the layer its picture is taken to stand.
const MIDDLE: f32 = 0.35;
/// A cheap integer hash's factors: x, y, z, then the mix.
pub(crate) const HASH: [u32; 4] = [0x8da6_b343, 0xd816_3841, 0xcb1a_b31f, 0x5bd1_e995];

/// What lights the clouds, in the scene's linear light. `toward` points to the sun.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudLight {
    pub toward: Vec3f,
    pub sun: Vec3f,
    pub sky: Vec3f,
    pub ground: Vec3f,
}

/// The layer at one moment, seen from one place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudSky {
    pub layer: CloudLayer,
    pub light: CloudLight,
    /// Where the eye stands over the drifting noise (x, z).
    pub at: [f32; 2],
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// A direction above the horizon on the dome's square, 0..1.
pub fn dome_uv(d: Vec3f) -> [f32; 2] {
    let s = d.x.abs() + d.y.abs() + d.z.abs();
    let (x, z) = (d.x / s, d.z / s);
    [(x + z) * 0.5 + 0.5, (x - z) * 0.5 + 0.5]
}

/// The unit direction at a place on the dome's square.
pub fn dome_dir(uv: [f32; 2]) -> Vec3f {
    let e = [uv[0] * 2.0 - 1.0, uv[1] * 2.0 - 1.0];
    let (x, z) = ((e[0] + e[1]) * 0.5, (e[0] - e[1]) * 0.5);
    vec3f(x, 1.0 - x.abs() - z.abs(), z).normalize()
}

fn hash(x: f32, y: f32, z: f32) -> f32 {
    let cell = |v: f32| (v + CELLS) as u32;
    let mut h = cell(x).wrapping_mul(HASH[0]) ^ cell(y).wrapping_mul(HASH[1]) ^ cell(z).wrapping_mul(HASH[2]);
    h ^= h >> 13;
    h = h.wrapping_mul(HASH[3]);
    h ^= h >> 15;
    (h & 65535) as f32 / 65535.0
}

fn noise(p: Vec3f) -> f32 {
    let (x, y, z) = (p.x.floor(), p.y.floor(), p.z.floor());
    let ease = |t: f32| t * t * (3.0 - 2.0 * t);
    let (u, v, w) = (ease(p.x - x), ease(p.y - y), ease(p.z - z));
    let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let row = |y: f32, z: f32| mix(hash(x, y, z), hash(x + 1.0, y, z), u);
    mix(mix(row(y, z), row(y + 1.0, z), v), mix(row(y, z + 1.0), row(y + 1.0, z + 1.0), v), w)
}

/// Metres along a ray of slope `up` to the shell `height` above the eye.
fn reach(up: f32, height: f32) -> f32 {
    let c = 2.0 * BEND * height + height * height;
    c / (BEND * up + (BEND * BEND * up * up + c).sqrt())
}

impl CloudSky {
    pub fn new(layer: CloudLayer, light: CloudLight, eye: Vec3f, time: f64) -> Self {
        let layer = layer.sanitized();
        let toward = if light.toward.length() > 1.0e-3 { light.toward.normalize() } else { vec3f(0.0, 1.0, 0.0) };
        // Whole seconds of drift in f64: a long session keeps its fractions.
        let at = [(eye.x as f64 - layer.wind[0] as f64 * time) as f32, (eye.z as f64 - layer.wind[1] as f64 * time) as f32];
        Self { layer, light: CloudLight { toward, ..light }, at }
    }

    fn threshold(&self) -> f32 { 0.76 - 0.5 * self.layer.coverage }

    /// Extinction per metre at `up` metres above the eye, `x`, `z` across.
    fn density(&self, p: Vec3f, octaves: usize) -> f32 {
        let h = (p.y - self.layer.altitude) / self.layer.thickness;
        let profile = smoothstep(0.0, 0.14, h) * (1.0 - smoothstep(0.45, 1.0, h));
        if profile <= 0.0 { return 0.0; }
        let mut q = p * (1.0 / self.layer.scale);
        let (mut n, mut gain, mut sum) = (0.0, 0.5, 0.0);
        for _ in 0..octaves {
            n += gain * noise(q);
            sum += gain;
            gain *= GAIN;
            q = q * 2.03 + vec3f(17.1, 3.7, 9.2);
        }
        let body = (n / sum - self.threshold() - (1.0 - profile) * 0.2) / CORE;
        self.layer.density * body.clamp(0.0, 1.0)
    }

    /// The light the clouds send along unit `d` from above, and the share of
    /// what is behind them they cover.
    pub fn seen(&self, d: Vec3f) -> [f32; 4] {
        let fade = smoothstep(HORIZON[0], HORIZON[1], d.y);
        if fade <= 0.0 || !self.layer.visible() { return [0.0; 4]; }
        let l = &self.layer;
        let near = reach(d.y, l.altitude);
        let far = reach(d.y, l.altitude + l.thickness).min(near + l.thickness * 6.0);
        let step = (far - near) / STEPS as f32;
        let mu = d.dot(self.light.toward);
        let lobe = |g: f32| (1.0 - g * g) / (1.0 + g * g - 2.0 * g * mu).max(1.0e-4).powf(1.5);
        let phase = (lobe(0.6) * 0.55 + lobe(-0.2) * 0.45).min(3.5);
        let (mut light, mut through) = (vec3f(0.0, 0.0, 0.0), 1.0f32);
        for i in 0..STEPS {
            let t = near + (i as f32 + 0.5) * step;
            // The shell's own height over the bent ground, not the ray's.
            let up = l.altitude + l.thickness * (i as f32 + 0.5) / STEPS as f32;
            let p = vec3f(self.at[0] + d.x * t, up, self.at[1] + d.z * t);
            let k = self.density(p, OCTAVES);
            if k <= 0.0 { continue; }
            let deep = l.thickness * 0.22;
            let toward = self.light.toward;
            let tau = self.density(p + toward * (deep * 0.5), LIGHT_OCTAVES) * deep + self.density(p + toward * (deep * 1.8), LIGHT_OCTAVES) * deep * 1.6;
            // A second, wider lobe of the light scattered on.
            let beer = (-tau).exp().max(0.4 * (-tau * 0.22).exp());
            let rise = (up - l.altitude) / l.thickness;
            let ambient = self.light.ground * (0.5 * (1.0 - rise)) + self.light.sky * (0.45 + 0.55 * rise);
            let a = 1.0 - (-k * step).exp();
            light = light + (self.light.sun * (phase * beer * 0.8) + ambient) * (through * a);
            through *= 1.0 - a;
            if through < 0.02 { break; }
        }
        let c = l.color;
        [light.x * c[0] * fade, light.y * c[1] * fade, light.z * c[2] * fade, (1.0 - through) * fade]
    }

    /// The height the picture is taken to stand at.
    pub fn height(&self) -> f32 { self.layer.altitude + self.layer.thickness * MIDDLE }

    /// How far, per unit of rise, a look at this sky from `now` leans in it.
    pub fn shift(&self, now: &CloudSky) -> [f32; 2] {
        let h = self.height();
        [(now.at[0] - self.at[0]) / h, (now.at[1] - self.at[1]) / h]
    }

    /// For a program with `mod.draw.CloudMarch`.
    pub fn bind(&self, cx: &Cx, dv: &mut DrawVars) {
        let (l, s) = (&self.layer, &self.light);
        dv.set_uniform(cx, id!(march_layer), &[self.threshold(), l.density, l.altitude, l.thickness]);
        dv.set_uniform(cx, id!(march_at), &[self.at[0], self.at[1], 1.0 / l.scale, 0.0]);
        for (name, v) in [(id!(march_toward), s.toward), (id!(march_sun), s.sun), (id!(march_sky), s.sky), (id!(march_ground), s.ground), (id!(march_color), vec3f(l.color[0], l.color[1], l.color[2]))] {
            dv.set_uniform(cx, name, &[v.x, v.y, v.z]);
        }
    }
}

/// Register this module unless the VM has it: for a module whose programs spread
/// `mod.draw.CloudDome` and that a host may register on its own.
pub(crate) fn require(vm: &mut ScriptVm) {
    let draw = vm.value(vm.modules(), id!(draw)).as_object();
    let have = draw.is_some_and(|d| {
        let dome = vm.value(d, id!(CloudDome));
        !dome.is_nil() && !dome.is_err()
    });
    if !have { script_mod(vm); }
}

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.geom

    // The dome's readers. Textures `cloud_old` and `cloud_new` are declared here:
    // a program spreads this after its own.
    mod.draw.CloudDome = {
        cloud_old: texture_2d(float)
        cloud_new: texture_2d(float)
        // The two domes' weights, the layer's height (m), the shadows' strength.
        cloud_ctl: uniform(vec4(0.0, 0.0, 1000.0, 0.0))
        cloud_shift: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        cloud_uv: fn(d: vec3) -> vec2 {
            let p = d.xz / (abs(d.x) + abs(d.y) + abs(d.z))
            return vec2(p.x + p.y, p.x - p.y) * 0.5 + vec2(0.5, 0.5)
        }
        // The clouds along `d` (premultiplied light, cover).
        cloud_seen: fn(d: vec3) -> vec4 {
            var c = vec4(0.0, 0.0, 0.0, 0.0)
            if d.y <= 0.001 { return c }
            if self.cloud_ctl.x > 0.0 {
                let q = vec3(d.x + self.cloud_shift.x * d.y, d.y, d.z + self.cloud_shift.y * d.y)
                c = c + self.cloud_old.sample_lod(self.cloud_uv(q), 0.0) * self.cloud_ctl.x
            }
            if self.cloud_ctl.y > 0.0 {
                let q = vec3(d.x + self.cloud_shift.z * d.y, d.y, d.z + self.cloud_shift.w * d.y)
                c = c + self.cloud_new.sample_lod(self.cloud_uv(q), 0.0) * self.cloud_ctl.y
            }
            return c
        }
        // The share of the sun that reaches a point `p` metres from the eye.
        cloud_sun: fn(p: vec3, toward: vec3) -> float {
            if self.cloud_ctl.w <= 0.0 || self.cloud_ctl.x + self.cloud_ctl.y <= 0.0 { return 1.0 }
            let h = self.cloud_ctl.z
            let q = p.xz + toward.xz * ((h - p.y) / max(toward.y, 0.12))
            return 1.0 - self.cloud_ctl.w * self.cloud_seen(vec3(q.x, h, q.y)).w
        }
    }

    // `CloudSky::seen`, statement for statement: `cloud_march(d)`.
    mod.draw.CloudMarch = {
        march_layer: uniform(vec4(0.5, 0.01, 900.0, 300.0))
        march_at: uniform(vec4(0.0, 0.0, 0.001, 0.0))
        march_toward: uniform(vec3(0.0, 1.0, 0.0))
        march_sun: uniform(vec3(0.0, 0.0, 0.0))
        march_sky: uniform(vec3(0.0, 0.0, 0.0))
        march_ground: uniform(vec3(0.0, 0.0, 0.0))
        march_color: uniform(vec3(1.0, 1.0, 1.0))
        cloud_hash: fn(c: vec3) -> float {
            let q = c + vec3(#(CELLS as f64), #(CELLS as f64), #(CELLS as f64))
            var h = (u32(q.x) * #(HASH[0])) ^ (u32(q.y) * #(HASH[1])) ^ (u32(q.z) * #(HASH[2]))
            h = h ^ (h >> 13u)
            h = h * #(HASH[3])
            h = h ^ (h >> 15u)
            return f32(h & 65535u) / 65535.0
        }
        cloud_noise: fn(p: vec3) -> float {
            let c = floor(p)
            let f = p - c
            let e = f * f * (vec3(3.0, 3.0, 3.0) - f * 2.0)
            let a = mix(self.cloud_hash(c), self.cloud_hash(c + vec3(1.0, 0.0, 0.0)), e.x)
            let b = mix(self.cloud_hash(c + vec3(0.0, 1.0, 0.0)), self.cloud_hash(c + vec3(1.0, 1.0, 0.0)), e.x)
            let d = mix(self.cloud_hash(c + vec3(0.0, 0.0, 1.0)), self.cloud_hash(c + vec3(1.0, 0.0, 1.0)), e.x)
            let g = mix(self.cloud_hash(c + vec3(0.0, 1.0, 1.0)), self.cloud_hash(c + vec3(1.0, 1.0, 1.0)), e.x)
            return mix(mix(a, b, e.y), mix(d, g, e.y), e.z)
        }
        cloud_density: fn(p: vec3, octaves: float) -> float {
            let h = (p.y - self.march_layer.z) / self.march_layer.w
            let profile = smoothstep(0.0, 0.14, h) * (1.0 - smoothstep(0.45, 1.0, h))
            if profile <= 0.0 { return 0.0 }
            var q = p * self.march_at.z
            var n = 0.0
            var gain = 0.5
            var sum = 0.0
            for i in 0..#(OCTAVES) {
                if f32(i) >= octaves { break }
                n = n + gain * self.cloud_noise(q)
                sum = sum + gain
                gain = gain * #(GAIN as f64)
                q = q * 2.03 + vec3(17.1, 3.7, 9.2)
            }
            let body = (n / sum - self.march_layer.x - (1.0 - profile) * 0.2) / #(CORE as f64)
            return self.march_layer.y * clamp(body, 0.0, 1.0)
        }
        cloud_reach: fn(up: float, height: float) -> float {
            let r = #(BEND as f64)
            let c = 2.0 * r * height + height * height
            return c / (r * up + sqrt(r * r * up * up + c))
        }
        cloud_lobe: fn(g: float, mu: float) -> float {
            return (1.0 - g * g) / pow(max(1.0 + g * g - 2.0 * g * mu, 0.0001), 1.5)
        }
        cloud_march: fn(d: vec3) -> vec4 {
            let fade = smoothstep(#(HORIZON[0] as f64), #(HORIZON[1] as f64), d.y)
            if fade <= 0.0 { return vec4(0.0, 0.0, 0.0, 0.0) }
            let altitude = self.march_layer.z
            let thickness = self.march_layer.w
            let near = self.cloud_reach(d.y, altitude)
            let far = min(self.cloud_reach(d.y, altitude + thickness), near + thickness * 6.0)
            let span = (far - near) / #(STEPS as f64)
            let mu = dot(d, self.march_toward)
            let phase = min(self.cloud_lobe(0.6, mu) * 0.55 + self.cloud_lobe(-0.2, mu) * 0.45, 3.5)
            var light = vec3(0.0, 0.0, 0.0)
            var through = 1.0
            for i in 0..#(STEPS) {
                let rise = (f32(i) + 0.5) / #(STEPS as f64)
                let t = near + (f32(i) + 0.5) * span
                let p = vec3(self.march_at.x + d.x * t, altitude + thickness * rise, self.march_at.y + d.z * t)
                let k = self.cloud_density(p, #(OCTAVES as f64))
                if k > 0.0 {
                    let deep = thickness * 0.22
                    let tau = self.cloud_density(p + self.march_toward * (deep * 0.5), #(LIGHT_OCTAVES as f64)) * deep
                        + self.cloud_density(p + self.march_toward * (deep * 1.8), #(LIGHT_OCTAVES as f64)) * deep * 1.6
                    let beer = max(exp(0.0 - tau), 0.4 * exp(0.0 - tau * 0.22))
                    let ambient = self.march_ground * (0.5 * (1.0 - rise)) + self.march_sky * (0.45 + 0.55 * rise)
                    let a = 1.0 - exp(0.0 - k * span)
                    light = light + (self.march_sun * (phase * beer * 0.8) + ambient) * (through * a)
                    through = through * (1.0 - a)
                    if through < 0.02 { break }
                }
            }
            return vec4(light * self.march_color, 1.0 - through) * fade
        }
    }

    mod.draw.DrawCloudMarch = mod.std.set_type_default() do #(DrawCloudMarch::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.CloudMarch
        color_format: @Rgba16F
        alpha_blend: false
        depth_clip: 0.0
        // The first and last row of this slice, 0..1.
        march_rows: uniform(vec2(0.0, 1.0))
        vertex: fn() {
            let y = mix(self.march_rows.x, self.march_rows.y, self.geom.pos.y)
            self.pos = vec2(self.geom.pos.x, y)
            self.world = vec4(self.geom.pos.x, y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0)
        }
        fragment: fn() {
            let e = self.pos * 2.0 - vec2(1.0, 1.0)
            let x = (e.x + e.y) * 0.5
            let z = (e.x - e.y) * 0.5
            self.fb0 = self.cloud_march(normalize(vec3(x, 1.0 - abs(x) - abs(z), z)))
        }
    }

    // The dome over the sky just drawn: on the far plane, blended.
    mod.draw.DrawCloudSky = mod.std.set_type_default() do #(DrawCloudSky::script_shader(vm)){
        alpha_blend: true
        depth_write: false
        cull_mode: @None
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.QuadVertex, geom.QuadGeom),
        ..mod.draw.CloudDome
        v_ndc: varying(vec2f)
        vertex: fn() {
            let p = self.geom.pos * 2.0 - vec2(1.0, 1.0)
            self.v_ndc = p
            self.vertex_pos = vec4(p.x, p.y, 1.0, 1.0)
        }
        pixel: fn() -> vec4 {
            let v = vec4(self.v_ndc.x * self.look.x, self.v_ndc.y * self.look.y, -1.0, 0.0)
            let c = self.cloud_seen(normalize((self.draw_pass.camera_inv * v).xyz))
            if self.look.w > 0.5 { return c }
            // The display lane: the light tone mapped as the analytic sky's.
            let seen = c.xyz / max(c.w, 0.0001)
            let shown = seen / (vec3(1.0, 1.0, 1.0) + seen)
            return vec4(pow(shown, vec3(0.4545454, 0.4545454, 0.4545454)) * c.w, c.w)
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawCloudMarch { #[deref] pub draw_super: DrawQuad }

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawCloudSky {
    #[deref]
    pub draw_vars: DrawVars,
    /// The projection's inverse x and y scales, 0, and 1 in the HDR lane.
    #[live(vec4(1.0, 1.0, 0.0, 1.0))]
    pub look: Vec4f,
}

struct CloudGpu {
    pass: DrawPass,
    list: DrawList,
    march: Box<DrawCloudMarch>,
    domes: [Texture; 3],
    texels: usize,
}

/// The finished domes and how to read them this frame.
#[derive(Clone)]
pub struct CloudSample {
    domes: [Texture; 2],
    ctl: [f32; 4],
    shift: [f32; 4],
    /// Toward the sun that lights them.
    pub toward: Vec3f,
}

/// Bind `clouds` on a program that spreads `mod.draw.CloudDome`; `None` draws none.
pub(crate) fn bind_clouds(cx: &Cx, dv: &mut DrawVars, clouds: Option<&CloudSample>) {
    let Some(c) = clouds else {
        dv.set_uniform(cx, id!(cloud_ctl), &[0.0; 4]);
        return;
    };
    crate::fast_gi::bind_texture(cx, dv, id!(cloud_old), &c.domes[0]);
    crate::fast_gi::bind_texture(cx, dv, id!(cloud_new), &c.domes[1]);
    dv.set_uniform(cx, id!(cloud_ctl), &c.ctl);
    dv.set_uniform(cx, id!(cloud_shift), &c.shift);
}

/// The domes: one being marched, and the last two finished.
#[derive(Default)]
pub struct CloudDome {
    scene_time: Option<f32>,
    gpu: Option<CloudGpu>,
    over: Option<Box<DrawCloudSky>>,
    /// The sky being marched, its texture, and its slices so far.
    building: Option<(CloudSky, usize)>,
    slice: usize,
    /// Finished skies, oldest first, and their textures.
    shown: Vec<(CloudSky, usize)>,
    /// How far the newest has replaced the one before it, 0..1.
    fade: f32,
    now: Option<CloudSky>,
    pub(crate) gpu_ms: f64,
}

impl CloudDome {
    pub(crate) fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        self.scene_time = time;
        if let Some(g) = &self.gpu { g.pass.set_own_time(cx, time); }
    }

    /// The clouds are gone.
    pub(crate) fn release(&mut self, cx: &mut Cx) {
        if let Some(g) = &self.gpu { g.pass.withdraw(cx); }
        self.forget();
    }

    /// The device was replaced: the domes lived only on it.
    pub(crate) fn forget(&mut self) { *self = Self { scene_time: self.scene_time, ..Self::default() }; }

    /// The sky as it stands this frame.
    pub(crate) fn now(&self) -> Option<&CloudSky> { self.now.as_ref() }

    /// The weights of the older and the newer dome.
    fn weights(&self) -> [f32; 2] {
        match self.shown.len() {
            0 => [0.0, 0.0],
            1 => [0.0, self.fade],
            _ => [1.0 - self.fade, self.fade],
        }
    }

    /// March this frame's slice of `sky` as a child of the current pass, on a
    /// dome `texels` a side. A sky that stands still is marched once.
    pub(crate) fn record(&mut self, cx: &mut CxDraw, sky: CloudSky, texels: usize) {
        if self.gpu.as_ref().is_some_and(|g| g.texels != texels) { self.release(cx.cx); }
        if self.gpu.is_none() {
            let Some((march, over)) = cx.try_with_vm(|vm| {
                (Box::new(DrawCloudMarch::script_new_with_default(vm)), Box::new(DrawCloudSky::script_new_with_default(vm)))
            }) else { return };
            let dome = |cx: &mut Cx| {
                let t = Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Fixed { width: texels, height: texels }, initial: true });
                t.set_retained_render_target(cx, true);
                t
            };
            let pass = crate::renderer::new_scene_pass(cx.cx, "cloud dome", self.scene_time);
            pass.set_gpu_timing_enabled(cx.cx, std::env::var_os("TMP_POST_TIMING").is_some());
            self.over = Some(over);
            self.gpu = Some(CloudGpu { pass, list: DrawList::new(cx.cx), march, domes: std::array::from_fn(|_| dome(cx.cx)), texels });
        }
        let slice = self.next_slice(sky);
        let g = self.gpu.as_mut().unwrap();
        let Some((marched, texture, slice)) = slice else {
            g.pass.withdraw(cx.cx);
            self.gpu_ms = 0.0;
            return;
        };
        let size = dvec2(texels as f64, texels as f64);
        let dv = &mut g.march.draw_vars;
        dv.ensure_compiled(cx.cx);
        marched.bind(cx.cx, dv);
        dv.set_uniform(cx.cx, id!(march_rows), &[slice as f32 / SLICES as f32, (slice + 1) as f32 / SLICES as f32]);
        let mut cx2 = Cx2d::new(cx);
        cx2.make_child_pass(&g.pass);
        cx2.begin_pass(&g.pass, Some(1.0));
        g.pass.set_size(cx2.cx, size);
        g.pass.clear_color_textures(cx2.cx);
        g.pass.set_color_texture(cx2.cx, &g.domes[texture], DrawPassClearColor::InitWith(vec4(0.0, 0.0, 0.0, 0.0)));
        let ready = g.march.draw_vars.draw_shader_id.is_some_and(|id| cx2.draw_shader_ready_here(id));
        g.list.begin_always(&mut cx2);
        cx2.begin_root_turtle(size, Layout::flow_overlay());
        g.march.draw_abs(&mut cx2, Rect { pos: dvec2(0.0, 0.0), size });
        cx2.end_pass_sized_turtle();
        g.list.end(&mut cx2);
        cx2.end_pass(&g.pass);
        if let Some(ms) = g.pass.gpu_times_ms(cx2.cx).last() { self.gpu_ms = ms; }
        if ready { self.slice_marched(); }
    }

    /// The sky, texture and slice to march in a frame that shows `sky`: a new dome once
    /// the last one has faded in and is of another sky.
    fn next_slice(&mut self, sky: CloudSky) -> Option<(CloudSky, usize, usize)> {
        self.now = Some(sky);
        if !self.shown.is_empty() { self.fade = (self.fade + 1.0 / FADE).min(1.0); }
        if self.building.is_none() && self.shown.last().map(|s| s.0) != Some(sky) && self.fade_done() {
            // The oldest finished dome has faded out: its texture is free.
            if self.shown.len() > 1 { self.shown.remove(0); }
            let used = self.shown.first().map(|s| s.1);
            self.building = Some((sky, (0..3).find(|t| Some(*t) != used).unwrap_or(0)));
            self.slice = 0;
        }
        self.building.map(|(sky, texture)| (sky, texture, self.slice))
    }

    fn slice_marched(&mut self) {
        self.slice += 1;
        if self.slice == SLICES {
            self.shown.extend(self.building.take());
            self.fade = 0.0;
        }
    }

    fn fade_done(&self) -> bool { self.shown.is_empty() || self.fade >= 1.0 }

    /// Bind the domes on a program that spreads `mod.draw.CloudDome`.
    pub(crate) fn bind(&self, cx: &Cx, dv: &mut DrawVars) { bind_clouds(cx, dv, self.sample().as_ref()); }

    /// The domes as they stand, for a pass that another state records.
    pub(crate) fn sample(&self) -> Option<CloudSample> {
        let (g, now, weights) = (self.gpu.as_ref()?, self.now.filter(|_| self.ready())?, self.weights());
        let (old, new) = (self.shown.first()?, self.shown.last()?);
        let (a, b) = (old.0.shift(&now), new.0.shift(&now));
        Some(CloudSample {
            domes: [g.domes[old.1].clone(), g.domes[new.1].clone()],
            ctl: [weights[0], weights[1], now.height(), now.layer.shadow],
            shift: [a[0], a[1], b[0], b[1]],
            toward: now.light.toward,
        })
    }

    /// Whether a dome is there to read: the older one alone as the newer begins to fade in.
    pub(crate) fn ready(&self) -> bool { self.weights().iter().any(|w| *w > 0.0) }

    /// Draw the clouds over the sky in the pass at hand.
    pub(crate) fn draw_over(&mut self, cx: &mut Cx3d, projection: &Mat4f, hdr: bool) {
        if !self.ready() { return; }
        let Some(mut over) = self.over.take() else { return };
        let inverse = |v: f32| 1.0 / if v.abs() > 1.0e-6 { v } else { 1.0 };
        over.look = vec4(inverse(projection.v[0]), inverse(projection.v[5]), 0.0, if hdr { 1.0 } else { 0.0 });
        over.draw_vars.ensure_compiled(cx.cx);
        self.bind(cx.cx, &mut over.draw_vars);
        if over.draw_vars.can_instance() { cx.add_instance(&mut over.draw_vars); }
        self.over = Some(over);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sky(coverage: f32, time: f64) -> CloudSky {
        let light = CloudLight { toward: vec3f(0.4, 0.7, 0.2), sun: vec3f(3.0, 2.8, 2.5), sky: vec3f(0.4, 0.5, 0.7), ground: vec3f(0.2, 0.2, 0.2) };
        CloudSky::new(CloudLayer { coverage, ..Default::default() }, light, vec3f(10.0, 2.0, -30.0), time)
    }

    #[test]
    fn the_square_holds_every_direction_above_the_horizon_and_its_border_is_the_horizon() {
        for i in 0..=32 {
            for j in 0..=32 {
                let uv = [i as f32 / 32.0, j as f32 / 32.0];
                let d = dome_dir(uv);
                let back = dome_uv(d);
                assert!((back[0] - uv[0]).abs() < 1e-5 && (back[1] - uv[1]).abs() < 1e-5, "{uv:?} came back as {back:?}");
                assert!((d.length() - 1.0).abs() < 1e-5 && d.y >= -1e-6);
                let border = i == 0 || j == 0 || i == 32 || j == 32;
                assert_eq!(border, d.y < 1e-4, "{uv:?} looks along {d:?}");
                if border { assert_eq!(sky(1.0, 0.0).seen(d), [0.0; 4], "nothing to filter across the edge"); }
            }
        }
    }

    #[test]
    fn more_coverage_covers_more_and_none_covers_nothing() {
        let cover = |c: f32| (0..400).map(|i| sky(c, 0.0).seen(dome_dir([0.3 + (i % 20) as f32 * 0.02, 0.3 + (i / 20) as f32 * 0.02]))[3]).sum::<f32>() / 400.0;
        let shares = [0.0, 0.3, 0.6, 1.0].map(cover);
        assert_eq!(shares[0], 0.0);
        assert!(shares.windows(2).all(|w| w[0] < w[1]) && shares[3] > 0.8, "{shares:?}");
    }

    /// The lookup's lean is the drift: an old dome read through it shows what
    /// a dome marched now would.
    #[test]
    fn an_older_dome_read_through_its_shift_is_the_sky_of_now() {
        let (old, now) = (sky(0.6, 100.0), sky(0.6, 101.0));
        let s = old.shift(&now);
        let (mut off, mut plain) = (0.0, 0.0);
        for i in 0..200 {
            let d = dome_dir([0.35 + (i % 20) as f32 * 0.015, 0.35 + (i / 20) as f32 * 0.03]);
            let want = now.seen(d)[3];
            off += (old.seen(vec3f(d.x + s[0] * d.y, d.y, d.z + s[1] * d.y).normalize())[3] - want).abs();
            plain += (old.seen(d)[3] - want).abs();
        }
        assert!(off < plain * 0.6, "shifted {off}, unshifted {plain}");
    }

    /// Every row is marched once, one slice a frame, of one moment's sky; a sky that stands
    /// still is then left alone, and a drifting one never overwrites a dome being shown.
    #[test]
    fn a_dome_converges_in_its_slices_and_then_rests() {
        let mut dome = CloudDome::default();
        let step = |dome: &mut CloudDome, sky: CloudSky| {
            let slice = dome.next_slice(sky);
            if slice.is_some() { dome.slice_marched(); }
            slice
        };
        let still = sky(0.5, 0.0);
        let slices: Vec<usize> = (0..SLICES).map(|_| step(&mut dome, still).expect("marching").2).collect();
        assert!(slices.into_iter().eq(0..SLICES));
        assert!(dome.ready() || dome.weights() == [0.0, 0.0], "it fades in from nothing");
        assert!((0..200).all(|_| step(&mut dome, still).is_none()));
        assert_eq!(dome.weights(), [0.0, 1.0]);
        let mut begun = Vec::new();
        for frame in 0..1000 {
            let shown: Vec<usize> = dome.shown.iter().map(|s| s.1).collect();
            let (marched, texture, slice) = step(&mut dome, sky(0.5, frame as f64)).unwrap_or((still, 9, 1));
            assert!(texture == 9 || !shown[shown.len().saturating_sub(2)..].contains(&texture) || slice == 0, "frame {frame} marches into a dome on show");
            if slice == 0 { begun.push(marched.at[0]); }
            assert!(dome.ready() && (dome.weights().iter().sum::<f32>() - 1.0).abs() < 1e-6, "frame {frame} shows no clouds");
        }
        assert!(begun.len() > 6 && begun.windows(2).all(|w| w[0] != w[1]), "{begun:?}");
    }

    #[test]
    fn a_dome_replaces_the_last_one_smoothly() {
        let mut dome = CloudDome::default();
        assert_eq!(dome.weights(), [0.0, 0.0]);
        dome.shown.push((sky(0.5, 0.0), 0));
        dome.fade = 0.25;
        assert_eq!(dome.weights(), [0.0, 0.25], "the first fades in over the bare sky");
        dome.shown.push((sky(0.5, 1.0), 1));
        for fade in [0.0, 0.3, 1.0] {
            dome.fade = fade;
            assert!((dome.weights().iter().sum::<f32>() - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn the_cloud_programs_compile_on_every_backend() {
        crate::custom_material::tests::with_vm(|vm| {
            for (name, id) in [("cloud march", DrawCloudMarch::script_type_id_static()), ("cloud sky", DrawCloudSky::script_type_id_static())] {
                let program = vm.heap().type_default_for_id(id).unwrap();
                crate::shaders::check_scene_backends(vm, program, name);
            }
            assert!(vm.take_errors().is_empty());
        });
    }
}
