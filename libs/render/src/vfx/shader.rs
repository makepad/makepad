//! The VFX draw shaders: `DrawSceneVfx` (every particle, expanded on the GPU
//! from burst records — see particles.rs) and `DrawSceneVfxDecal` (device-
//! local surface marks). Both share the blackbody ramp and the flash
//! lights with the smoke clouds (smoke.rs).

use makepad_draw::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    // One instance = one burst record (or one explicit particle). The
    // geometry is a sheet of up to PARTICLE_SHEET quads; `geom_id` is the quad's
    // index, so each quad evaluates its own particle from the closed form
    // in `eval_particle` (particles.rs) — the two are the same expression.
    mod.draw.DrawSceneVfx = mod.std.set_type_default() do #(DrawSceneVfx::script_shader(vm)){
        ..mod.draw.VfxHeat,
        ..mod.draw.VfxFlashLights,
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.CubeVertex, geom.CubeGeom)
        world: varying(vec4f)
        // Premultiplied over: an additive particle writes alpha 0 and only
        // adds light; an alpha one occludes what is behind it.
        alpha_blend: true
        // Billboards are built in view space; their winding is not ours.
        cull_mode: @None
        // Transparent and unordered within a burst: writing depth would
        // punch holes in the particles behind.
        depth_write: false

        atlas: texture_2d(float)
        scene_depth: texture_2d(float)
        // Beside the flash lights' count, not after `fog_color`: a scalar
        // straight after a vec3 takes its fourth lane in std140, a layout
        // Metal has no form for (ANGLE on Metal converts it at every draw).
        fog_density: uniform(0.0)
        // x = 1 when the atlas is resident (else procedural fallbacks); yzw
        // the floor bounce: restitution base and spread, the share of speed
        // along the floor kept (vfx::vfx_ctl, the constants eval_particle
        // uses).
        vfx_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // x = 1: soft particles against `scene_depth`, a hardware depth
        // buffer of a GL-style projection that holds clip z/w on every
        // backend; y, z = its m[2][2], m[3][2]; w unused.
        vfx_depth: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // (linear on, exposure, 1/exposure, emission gain) — the lanes' HDR
        // convention (renderer/settings.rs).
        lin_ctl: uniform(vec4(0.0, 1.0, 1.0, 1.0))
        light_dir: uniform(vec3(0.35, 0.8, 0.45))
        sun_color: uniform(vec3(0.72, 0.72, 0.72))
        sun_sky: uniform(vec3(0.28, 0.28, 0.28))
        fog_color: uniform(vec3(0.75, 0.87, 0.96))
        // The TRUE world camera (the frame's eye, before the stage).
        vfx_eye: uniform(vec4(0.0, 0.0, 0.0, 0.0))

        v_uv: varying(vec2f)
        v_color: varying(vec4f)
        // sprite, life 0..1, variant 0..1, additive
        v_info: varying(vec4f)
        // intensity, lit, view depth, soft distance
        v_look: varying(vec4f)
        v_light: varying(vec3f)
        v_clip: varying(vec4f)
        // The flash lights at the particle: rgb their sum, w the share
        // scattered forward toward the eye; and where they come from, in
        // the quad's frame (as v_light).
        v_local: varying(vec4f)
        v_ldir: varying(vec3f)
        // A capsule streak: the share of the quad's length its segment
        // takes (0 = a round sprite).
        v_streak: varying(float)

        bit: fn(flags: float, b: float) -> float {
            let q = floor(flags / b)
            return q - floor(q * 0.5) * 2.0
        }

        rnd: fn(h: float, k: float, m: float) -> float {
            return fract(sin(h * k) * m)
        }

        // The drag closed form's integrals, (1 - e^-kt)/k and t/k -
        // (1 - e^-kt)/k^2, with a short series as kt -> 0 where the direct
        // form cancels away in f32 (particles.rs `drag_integrals`).
        drag_ab: fn(k: float, t: float) -> vec2 {
            let x = k * t
            if x < 0.1 {
                return vec2(t * (1.0 - x * (0.5 - x * (0.16666667 - x * 0.041666668))), t * t * (0.5 - x * (0.16666667 - x * (0.041666668 - x * 0.008333334))))
            }
            let a = (1.0 - exp(0.0 - x)) / k
            return vec2(a, (t - a) / k)
        }
        // Flight under gravity `gy` (down) and linear drag `k`, `t` seconds
        // from `p0` at `v0`: v(t) = v0 e^-kt + g (1 - e^-kt)/k, integrated
        // (particles.rs `fly`).
        fly_pos: fn(p0: vec3, v0: vec3, gy: float, k: float, t: float) -> vec3 {
            let ab = self.drag_ab(k, t)
            return p0 + v0 * ab.x + vec3(0.0, 0.0 - gy, 0.0) * ab.y
        }
        fly_vel: fn(v0: vec3, gy: float, k: float, t: float) -> vec3 {
            return v0 * exp(0.0 - k * t) + vec3(0.0, 0.0 - gy, 0.0) * self.drag_ab(k, t).x
        }
        // When a fall from `h` above the floor at vertical speed `vy` meets
        // it, within 0..age: the drag-free time and two Newton steps on the
        // drag closed form (particles.rs `hit_time`, the same steps).
        hit_time: fn(h: float, vy: float, gy: float, k: float, age: float) -> float {
            var t = h / max(0.0 - vy, 0.0001)
            if gy > 0.0001 {
                t = (vy + sqrt(vy * vy + 2.0 * gy * h)) / gy
            }
            t = clamp(t, 0.0, age)
            for i in 0..2 {
                let ab = self.drag_ab(k, t)
                let y = h + vy * ab.x - gy * ab.y
                let v = vy * exp(0.0 - k * t) - gy * ab.x
                t = clamp(t - y / min(v, 0.0 - 0.0001), 0.0, age)
            }
            return t
        }

        vertex: fn() {
            let flags = self.p_kind.w
            let explicit = self.bit(flags, 4.0)
            let flat = self.bit(flags, 2.0)
            let collide = self.bit(flags, 1.0)
            let idx = self.geom.geom_id + self.p_extra.w
            let axis = normalize(self.p_dir.xyz + vec3(0.0, 0.00001, 0.0))
            var hint = vec3(0.0, 1.0, 0.0)
            if abs(axis.y) > 0.99 {
                hint = vec3(1.0, 0.0, 0.0)
            }
            let t1 = normalize(cross(hint, axis))
            let t2 = cross(axis, t1)

            var center = self.p_origin.xyz
            var vel = self.p_dir.xyz
            var size = self.p_size.x
            var col = self.p_color
            var rot = self.p_inherit.w
            var life_t = clamp(self.p_origin.w / max(self.p_life.x, 0.001), 0.0, 1.0)
            var variant = fract(self.p_kind.z * 0.618034)
            var alive = 1.0
            if explicit > 0.5 {
                alive = 1.0 - step(0.5, idx)
            } else {
                let count = max(self.p_extra2.x, 1.0)
                let h = idx * 0.618034 + self.p_kind.z * 0.7548777
                let r1 = self.rnd(h, 12.9898, 43758.547)
                let r2 = self.rnd(h, 78.233, 24634.635)
                let r3 = self.rnd(h, 39.4257, 15731.743)
                let r4 = self.rnd(h, 26.651, 29417.23)
                let r5 = self.rnd(h, 91.117, 35729.91)
                let r6 = self.rnd(h, 53.791, 19541.37)
                let birth = self.p_inherit.w + self.p_path.w * (idx + r1) / count
                let age = self.p_origin.w - birth
                let life = mix(self.p_life.x, self.p_life.y, r2)
                alive = (1.0 - step(count - 0.5, idx)) * step(0.0, age) * step(age, life) * step(0.0001, life)
                let t = clamp(age / max(life, 0.0001), 0.0, 1.0)
                let cos_t = 1.0 + (cos(self.p_dir.w) - 1.0) * r3
                let sin_t = sqrt(max(1.0 - cos_t * cos_t, 0.0))
                let phi = r4 * 6.2831853
                let d = axis * cos_t + (t1 * cos(phi) + t2 * sin(phi)) * sin_t
                let speed = mix(self.p_life.z, self.p_life.w, r5)
                let v0 = d * speed + self.p_inherit.xyz
                let jitter = vec3(r6 * 2.0 - 1.0, r1 * 2.0 - 1.0, r3 * 2.0 - 1.0) * self.p_extra.x
                let p0 = self.p_origin.xyz + self.p_path.xyz * (birth - self.p_inherit.w) + jitter
                let k = max(self.p_size.w, 0.001)
                let gy = self.p_size.z
                let a0 = max(age, 0.0)
                center = self.fly_pos(p0, v0, gy, k, a0)
                vel = self.fly_vel(v0, gy, k, a0)
                let ground = self.p_extra.z
                if collide > 0.5 && center.y < ground {
                    // One bounce: the rest of the flight from where it met
                    // the floor, the vertical speed reflected, both damped.
                    let hit = self.hit_time(max(p0.y - ground, 0.0), v0.y, gy, k, a0)
                    let land = self.fly_pos(p0, v0, gy, k, hit)
                    let v = self.fly_vel(v0, gy, k, hit)
                    let rest = self.vfx_ctl.y + self.vfx_ctl.z * r5
                    let bounce = vec3(v.x * self.vfx_ctl.w, abs(v.y) * rest, v.z * self.vfx_ctl.w)
                    center = self.fly_pos(vec3(land.x, ground + 0.01, land.z), bounce, gy, k, a0 - hit)
                    vel = self.fly_vel(bounce, gy, k, a0 - hit)
                }
                let wobble = self.p_extra2.z
                center = center + (t1 * sin(age * 2.7 + r2 * 6.283) + t2 * cos(age * 2.1 + r4 * 6.283)) * wobble
                // A second landing rests on the floor.
                if collide > 0.5 && center.y < ground {
                    center = vec3(center.x, ground + 0.01, center.z)
                    vel = vec3(vel.x, 0.0, vel.z)
                }
                size = mix(self.p_size.x, self.p_size.y, t) * (0.75 + 0.5 * r6)
                col = mix(self.p_color, self.p_color_end, t)
                if self.p_extra2.y > 0.0 {
                    col = vec4(col.x, col.y, col.z, col.w * min(t / self.p_extra2.y, 1.0))
                }
                rot = r2 * 6.2831853 + self.p_look.w * (r3 - 0.5) * 2.0 * age
                life_t = t
                variant = r4
            }

            let cs = cos(rot)
            let sn = sin(rot)
            let corner = self.geom.geom_pos.xy * alive
            var world4 = self.draw_list.view_transform * vec4(center.x, center.y, center.z, 1.0)
            var view_pos = self.draw_pass.camera_view * world4
            // World units to view units: 1 on a window; a stage's scale (an XR box or diorama)
            // reaches the view-space quad through it.
            let vs = length((self.draw_pass.camera_view * (self.draw_list.view_transform * vec4(1.0, 0.0, 0.0, 0.0))).xyz)
            // Quad axes in view space (for lighting the sprite's normals).
            var ax = vec2(cs, sn)
            var streak = 0.0
            if flat > 0.5 {
                // Lying in the plane across the effect's axis: a ground ring,
                // a ripple.
                let wp = center + (t1 * (corner.x * cs - corner.y * sn) + t2 * (corner.x * sn + corner.y * cs)) * size
                world4 = self.draw_list.view_transform * vec4(wp.x, wp.y, wp.z, 1.0)
                view_pos = self.draw_pass.camera_view * world4
            } else {
                var off = vec2(corner.x * cs - corner.y * sn, corner.x * sn + corner.y * cs) * (size * vs)
                var anchor = view_pos.xyz
                let stretch = self.p_look.z
                if stretch > 0.0 && view_pos.z < 0.0 - 0.02 {
                    // A capsule from where the particle was `stretch`
                    // seconds ago to where it is, both ends placed in 3D:
                    // a streak flying at the camera shortens to a round dot
                    // and its length never changes as the view turns.
                    let r = size * vs * 0.5
                    let tw = center - vel * stretch
                    let head = view_pos.xyz
                    var tail = (self.draw_pass.camera_view * (self.draw_list.view_transform * vec4(tw.x, tw.y, tw.z, 1.0))).xyz
                    if tail.z > 0.0 - 0.02 {
                        // Flying past the eye: keep the tail in front of it.
                        tail = head + (tail - head) * ((0.0 - 0.02 - head.z) / (tail.z - head.z))
                    }
                    let sd = head.xy / (0.0 - head.z) - tail.xy / (0.0 - tail.z)
                    let slen = length(sd)
                    let rh = r / (0.0 - head.z)
                    let rt = r / (0.0 - tail.z)
                    if slen > rh * 0.02 {
                        let dir = sd / slen
                        let perp = vec2(0.0 - dir.y, dir.x)
                        // Head corners at the particle, tail corners where
                        // it was; each end capped by its radius.
                        let at_head = step(0.0, corner.x)
                        anchor = mix(tail, head, at_head)
                        off = dir * ((at_head * 2.0 - 1.0) * r) + perp * (corner.y * 2.0 * r)
                        ax = dir
                        streak = min(slen / (slen + rh + rt), 0.98)
                    }
                }
                view_pos = vec4(anchor.x + off.x, anchor.y + off.y, anchor.z, view_pos.w)
            }
            self.world = world4

            let lv = normalize((self.draw_pass.camera_view * (self.draw_list.view_transform * vec4(self.light_dir.x, self.light_dir.y, self.light_dir.z, 0.0))).xyz)
            self.v_light = vec3(dot(lv.xy, ax), dot(lv.xy, vec2(0.0 - ax.y, ax.x)), lv.z)
            // The frame's flashes and lamps at the particle, once per
            // vertex: their sum, where they come from (weighted by
            // brightness) and how much scatters forward to the eye.
            var lsum = vec3(0.0, 0.0, 0.0)
            var lfrom = vec3(0.0, 0.0, 0.0)
            var lfwd = 0.0
            var lw = 0.0
            let to_p = center - self.vfx_eye.xyz
            let eye_ray = to_p / max(length(to_p), 0.0001)
            for li in 0..4 {
                if float(li) >= self.vfx_lcount { break }
                let f = self.vfx_flash(float(li), center, eye_ray)
                let w = dot(f.xyz, vec3(0.2126, 0.7152, 0.0722))
                let to_l = self.vfx_lpos(float(li)).xyz - center
                lsum = lsum + f.xyz
                lfrom = lfrom + to_l * (w / max(length(to_l), 0.0001))
                lfwd = lfwd + f.w * w
                lw = lw + w
            }
            let lf = (self.draw_pass.camera_view * (self.draw_list.view_transform * vec4(lfrom.x, lfrom.y, lfrom.z, 0.0))).xyz
            self.v_ldir = vec3(dot(lf.xy, ax), dot(lf.xy, vec2(0.0 - ax.y, ax.x)), lf.z)
            self.v_local = vec4(lsum.x, lsum.y, lsum.z, lfwd / max(lw, 0.00001))
            self.v_streak = streak
            self.v_uv = self.geom.geom_uv
            self.v_color = col
            self.v_info = vec4(self.p_kind.x, life_t, variant, self.p_kind.y)
            self.v_look = vec4(self.p_look.x, self.p_look.y, 0.0 - view_pos.z, max(self.p_extra.y * vs, 0.001))
            let clip = self.draw_pass.camera_projection * view_pos
            self.v_clip = clip
            self.vertex_pos = clip
            return self.vertex_pos
        }

        cell: fn(col: float, row: float, uv: vec2) -> vec4 {
            let c = clamp(uv, vec2(0.0, 0.0), vec2(1.0, 1.0))
            return self.atlas.sample(vec2((col + 0.02 + c.x * 0.96) / 8.0, (row + 0.02 + c.y * 0.96) / 8.0))
        }

        // Frame `t` (0..1) of a `frames`-frame strip starting at `row`, 8 to
        // a row: the two nearest frames cross-faded, each carried along the
        // puff's motion (swelling, rising) toward the other, so the blend
        // reads as one moving shape rather than two ghosts.
        flip: fn(row: float, frames: float, t: float, uv: vec2) -> vec4 {
            let f = clamp(t, 0.0, 1.0) * (frames - 1.0) * 0.99999
            let f0 = floor(f)
            let f1 = min(f0 + 1.0, frames - 1.0)
            let w = f - f0
            let flow = (uv - vec2(0.5, 0.5)) * 0.045 + vec2(0.0, 0.0 - 0.03)
            let a = self.cell(f0 - floor(f0 / 8.0) * 8.0, row + floor(f0 / 8.0), uv - flow * w)
            let b = self.cell(f1 - floor(f1 / 8.0) * 8.0, row + floor(f1 / 8.0), uv + flow * (1.0 - w))
            return mix(a, b, w)
        }

        pixel: fn() {
            let uv = self.v_uv
            var p = (uv - vec2(0.5, 0.5)) * 2.0
            if self.v_streak > 0.0 {
                // Along a capsule streak: the middle is its segment, the
                // ends its round caps.
                let f = self.v_streak
                let along = max(abs(p.x) - f, 0.0) / (1.0 - f)
                p = vec2(along * (step(0.0, p.x) * 2.0 - 1.0), p.y)
            }
            let d = length(p)
            let sprite = self.v_info.x
            let t = self.v_info.y
            let variant = self.v_info.z
            let atlas_on = self.vfx_ctl.x
            let fireball = step(4.5, sprite) * step(sprite, 5.5)
            // Coverage, emissive boost, and a normal in the quad's frame
            // (x along the quad's first axis, y along its second, which is
            // up the texture).
            var a = 0.0
            var heat = 0.0
            var n = vec3(p.x * 0.6, 0.0 - p.y * 0.6, sqrt(max(1.0 - d * d * 0.36, 0.0)))
            var cool = 0.0
            // A fireball's temperature along the blackbody ramp.
            var temp = 0.0
            if sprite < 0.5 {
                // Dot: a soft glow with a hot centre.
                a = exp(0.0 - d * d * 5.0) * clamp(1.0 - d, 0.0, 1.0)
                heat = a * a
            } else if sprite < 1.5 {
                // Spark: white-hot core fading to its colour.
                let core = clamp(1.0 - d, 0.0, 1.0)
                a = core * core
                heat = core * core * core
            } else if fireball > 0.5 {
                // Fireball (rows 6-7: r heat, g fissures, b optical depth,
                // a coverage): a white-hot ball of burning gas that breaks
                // into glowing fissures in a darkening soot crust, then
                // cools to smoke. The thickest parts burn longest.
                var hot_d = 0.0
                var fissure = 0.5
                if atlas_on > 0.5 {
                    let s = self.flip(6.0, 16.0, t, uv)
                    a = s.w
                    hot_d = s.x
                    fissure = s.y
                    n = normalize(vec3(p.x * 0.6, 0.0 - p.y * 0.6, 0.25 + s.z))
                } else {
                    a = clamp(1.0 - d, 0.0, 1.0)
                    a = a * a
                    hot_d = a
                }
                let plasma = 1.0 - smoothstep(0.1, 0.32, t)
                let veins = clamp((1.0 - t * 1.35) * (0.4 + 0.9 * fissure), 0.0, 1.0)
                temp = max(plasma * mix(0.85, 1.0, hot_d), veins * smoothstep(0.05, 0.6, hot_d))
                cool = smoothstep(0.15, 0.7, t)
            } else if sprite < 3.5 || (sprite > 12.5 && sprite < 13.5) {
                // Smoke, wisp, dust: flipbook density + normal.
                if atlas_on > 0.5 {
                    var s = vec4(0.0, 0.0, 0.0, 0.0)
                    if sprite < 2.5 {
                        s = self.flip(0.0, 16.0, t, uv)
                    } else if sprite < 3.5 {
                        s = self.flip(5.0, 8.0, t, uv)
                    } else {
                        let c = floor(variant * 4.99)
                        s = self.cell(mix(0.0, 3.0 + c, step(0.5, c)), 4.0, uv)
                    }
                    a = s.w
                    n = normalize(vec3(s.x * 2.0 - 1.0, s.y * 2.0 - 1.0, max(s.z, 0.05)))
                } else {
                    a = clamp(1.0 - d, 0.0, 1.0)
                    a = a * a
                }
            } else if sprite < 4.5 {
                // Fire flipbook: heat in r.
                if atlas_on > 0.5 {
                    let s = self.flip(2.0, 16.0, fract(t + variant * 0.35), uv)
                    a = s.w
                    heat = s.x
                } else {
                    a = clamp(1.0 - d, 0.0, 1.0)
                    heat = a
                }
            } else if sprite < 6.5 {
                // Debris chip.
                if atlas_on > 0.5 {
                    let s = self.cell(1.0 + floor(variant * 2.99), 4.0, uv)
                    a = step(0.5, s.w)
                    n = normalize(vec3(s.x * 2.0 - 1.0, s.y * 2.0 - 1.0, max(s.z, 0.05)))
                } else {
                    a = step(max(abs(p.x), abs(p.y)), 0.7)
                }
            } else if sprite < 7.5 {
                // Ring: a bright thin band.
                a = smoothstep(0.62, 0.84, d) * (1.0 - smoothstep(0.86, 1.0, d))
                heat = a * 0.5
            } else if sprite < 8.5 {
                // Droplet: a soft bead with a highlight.
                a = smoothstep(1.0, 0.55, d)
                heat = smoothstep(0.35, 0.0, length(p - vec2(0.0 - 0.25, 0.3))) * 0.8
            } else if sprite < 9.5 {
                // Flash: a hot core and uneven spikes.
                let ang = atan2(p.y, p.x)
                let spikes = pow(max(cos(ang * 3.0 + variant * 6.28), 0.0), 6.0) * 0.75
                    + pow(max(cos(ang * 5.0 + variant * 11.0), 0.0), 10.0) * 0.5
                let core = clamp(1.0 - d * 1.6, 0.0, 1.0)
                a = clamp(core * core + spikes * clamp(1.0 - d, 0.0, 1.0), 0.0, 1.0)
                heat = core * core
            } else if sprite < 10.5 {
                // Star: four thin spikes and a glow.
                let sx = clamp(1.0 - abs(p.y) * 10.0, 0.0, 1.0) * clamp(1.0 - abs(p.x), 0.0, 1.0)
                let sy = clamp(1.0 - abs(p.x) * 10.0, 0.0, 1.0) * clamp(1.0 - abs(p.y), 0.0, 1.0)
                let core = exp(0.0 - d * d * 12.0)
                a = clamp(sx + sy + core, 0.0, 1.0)
                heat = core
            } else if sprite < 11.5 {
                // Rain streak: thin across, soft at both ends.
                a = (1.0 - smoothstep(0.1, 0.9, abs(p.y))) * smoothstep(1.0, 0.4, abs(p.x))
            } else if sprite > 13.5 {
                // Square: the whole quad is one flat face.
                a = 1.0
                n = vec3(0.0, 0.0, 1.0)
                heat = 0.0
            } else {
                // Snowflake.
                a = smoothstep(1.0, 0.3, d)
            }
            if self.v_streak > 0.0 {
                // A streak fades toward where it was.
                a = a * mix(0.45, 1.0, uv.x)
            }
            a = a * self.v_color.w
            if a < 0.002 {
                discard()
            }
            let add = self.v_info.w

            // Soft particles: fade out as the particle meets the scene
            // behind it, and hide it where the scene is in front.
            if self.vfx_depth.x > 0.5 {
                let ndc = self.v_clip.xy / self.v_clip.w
                let suv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5)
                let zd = self.scene_depth.sample_nearest(suv).x
                if zd < 0.99999 {
                    let scene_z = self.vfx_depth.z / (zd + self.vfx_depth.y)
                    let gap = scene_z - self.v_look.z
                    if gap <= 0.0 {
                        discard()
                    }
                    a = a * clamp(gap / self.v_look.w, 0.0, 1.0)
                }
            }

            var base = self.v_color.xyz
            if self.lin_ctl.x > 0.5 {
                base = base * (base * (base * 0.305306011 + vec3(0.682171111, 0.682171111, 0.682171111)) + vec3(0.012522878, 0.012522878, 0.012522878))
            }
            // Emissive in display units (HDR: pre-divided by exposure so an
            // intensity of 1 lands at display white, above that blooms).
            var glow = self.v_look.x
            if self.lin_ctl.x > 0.5 {
                glow = glow * self.lin_ctl.z
            }
            // Hot cores go white, except flames, whose cores go yellow: an
            // orange mixed toward white reads as peach-pink.
            let is_fire = step(3.5, sprite) * step(sprite, 4.5)
            let hot = mix(base, mix(vec3(1.0, 1.0, 1.0), vec3(1.0, 0.72, 0.22), is_fire), clamp(heat * 0.7, 0.0, 1.0))
            var emissive = hot * glow * (1.0 + heat * 1.5)
            if fireball > 0.5 {
                // The blackbody ramp in the layer's hue (normalised, so a
                // tinted fireball burns in its own colour); its white-hot
                // peak lands near twice the layer's intensity.
                let tint = base / max(max(base.x, max(base.y, base.z)), 0.001)
                emissive = self.blackbody(temp) * tint * (glow * 0.25)
            }
            // Sun + sky on the sprite's normal, wrapped so the shadow side
            // of a puff is dim rather than black; then the flash lights,
            // wrapped the same way, plus what scatters through the puff
            // toward the eye when a light is behind it.
            let ndl = clamp(dot(n, normalize(self.v_light)) * 0.6 + 0.4, 0.0, 1.0)
            let lfrom = self.v_ldir / max(length(self.v_ldir), 0.00001)
            let lndl = clamp(dot(n, lfrom) * 0.55 + 0.45, 0.0, 1.0)
            let flashes = self.v_local.xyz * (lndl + 0.65 * self.v_local.w)
            let lit_rgb = base * (self.sun_color * ndl + self.sun_sky + flashes)
            let lit = clamp(self.v_look.y + cool, 0.0, 1.0)
            var rgb = mix(emissive, lit_rgb, lit)
            if fireball > 0.5 {
                rgb = lit_rgb * lit + emissive
            }
            let fog = 1.0 - exp(0.0 - self.v_look.z * self.fog_density)
            if add > 0.5 {
                rgb = rgb * (1.0 - fog)
                return vec4(rgb.x * a, rgb.y * a, rgb.z * a, 0.0)
            }
            rgb = mix(rgb, self.fog_color, fog)
            return vec4(rgb.x * a, rgb.y * a, rgb.z * a, a)
        }

        fragment: fn() {
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)
        }
    }

    // A device-local surface mark: an oriented rectangle lying on its
    // surface (the CPU lifts it 4 mm off it), procedural per kind. Albedo
    // times the frame's ambient + sun, so a mark sits in the scene's light
    // rather than glowing in the dark; pressed marks (holes, craters,
    // prints) tilt that light with their height field's slope, and fresh
    // hot marks glow along the blackbody ramp as they cool.
    mod.draw.DrawSceneVfxDecal = mod.std.set_type_default() do #(DrawSceneVfxDecal::script_shader(vm)){
        ..mod.draw.VfxHeat,
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.CubeVertex, geom.CubeGeom)
        world: varying(vec4f)
        v_uv: varying(vec2f)
        alpha_blend: true
        cull_mode: @None
        depth_write: false
        // Ambient + sun reaching a surface, in the lane's units.
        decal_light: uniform(vec3(1.0, 1.0, 1.0))
        // Toward the sun (unit), for marks pressed into the ground.
        decal_sun: uniform(vec3(0.3, 0.8, 0.2))
        lin_ctl: uniform(vec4(0.0, 1.0, 1.0, 1.0))

        vertex: fn() {
            let normal = normalize(self.d_normal.xyz)
            let along = normalize(self.d_dir.xyz)
            let across = cross(normal, along)
            let corner = self.geom.geom_pos
            let w = self.d_pos.xyz + along * (corner.x * 2.0 * self.d_pos.w) + across * (corner.y * 2.0 * self.d_normal.w)
            self.world = self.draw_list.view_transform * vec4(w.x, w.y, w.z, 1.0)
            self.v_uv = self.geom.geom_uv
            self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
            return self.vertex_pos
        }

        hash2: fn(q: vec2) -> float {
            return fract(sin(dot(q, vec2(127.1, 311.7))) * 43758.5453)
        }
        noise2: fn(q: vec2) -> float {
            let i = floor(q)
            let f = fract(q)
            let u = f * f * (vec2(3.0, 3.0) - f * 2.0)
            let a = self.hash2(i)
            let b = self.hash2(i + vec2(1.0, 0.0))
            let c = self.hash2(i + vec2(0.0, 1.0))
            let e = self.hash2(i + vec2(1.0, 1.0))
            return mix(mix(a, b, u.x), mix(c, e, u.x), u.y)
        }
        // Pressed marks as height fields over the decal's square (-1..1,
        // x along the toe / travel), < 0 pressed in, > 0 the pushed-up rim.
        // A bullet hole: a deep pit and a lip chipped unevenly round it.
        hole_h: fn(q: vec2) -> float {
            let d = length(q)
            let chips = 0.6 + 0.8 * self.noise2(vec2(atan2(q.y, q.x) * 2.5 + self.d_extra.x * 17.0, 0.5))
            let pit = 1.0 - smoothstep(0.0, 0.42, d)
            let lip = smoothstep(0.32, 0.5, d) * (1.0 - smoothstep(0.5, 0.9, d))
            return -pit + lip * 0.35 * chips
        }
        // A blast crater: a shallow bowl with a thrown-up lip, ragged.
        crater_h: fn(q: vec2) -> float {
            let r = length(q) + (self.noise2(q * 4.0 + vec2(self.d_extra.x * 17.0, 3.1)) - 0.5) * 0.25
            let bowl = 1.0 - smoothstep(0.0, 0.62, r)
            let lip = smoothstep(0.45, 0.68, r) * (1.0 - smoothstep(0.68, 0.98, r))
            return -bowl * bowl + lip * 0.3
        }
        print_h: fn(q: vec2) -> float {
            let sole = length(vec2((q.x - 0.22) / 0.58, q.y / 0.34))
            let heel = length(vec2((q.x + 0.58) / 0.3, q.y / 0.28))
            let d = min(sole, heel)
            let inside = 1.0 - smoothstep(0.55, 1.0, d)
            let rim = smoothstep(0.8, 1.05, d) * (1.0 - smoothstep(1.05, 1.5, d))
            return -inside * (1.0 + 0.14 * sin(q.x * 24.0)) + rim * 0.3
        }
        track_h: fn(q: vec2, len: float) -> float {
            let ay = abs(q.y)
            let inside = 1.0 - smoothstep(0.6, 0.78, ay)
            let rim = smoothstep(0.7, 0.86, ay) * (1.0 - smoothstep(0.9, 1.0, ay))
            let lugs = 0.22 * sin(q.x * len * 26.0 + ay * 5.0)
            return -inside * (1.0 + lugs) + rim * 0.35
        }
        mark_h: fn(q: vec2, kind: float, len: float) -> float {
            if kind < 0.5 {
                return self.hole_h(q)
            }
            if kind < 1.5 {
                return self.crater_h(q)
            }
            if kind < 8.5 {
                return self.print_h(q)
            }
            return self.track_h(q, len)
        }
        fbm2: fn(q: vec2) -> float {
            return self.noise2(q) * 0.55 + self.noise2(q * 2.1 + vec2(5.2, 1.3)) * 0.3 + self.noise2(q * 4.3 + vec2(1.7, 9.2)) * 0.15
        }
        // A pressed mark's surface normal: the decal's own tilted by the
        // height field's slope, `depth` metres deep at full height.
        mark_normal: fn(q: vec2, kind: float, depth: float) -> vec3 {
            let half_len = max(self.d_pos.w, 0.001)
            let half_w = max(self.d_normal.w, 0.001)
            let e = 0.035
            let gx = (self.mark_h(q + vec2(e, 0.0), kind, half_len) - self.mark_h(q - vec2(e, 0.0), kind, half_len)) / (2.0 * e * half_len)
            let gy = (self.mark_h(q + vec2(0.0, e), kind, half_len) - self.mark_h(q - vec2(0.0, e), kind, half_len)) / (2.0 * e * half_w)
            let up = normalize(self.d_normal.xyz)
            let along = normalize(self.d_dir.xyz)
            let across = cross(up, along)
            return normalize(up - along * (gx * depth) - across * (gy * depth))
        }
        // How a surface turned to `n` catches the sun, against the flat
        // surface around it: below 1 in its own shade, above 1 lit.
        sun_ratio: fn(n: vec3) -> float {
            let up = normalize(self.d_normal.xyz)
            let sun = normalize(self.decal_sun + vec3(0.0, 0.001, 0.0))
            let flat = 0.45 + 0.55 * max(dot(up, sun), 0.0)
            return (0.45 + 0.55 * max(dot(n, sun), 0.0)) / flat
        }

        pixel: fn() {
            let p = (self.v_uv - vec2(0.5, 0.5)) * 2.0
            let d = length(p)
            let kind = self.d_dir.w
            let seed = self.d_extra.x * 17.0
            let nz = self.fbm2(p * 3.0 + vec2(seed, seed * 1.3))
            let age = self.d_extra.y
            var rgb = vec3(0.0, 0.0, 0.0)
            var a = 0.0
            // Light of its own (a fresh hot mark), linear.
            var emit = vec3(0.0, 0.0, 0.0)
            if kind < 0.5 {
                // Bullet hole: a dark puncture with a scorched rim, its pit
                // and chipped lip in relief; the torn edge glows for a
                // moment after the hit.
                let rim = smoothstep(0.42, 0.82, d)
                rgb = mix(vec3(0.012, 0.011, 0.010), vec3(0.105, 0.075, 0.045), rim)
                a = (1.0 - smoothstep(0.78, 1.0, d)) * mix(0.94, 0.72, rim)
                rgb = rgb * self.sun_ratio(self.mark_normal(p, kind, max(self.d_pos.w, 0.001) * 0.6))
                let edge = smoothstep(0.15, 0.35, d) * (1.0 - smoothstep(0.35, 0.6, d))
                emit = self.blackbody(0.55) * (exp(0.0 - age * 9.0) * edge * 0.6)
            } else if kind < 1.5 {
                // Scorch: a shallow crater of soot, ragged at the edge,
                // cracked outward from its centre, its floor laced with
                // embers that cool from orange to dull red over a few
                // seconds.
                let r = d + (nz - 0.5) * 0.45
                rgb = mix(vec3(0.01, 0.009, 0.008), vec3(0.08, 0.05, 0.03), smoothstep(0.2, 0.9, r))
                a = (1.0 - smoothstep(0.45, 1.0, r)) * 0.92
                let ang = atan2(p.y, p.x)
                let cracks = pow(max(cos(ang * 7.0 + seed + nz * 5.0), 0.0), 28.0) * smoothstep(0.15, 0.3, d) * (1.0 - smoothstep(0.55, 0.95, d))
                rgb = rgb * (1.0 - 0.7 * cracks) * self.sun_ratio(self.mark_normal(p, kind, max(self.d_pos.w, 0.001) * 0.25))
                let ridged = 1.0 - abs(self.fbm2(p * 5.0 + vec2(seed * 1.7, 2.3)) * 2.0 - 1.0)
                let ember = exp(0.0 - age * 1.4) * smoothstep(0.55, 0.85, ridged) * (1.0 - smoothstep(0.15, 0.65, d))
                emit = self.blackbody(mix(0.3, 0.7, ember)) * ember
            } else if kind < 2.5 {
                // Blood: a splat of blobs and droplets.
                let r = d + (nz - 0.5) * 0.9
                let drops = step(0.78, self.fbm2(p * 7.0 + vec2(seed * 2.0, 3.0))) * (1.0 - smoothstep(0.7, 1.0, d))
                a = max(1.0 - smoothstep(0.35, 0.55, r), drops) * 0.9
                rgb = vec3(0.16, 0.01, 0.01) * (0.7 + 0.3 * nz)
            } else if kind < 3.5 {
                // Dirt splash.
                let r = d + (nz - 0.5) * 0.7
                a = (1.0 - smoothstep(0.3, 0.95, r)) * 0.75
                rgb = vec3(0.22, 0.17, 0.11) * (0.8 + 0.4 * nz)
            } else if kind < 4.5 {
                // Skid: tread ribs across a dark band, feathered at the sides.
                let ribs = 0.75 + 0.25 * sin(p.y * 22.0)
                let side = 1.0 - smoothstep(0.55, 1.0, abs(p.y))
                a = side * ribs * (0.55 + 0.25 * nz)
                rgb = vec3(0.02, 0.02, 0.02)
            } else if kind < 5.5 {
                // Crack: dark radial fractures.
                let ang = atan2(p.y, p.x)
                let lines = pow(max(cos(ang * 5.0 + seed + nz * 3.0), 0.0), 40.0)
                a = (lines + (1.0 - smoothstep(0.0, 0.15, d))) * (1.0 - smoothstep(0.6, 1.0, d)) * 0.85
                rgb = vec3(0.03, 0.03, 0.03)
            } else if kind < 6.5 {
                // Energy burn: charred centre, tinted rim.
                let rim = smoothstep(0.28, 0.76, d)
                rgb = mix(vec3(0.008, 0.008, 0.009), self.d_color.xyz * 0.48, rim)
                a = (1.0 - smoothstep(0.68, 1.0, d)) * mix(0.94, 0.66, rim)
            } else if kind < 7.5 {
                // Wet patch: darkens whatever it lies on.
                let r = d + (nz - 0.5) * 0.6
                a = (1.0 - smoothstep(0.4, 1.0, r)) * 0.4
                rgb = vec3(0.0, 0.0, 0.0)
            } else {
                // Footprint / tyre track: the ground pressed in. The height
                // field's slope tilts the surface normal (a few cm deep), lit
                // by the sun against the flat ground around it: the sun side
                // of the dent falls into shade, the far wall and the rim
                // catch light, and the packed floor is a little darker. The
                // tint is the ground's own lit colour (sand, snow).
                let h = self.mark_h(p, kind, max(self.d_pos.w, 0.001))
                let shade = self.sun_ratio(self.mark_normal(p, kind, 0.03)) * (1.0 - 0.3 * clamp(-h, 0.0, 1.0))
                if shade < 1.0 {
                    rgb = vec3(0.0, 0.0, 0.0)
                    a = min((1.0 - shade) * 1.6, 0.85)
                } else {
                    rgb = vec3(1.0, 1.0, 1.0)
                    a = min((shade - 1.0) * 1.2, 0.5)
                }
                // Feathered at the square's edge (a track's ends join the next link).
                let edge = mix(max(abs(p.x), abs(p.y)), abs(p.y), step(8.5, kind))
                a = a * (1.0 - smoothstep(0.92, 1.0, edge))
            }
            if kind < 5.5 || kind > 6.5 {
                rgb = rgb * self.d_color.xyz
            }
            // The kinds above are authored in display terms: linearise for
            // the HDR lane, then light them like the surface under them.
            if self.lin_ctl.x > 0.5 {
                rgb = rgb * rgb
            }
            rgb = rgb * self.decal_light
            a = a * self.d_color.w
            if a < 0.003 {
                discard()
            }
            // Its own light adds over whatever it covers (display units,
            // pre-exposed on the HDR lane like every emitter).
            emit = emit * (self.d_color.w * self.lin_ctl.z)
            return vec4(rgb.x * a + emit.x, rgb.y * a + emit.y, rgb.z * a + emit.z, a)
        }

        fragment: fn() {
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)
        }
    }
}

/// One particle burst record per instance: the fields ARE
/// [`crate::particles::ParticleInstance`], vec4-packed.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneVfx {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub p_origin: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub p_dir: Vec4f,
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub p_path: Vec4f,
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub p_inherit: Vec4f,
    #[live(vec4(1.0, 1.0, 0.0, 0.0))]
    pub p_life: Vec4f,
    #[live(vec4(0.1, 0.1, 0.0, 0.0))]
    pub p_size: Vec4f,
    #[live(vec4(1.0, 1.0, 1.0, 1.0))]
    pub p_color: Vec4f,
    #[live(vec4(1.0, 1.0, 1.0, 0.0))]
    pub p_color_end: Vec4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub p_look: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub p_kind: Vec4f,
    #[live(vec4(0.0, 0.1, -1000000000.0, 0.0))]
    pub p_extra: Vec4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub p_extra2: Vec4f,
}

impl DrawSceneVfx {
    pub fn set_record(&mut self, r: &crate::particles::ParticleInstance) {
        self.p_origin = r.origin;
        self.p_dir = r.dir;
        self.p_path = r.path;
        self.p_inherit = r.inherit;
        self.p_life = r.life;
        self.p_size = r.size;
        self.p_color = r.color;
        self.p_color_end = r.color_end;
        self.p_look = r.look;
        self.p_kind = r.kind;
        self.p_extra = r.extra;
        self.p_extra2 = r.extra2;
    }
}

/// One surface mark per instance.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneVfxDecal {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
    /// xyz centre (lifted), w half length.
    #[live(vec4(0.0, 0.0, 0.0, 0.1))]
    pub d_pos: Vec4f,
    /// xyz normal, w half width.
    #[live(vec4(0.0, 1.0, 0.0, 0.1))]
    pub d_normal: Vec4f,
    /// xyz in-plane axis, w kind.
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub d_dir: Vec4f,
    /// rgb tint, a opacity (already faded).
    #[live(vec4(1.0, 1.0, 1.0, 1.0))]
    pub d_color: Vec4f,
    /// x seed, y age in seconds, zw unused.
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub d_extra: Vec4f,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoke::DrawSceneSmoke;
    use makepad_draw::makepad_platform::makepad_script::script_eval;
    use makepad_render_graph::DrawSceneTexture;

    /// The crate's shaders as a running renderer registers them, then `f`.
    fn with_vm(f: impl FnOnce(&mut ScriptVm)) {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw:mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            crate::script_mod(vm);
            f(vm);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "script errors: {errors:#?}");
        });
    }

    /// Compiles for WebGL2 and every native backend, inside one draw call's
    /// uniform floats and texture bindings (WebGL2: 16 fragment units).
    fn check(vm: &mut ScriptVm, program: ScriptValue, vars: &mut DrawVars, name: &str) {
        use makepad_draw::makepad_platform::{DRAW_CALL_MAX_UNIFORM_FLOATS, DRAW_CALL_TEXTURE_SLOTS};
        let program = program.as_object().unwrap_or_else(|| panic!("{name} declared"));
        crate::shaders::compile_scene_webgl2(vm, program, name);
        crate::shaders::check_scene_backends(vm, program, name);
        let id = vars.shader_id_in(vm).unwrap_or_else(|| panic!("{name} registered"));
        let mapping = &vm.cx().draw_shaders[id.index].mapping;
        assert!(mapping.dyn_uniforms.total_slots <= DRAW_CALL_MAX_UNIFORM_FLOATS, "{name}: {} uniform floats", mapping.dyn_uniforms.total_slots);
        assert!(mapping.textures.len() <= DRAW_CALL_TEXTURE_SLOTS.min(16), "{name}: {} textures", mapping.textures.len());
    }

    #[test]
    fn particle_and_decal_programs_compile_inside_their_budgets() {
        with_vm(|vm| {
            let program = script_eval!(vm, { mod.draw.DrawSceneVfx });
            let mut draw = DrawSceneVfx::script_new_with_default(vm);
            check(vm, program, &mut draw.draw_vars, "DrawSceneVfx");
            let program = script_eval!(vm, { mod.draw.DrawSceneVfxDecal });
            let mut draw = DrawSceneVfxDecal::script_new_with_default(vm);
            check(vm, program, &mut draw.draw_vars, "DrawSceneVfxDecal");
        });
    }

    #[test]
    fn smoke_and_composite_programs_compile_inside_their_budgets() {
        with_vm(|vm| {
            let program = script_eval!(vm, { mod.draw.DrawSceneSmoke });
            let mut draw = DrawSceneSmoke::script_new_with_default(vm);
            check(vm, program, &mut draw.draw_vars, "DrawSceneSmoke");
            let program = script_eval!(vm, { mod.draw.DrawSceneTexture });
            let mut draw = DrawSceneTexture::script_new_with_default(vm);
            check(vm, program, &mut draw.draw_super.draw_vars, "DrawSceneTexture");
        });
    }
}
