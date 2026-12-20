//! Volumetric smoke clouds (smoke grenades, fire smoke, a blast's plume):
//! one camera-facing quad per cloud whose pixels raymarch a noisy density
//! sphere, lit by the sun, the fill and the frame's brightest nearby lights,
//! darker at the core, opaque where it is dense; a hot cloud's core glows
//! along a blackbody ramp through the dark shell around it.
//!
//! Hosts push the live clouds each frame with
//! [`crate::Renderer::set_smoke_volumes`] (effects add their plumes through
//! `set_vfx`); the list is drawn and consumed. In the scene pass it is
//! depth-tested, never depth-written; in the separate VFX pass the march
//! stops at the scene's depth, so walls and floors cut a cloud softly.
//! Cost: 16 density samples per covered pixel — a cloud filling the screen
//! is one full-screen pass of cheap value noise.
//!
//! This module also holds the shader pieces every effect shares (it
//! registers before vfx/shader.rs): the blackbody ramp (`mod.draw.VfxHeat`)
//! and the frame's flash lights (`mod.draw.VfxFlashLights`).

use makepad_draw::*;

/// One cloud. `density` scales opacity (1 = the core fully blocks sight),
/// `age` in seconds drives the billowing, `seed` decorrelates clouds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmokeVolume {
    pub center: Vec3f,
    pub radius: f32,
    pub density: f32,
    pub age: f32,
    pub seed: f32,
    /// Heat of the core, 0..1: 0 is cool smoke; above it the core glows
    /// (`particles::blackbody`) behind the shell around it.
    pub temperature: f32,
    /// Albedo, linear.
    pub color: Vec3f,
}

impl Default for SmokeVolume {
    fn default() -> Self {
        Self {
            center: Vec3f::default(),
            radius: 1.0,
            density: 1.0,
            age: 0.0,
            seed: 0.0,
            temperature: 0.0,
            color: vec3f(0.7, 0.7, 0.7),
        }
    }
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    // Normalised heat 0..1 (a dull red near 900 K up to white near 4800 K)
    // to linear emission that brightens steeply (T^4, compressed for
    // bloom). particles.rs `blackbody` is the same curve.
    mod.draw.VfxHeat = {
        blackbody: fn(t: float) -> vec3 {
            let x = clamp(t, 0.0, 1.0)
            let r = smoothstep(0.02, 0.45, x)
            let g = smoothstep(0.22, 0.78, x)
            let b = smoothstep(0.55, 1.0, x)
            return vec3(r * 1.15, g * 0.92, b * 0.85) * (0.25 + 6.5 * x * x * x)
        }
    }

    // The frame's lights that reach the effects, strongest first
    // (vfx/mod.rs VfxLocalLights): xyz position, w 1/radius; rgb colour in
    // the lane's units; how many are set.
    mod.draw.VfxFlashLights = {
        vfx_lpos0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        vfx_lpos1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        vfx_lpos2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        vfx_lpos3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        vfx_lcol0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        vfx_lcol1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        vfx_lcol2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        vfx_lcol3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        vfx_lcount: uniform(0.0)

        vfx_lpos: fn(i: float) -> vec4 {
            if i < 0.5 { return self.vfx_lpos0 }
            if i < 1.5 { return self.vfx_lpos1 }
            if i < 2.5 { return self.vfx_lpos2 }
            return self.vfx_lpos3
        }
        vfx_lcol: fn(i: float) -> vec4 {
            if i < 0.5 { return self.vfx_lcol0 }
            if i < 1.5 { return self.vfx_lcol1 }
            if i < 2.5 { return self.vfx_lcol2 }
            return self.vfx_lcol3
        }
        // Light `i` reaching world point `p`: rgb its colour through the
        // lamps' (1 - d/r)^2 falloff (the scene's own), w the forward-
        // scatter lobe for a viewer looking along `view` (bright where the
        // light is behind the smoke).
        vfx_flash: fn(i: float, p: vec3, view: vec3) -> vec4 {
            let lp = self.vfx_lpos(i)
            let d = lp.xyz - p
            let dist = max(length(d), 0.0001)
            let fade = max(1.0 - dist * lp.w, 0.0)
            let fwd = pow(max(dot(view, d / dist), 0.0), 3.0)
            return vec4(self.vfx_lcol(i).xyz * (fade * fade), fwd)
        }
    }

    mod.draw.DrawSceneSmoke = mod.std.set_type_default() do #(DrawSceneSmoke::script_shader(vm)){
        ..mod.draw.VfxHeat,
        ..mod.draw.VfxFlashLights,
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.CubeVertex, geom.CubeGeom)
        world: varying(vec4f)
        frag: fragment_position()
        alpha_blend: true
        cull_mode: @None
        depth_write: false
        // The scene's hardware depth (the separate VFX pass) or a stand-in.
        scene_depth: texture_2d(float)
        // Beside the flash lights' count, not after `fog_color`: a scalar
        // straight after a vec3 takes its fourth lane in std140, a layout
        // Metal has no form for (ANGLE on Metal converts it at every draw).
        fog_density: uniform(0.0)
        // TRUE world camera, sun and fill (the frame's SunLight), fog.
        eye: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        light_dir: uniform(vec3(0.35, 0.8, 0.45))
        sun_color: uniform(vec3(0.72, 0.72, 0.72))
        sun_sky: uniform(vec3(0.28, 0.28, 0.28))
        fog_color: uniform(vec3(0.75, 0.87, 0.96))
        // Camera right/up in true world space (the billboard axes).
        cam_right: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        cam_up: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        // x = 1: stop the march at `scene_depth`, which holds clip z/w on
        // every backend; y, z = the projection's m[2][2], m[3][2] (as
        // DrawSceneVfx's vfx_depth).
        vfx_depth: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // (linear on, exposure, 1/exposure, emission gain), the lanes' HDR
        // convention (renderer/settings.rs).
        lin_ctl: uniform(vec4(0.0, 1.0, 1.0, 1.0))
        v_ray: varying(vec3f)
        v_clip: varying(vec4f)
        // View depth of the quad point: with |v_ray| it converts the
        // scene's view depth into a distance along this pixel's ray.
        v_vz: varying(float)

        vertex: fn() {
            let c = self.smoke_a.xyz
            let r = self.smoke_a.w
            let to_c = c - self.eye.xyz
            let d = max(length(to_c), 0.0001)
            let fwd = to_c / d
            // Pull the quad to the sphere's near side so the world occludes
            // it correctly; from inside, it hangs just in front of the eye.
            let near = max(d - r, 0.15)
            var half = near * 8.0
            if d > r * 1.02 {
                half = near * r / sqrt(d * d - r * r) * 1.05
            }
            let corner = self.geom.geom_pos
            let wp = self.eye.xyz + fwd * near + self.cam_right.xyz * (corner.x * half * 2.0) + self.cam_up.xyz * (corner.y * half * 2.0)
            self.v_ray = wp - self.eye.xyz
            self.world = self.draw_list.view_transform * vec4(wp.x, wp.y, wp.z, 1.0)
            let view_pos = self.draw_pass.camera_view * self.world
            self.v_vz = 0.0 - view_pos.z
            self.vertex_pos = self.draw_pass.camera_projection * view_pos
            self.v_clip = self.vertex_pos
            return self.vertex_pos
        }

        hash3: fn(p: vec3) -> float {
            return fract(sin(dot(p, vec3(127.1, 311.7, 74.7))) * 43758.5453)
        }
        noise3: fn(p: vec3) -> float {
            let i = floor(p)
            let f = fract(p)
            let u = f * f * (vec3(3.0, 3.0, 3.0) - f * 2.0)
            let a = mix(self.hash3(i), self.hash3(i + vec3(1.0, 0.0, 0.0)), u.x)
            let b = mix(self.hash3(i + vec3(0.0, 1.0, 0.0)), self.hash3(i + vec3(1.0, 1.0, 0.0)), u.x)
            let c = mix(self.hash3(i + vec3(0.0, 0.0, 1.0)), self.hash3(i + vec3(1.0, 0.0, 1.0)), u.x)
            let d = mix(self.hash3(i + vec3(0.0, 1.0, 1.0)), self.hash3(i + vec3(1.0, 1.0, 1.0)), u.x)
            return mix(mix(a, b, u.y), mix(c, d, u.y), u.z)
        }
        // The billowing: two octaves drifting up and turning with age.
        billow_at: fn(p: vec3) -> float {
            let c = self.smoke_a.xyz
            let r = self.smoke_a.w
            let t = self.smoke_b.y
            let s = (p - c) * (2.2 / r) + vec3(self.smoke_b.z * 7.0, 0.0 - t * 0.35, self.smoke_b.z * 3.0)
            return self.noise3(s) * 0.65 + self.noise3(s * 2.1 + vec3(t * 0.2, 0.0, 0.0)) * 0.35
        }
        density_of: fn(p: vec3, n: float) -> float {
            let q = (p - self.smoke_a.xyz) / self.smoke_a.w
            let fall = clamp(1.0 - dot(q, q), 0.0, 1.0)
            return max(fall * 1.6 - (1.0 - n) * 0.9, 0.0) * self.smoke_b.x
        }
        density_at: fn(p: vec3) -> float {
            return self.density_of(p, self.billow_at(p))
        }

        pixel: fn() {
            let dir = normalize(self.v_ray)
            let o = self.eye.xyz
            let c = self.smoke_a.xyz
            let r = self.smoke_a.w
            let oc = o - c
            let b = dot(oc, dir)
            let h = b * b - (dot(oc, oc) - r * r)
            if h <= 0.0 { discard() }
            let sq = sqrt(h)
            let t0 = max(0.0 - b - sq, 0.0)
            var t1 = 0.0 - b + sq
            // Over the finished scene: march only up to the surface behind
            // the cloud, so the density thins smoothly into floors and walls.
            if self.vfx_depth.x > 0.5 {
                let ndc = self.v_clip.xy / self.v_clip.w
                let zd = self.scene_depth.sample_nearest(vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5)).x
                if zd < 0.99999 {
                    let scene_z = self.vfx_depth.z / (zd + self.vfx_depth.y)
                    t1 = min(t1, scene_z * length(self.v_ray) / max(self.v_vz, 0.0001))
                }
            }
            if t1 <= t0 { discard() }
            let dt = (t1 - t0) / 16.0
            // Interleaved gradient noise: each pixel starts its samples at
            // its own offset, so 16 slices never show as bands.
            let jitter = fract(52.9829189 * fract(dot(floor(self.frag.xy), vec2(0.06711056, 0.00583715))))
            let l = normalize(self.light_dir)
            // Extinction per metre at unit density: a 3.4 m cloud's core
            // blocks sight completely.
            let sigma = 3.0 / max(r, 0.1)
            let albedo = self.smoke_c.xyz
            let heat = self.smoke_b.w
            // A hot core's glow, display white at 1 (pre-exposed on the HDR
            // lane like every emitter).
            let glow = 2.0 * self.lin_ctl.z
            var trans = 1.0
            var light = vec3(0.0, 0.0, 0.0)
            var i = 0.0
            while i < 16.0 {
                let p = o + dir * (t0 + (i + jitter) * dt)
                let n = self.billow_at(p)
                let dens = self.density_of(p, n)
                if dens > 0.001 {
                    // Self-shadow: one tap toward the sun, plus the core.
                    let toward = self.density_at(p + l * (r * 0.35))
                    let depth = length(p - c) / r
                    var lit = self.sun_color * (exp(0.0 - toward * sigma * r * 0.5) * 0.8)
                        + self.sun_sky * mix(0.55, 1.0, depth)
                    // Nearby flashes light the cloud from inside and behind.
                    for k in 0..4 {
                        if float(k) >= self.vfx_lcount { break }
                        let f = self.vfx_flash(float(k), p, dir)
                        lit = lit + f.xyz * (0.55 + 0.65 * f.w)
                    }
                    var emit = vec3(0.0, 0.0, 0.0)
                    if heat > 0.01 {
                        // The core burns where the billows are thick; the
                        // outer shell only lets it through as it thins.
                        let core = clamp(1.0 - depth / 0.75, 0.0, 1.0)
                        emit = self.blackbody(heat * core * (0.35 + 0.9 * n)) * (glow * core)
                    }
                    let a = 1.0 - exp(0.0 - dens * sigma * dt)
                    light = light + (lit * albedo + emit) * (a * trans)
                    trans = trans * (1.0 - a)
                }
                i = i + 1.0
            }
            let alpha = 1.0 - trans
            if alpha < 0.002 { discard() }
            // Distance fog over the cloud like any other surface.
            let fog = 1.0 - exp(0.0 - length(c - o) * self.fog_density)
            let rgb = mix(light, self.fog_color * alpha, fog)
            return vec4(rgb, alpha)
        }

        fragment: fn() {
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)
        }
    }
}

/// One smoke cloud draw (instance fields vec4-packed, see DrawSceneFlare).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneSmoke {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
    /// xyz = centre, w = radius.
    #[live(vec4(0.0, 0.0, 0.0, 1.0))]
    pub smoke_a: Vec4f,
    /// x = density, y = age, z = seed, w = temperature.
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub smoke_b: Vec4f,
    /// rgb = albedo (linear), w unused.
    #[live(vec4(0.7, 0.7, 0.7, 0.0))]
    pub smoke_c: Vec4f,
}

impl DrawSceneSmoke {
    pub fn set_volume(&mut self, v: &SmokeVolume) {
        self.smoke_a = vec4(v.center.x, v.center.y, v.center.z, v.radius.max(0.05));
        self.smoke_b = vec4(v.density.clamp(0.0, 4.0), v.age, v.seed, v.temperature.clamp(0.0, 1.0));
        self.smoke_c = vec4(v.color.x.max(0.0), v.color.y.max(0.0), v.color.z.max(0.0), 0.0);
    }
}
