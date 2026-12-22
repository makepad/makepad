//! The engine's own material programs, written in Splash: the hook-aware
//! lighting composition, the Unlit kind, the error material and the IBL
//! lighting feature. Each is a set of method overrides a program installs on
//! the Pbr lane (see `pbr.rs` in makepad-render for the call sites).
//!
//! The lane's contract these rely on: `mat_compose(albedo, metal, a, s, l,
//! ss, sa, sl, n, ldir, v, sun_rad, f, lobe)` builds the lit colour from the
//! ambient diffuse (a), sun diffuse (s), legacy lamp diffuse (l), sun
//! specular (ss), ambient specular (sa), clustered-light total (sl), the
//! normal, the sun direction, the view direction, the sun's radiance, its
//! Fresnel term and its specular lobe; `mat_light`, `mat_lighting` and
//! `mat_ambient` exist with stock bodies; `params` is the material's vec4;
//! `v_csm` is the true world position; `detail_map` is free on the lane;
//! `ibl_ctl` is the lane's control of the IBL lookups (y: its scale on the
//! map, z: 1 while the fill comes from the map), written per draw;
//! `ibl_active_probes` names up to four local probes for the draw (-1
//! none), read by `sky_env_lit_at(wp, r, rough, vis)`;
//! `coat_treeline(env, r)` is what the lane's clear coat paints over the
//! horizon of its reflection `env` along `r`.
use makepad_draw::*;
use makepad_draw::makepad_platform::makepad_script::script_eval;
use crate::ibl::{
    LOCAL_PROBE_LEVELS, LOCAL_PROBE_LEVEL_ORIGINS, LOCAL_PROBE_LEVEL_SIZES, LOCAL_PROBE_META_TEXEL, LOCAL_PROBE_RECORD_TEXEL,
    LOCAL_PROBE_SLOT_W, LUMINANCE,
};

script_mod! {
    use mod.prelude.widgets_internal.*

    // One wall fragment describes a ray from a pane into a room. Coordinates
    // are in cells, with the pane at z = 0 and the rear wall at z = 1.
    mod.draw.SceneInterior = {
        // Optional atlas lookup. The analytic sky supplies the same
        // direction until the first prefiltered map reaches this view.
        mat_reflection: fn(at: vec3, r: vec3, rough: float) -> vec3 {
            if self.ibl_ctl.x > 0.5 {
                return self.mat_ibl_lookup(r, rough).xyz * self.ibl_ctl.y
            }
            return self.sky_env_lit_at(at, r, rough, 1.0)
        }

        mat_room_seed: fn(id: vec3) -> vec3 {
            var p = fract(id * vec3(0.1031, 0.11369, 0.13787))
            p = p + dot(p, p.yzx + vec3(19.19))
            return fract((p.xxy + p.yxx) * p.zyx)
        }

        mat_room_box: fn(uv: vec2, dir: vec2, seed: vec3, pixel: float, sky: vec3, sun: vec3) -> vec3 {
            // The sign of each ray component selects the only candidate
            // wall on that axis. Parallel rays meet the rear wall instead.
            let side = step(vec2(0.0), dir)
            let reach = mix(uv, vec2(1.0) - uv, side) / max(abs(dir), vec2(0.00001))
            let depth = min(1.0, min(reach.x, reach.y))
            let hit = uv + dir * depth
            let wall_x = step(reach.x, min(1.0, reach.y))
            let wall_y = step(reach.y, min(1.0, reach.x))
            let floor_hit = wall_y * (1.0 - side.y)
            let ceiling_hit = wall_y * side.y
            let office = step(0.66, seed.z)
            let paint = mix(vec3(0.91, 0.67, 0.43), vec3(0.32, 0.67, 0.74), office)
            let timber = mix(vec3(0.22, 0.095, 0.035), vec3(0.08, 0.18, 0.19), office)
            let room = mix(paint * (0.53 + 0.38 * seed.x), timber, floor_hit)
            let finish = mix(room, vec3(0.91, 0.94, 0.96), ceiling_hit)
            let edge = min(min(hit.x, 1.0 - hit.x) + wall_x, min(hit.y, 1.0 - hit.y) + wall_y)
            let corner = 0.63 + 0.37 * smoothstep(0.0, 0.14, edge)
            let bounce = (sky * 0.34 + sun * 0.23) * (1.0 - 0.59 * depth)
            let lamp = mix(vec3(2.4, 1.11, 0.32), vec3(0.46, 1.14, 1.45), office)
            let bright = smoothstep(0.58, 0.66, seed.y)
            let lamp_x = 0.29 + seed.x * 0.42
            let light = vec2(hit.x - lamp_x, hit.y - 0.66)
            let pool = 1.0 / (1.0 + dot(light, light) * 11.0)
            let illum = bounce + lamp * (0.048 + bright * (0.22 + 0.74 * pool))
            var color = finish * illum * (corner * (1.0 - wall_x * (0.12 + 0.26 * side.x)))
            // A recessed wall picture, a lamp and desk midway to the back,
            // then woven curtains or a partially lowered Venetian blind.
            let frame = abs(hit - vec2(0.71 - seed.x * 0.36, 0.62)) - vec2(0.17, 0.115)
            let art = max(frame.x, frame.y)
            let aa = max(0.001, pixel * (0.55 + length(dir)))
            let panel = mix(timber * 0.24, paint * (0.08 + 0.24 * hit.x), 1.0 - smoothstep(-0.027 - aa, -0.027 + aa, art))
            color = mix(color, panel * illum, (1.0 - wall_x) * (1.0 - wall_y) * (1.0 - smoothstep(-aa, aa, art)))
            let plane = uv + dir * 0.53
            let visible = smoothstep(0.53 - aa, 0.53 + aa, depth)
            let desk = max(abs(plane.x - (0.6 - seed.y * 0.35)) - 0.3, plane.y - (0.19 + seed.z * 0.13))
            let stem = max(abs(plane.x - lamp_x) - 0.008, plane.y - 0.53)
            let shade = max(abs(plane.x - lamp_x) - 0.068 + (plane.y - 0.52) * 0.23, abs(plane.y - 0.53) - 0.055)
            let solid = min(desk, stem)
            color = mix(color, timber * illum * 0.39, visible * (1.0 - smoothstep(-aa, aa, solid)))
            color = mix(color, lamp * (0.16 + 1.15 * bright), visible * (1.0 - smoothstep(-aa, aa, shade)))
            let fabric = uv + dir * 0.042
            let folds = 0.74 + 0.26 * sin(97.0 * fabric.x) * (1.0 - smoothstep(0.015, 0.055, pixel))
            let curtain = abs(fabric.x - 0.5) - 0.48 + 0.21 * seed.x
            let drape = smoothstep(-pixel, pixel, curtain) * (1.0 - office)
            let stripe = abs(fract(17.0 * fabric.y) - 0.5)
            let slats = mix(1.0 - smoothstep(0.22, 0.32, stripe), 0.54, smoothstep(0.012, 0.042, pixel))
            let shade_line = 0.29 + 0.69 * seed.x
            let blinds = slats * smoothstep(shade_line - pixel, shade_line + pixel, fabric.y) * step(0.35, seed.z)
            let cloth = (bounce + lamp * (0.09 + bright * 0.31)) * mix(paint * folds, vec3(0.71, 0.73, 0.69), blinds)
            return mix(color, cloth, max(drape, 0.84 * blinds) * step(0.042, depth))
        }

        // The room pictures (custom_material.rs MaterialInputs::rooms): the
        // first colour layer, the first depth layer, how many rooms. None
        // here, where mat_interior draws its analytic room.
        mat_room_layers: fn() -> vec3 { return vec3(0.0, 0.0, 0.0) }
        mat_picture: fn(p: vec3, dx: vec2, dy: vec2) -> vec4 { return vec4(0.0, 0.0, 0.0, 0.0) }
        mat_picture_colour: fn(p: vec3, dx: vec2, dy: vec2) -> vec4 { return vec4(0.0, 0.0, 0.0, 0.0) }
        mat_picture_here: fn(p: vec3) -> vec4 { return vec4(0.0, 0.0, 0.0, 0.0) }
        mat_picture_colour_here: fn(p: vec3) -> vec4 { return vec4(0.0, 0.0, 0.0, 0.0) }

        // Where the room pictures hold the point q (-1..1 across and up a
        // picture's opening) of room r: its half of the layer, kept clear of
        // the picture's edges so no filter reaches the other room.
        mat_room_uv: fn(q: vec2, r: float) -> vec2 {
            let v = clamp(0.5 - q.y * 0.5, 0.004, 0.996)
            let half = r - floor(r * 0.5) * 2.0
            return vec2(clamp(0.5 + q.x * 0.5, 0.002, 0.998), (v + half) * 0.5)
        }

        // The furnished room r seen from the point p of its opening (-1..1
        // across and up) along `ray`, the same units per room depth. A point
        // t of the depth in lands at p / (1 + t) in the picture (rear wall at
        // half size), so walls, floor and ceiling keep one exact vanishing
        // point. Near, the picture's depth is marched and furniture shifts
        // against the walls; `near` 0 takes the room's shell alone.
        mat_room_view: fn(r: float, p: vec2, ray: vec2, near: float, dx: vec2, dy: vec2) -> vec3 {
            let layers = self.mat_room_layers()
            let side = step(vec2(0.0, 0.0), ray) * 2.0 - vec2(1.0, 1.0)
            let reach = (side - p) / (side * max(abs(ray), vec2(0.00001, 0.00001)))
            let shell = clamp(min(reach.x, reach.y), 0.0, 1.0)
            var t = shell
            if near > 0.0 {
                let file = floor(r * 0.5)
                let page = floor(file / 3.0)
                let channel = file - page * 3.0
                let pick = vec3(1.0 - step(0.5, channel), step(0.5, channel) * (1.0 - step(1.5, channel)), step(1.5, channel))
                var before = 0.0
                var gap = 0.0
                var found = 0.0
                for i in 0..10 {
                    if found < 0.5 {
                        let at = shell * (float(i) + 1.0) * 0.1
                        let uv = self.mat_room_uv((p + ray * at) / (1.0 + at), r)
                        let depth = dot(self.mat_picture(vec3(uv.x, uv.y, layers.y + page), dx, dy).xyz, pick)
                        let over = at - depth
                        if over > 0.0 {
                            // The crossing lies between the last two reads.
                            t = mix(before, at, clamp(gap / max(gap + over, 0.00001), 0.0, 1.0))
                            found = 1.0
                        } else {
                            before = at
                            gap = 0.0 - over
                        }
                    }
                }
                t = mix(shell, t, near)
            }
            let uv = self.mat_room_uv((p + ray * t) / (1.0 + t), r)
            let scale = 1.0 / (1.0 + t)
            return self.mat_picture_colour(vec3(uv.x, uv.y, layers.x + floor(r * 0.5)), dx * scale, dy * scale).xyz
        }

        // The share of a pixel `f` wide that a band covers, `d` inside
        // (positive) or outside its edge.
        mat_cover: fn(d: float, f: float) -> float {
            return clamp(d / max(f, 0.00001) + 0.5, 0.0, 1.0)
        }

        // A glazed facade in front of furnished rooms. `wall` is the lit
        // surface around the glass (spandrels, piers, frames).
        // grid = (pane width, storey height, panes a room spans, room depth),
        // metres; opening = (half a mullion's width, the glass's sill and head
        // height within the storey, how far its panes lean out of true, in
        // radians); look = (light the glass lets through, its reflectance seen
        // square on, the rooms' daylight against the sky's, a seed).
        // A room runs behind its mullions, so an open-plan floor reads as one.
        mat_facade: fn(wall: vec3, grid: vec4, opening: vec4, look: vec4) -> vec3 {
            let at = self.mat_pos()
            let to_eye = self.toward_eye(at)
            let v = normalize(to_eye)
            let n0 = self.mat_geo_normal()
            let n = n0 * mix(-1.0, 1.0, step(0.0, dot(v, n0)))
            let h = vec3(n.z, 0.0, 0.0 - n.x)
            let tangent = h / max(length(h), 0.00001)
            let m = vec2(dot(at, tangent), at.y)
            let mx = dFdx(m)
            let my = dFdy(m)
            let foot = abs(mx) + abs(my)
            if abs(n.y) > 0.5 { return wall }
            let cell = m / max(grid.xy, vec2(0.001, 0.001))
            let id = floor(cell)
            let inside = fract(cell) * grid.xy
            // The glass's share of the pixel, both ways box-filtered: a
            // mullion thinner than the pixel fades to its mean, never flickers.
            let across = self.mat_cover(min(inside.x, grid.x - inside.x) - opening.x, foot.x)
            let up = self.mat_cover(min(inside.y - opening.y, opening.z - inside.y), foot.y)
            let far_x = smoothstep(0.35, 0.9, foot.x / grid.x)
            let far_y = smoothstep(0.35, 0.9, foot.y / grid.y)
            let glass = mix(across, 1.0 - 2.0 * opening.x / grid.x, far_x) * mix(up, (opening.z - opening.y) / grid.y, far_y)
            if glass <= 0.002 { return wall }

            let plane = floor(dot(at, n) * 0.73 + 0.31) + look.w
            let pane = self.mat_room_seed(vec3(id.x, id.y, plane + 3.0))
            let calm = 1.0 - max(far_x, far_y)
            // Every pane sits a little out of true: a reflection breaks at
            // each mullion instead of running on like one mirror.
            let lean = (pane.xy - vec2(0.5, 0.5)) * (2.0 * opening.w * calm)
            let bow = (fract(cell) - vec2(0.5, 0.5)) * (opening.w * calm)
            let gn = normalize(n + tangent * (lean.x + bow.x) + vec3(0.0, lean.y + bow.y, 0.0))
            let facing = clamp(dot(v, gn), 0.02, 1.0)
            let k = 1.0 - facing
            let k2 = k * k
            let fresnel = look.y + (1.0 - look.y) * (k2 * k2 * k)
            let r = gn * (2.0 * dot(v, gn)) - v
            let env = self.mat_reflection(at, r, 0.02)
            let sun_dir = normalize(self.light_dir)
            let glint = pow(max(dot(r, sun_dir), 0.0), 900.0) * 26.0

            var room = vec3(0.02, 0.02, 0.02)
            let layers = self.mat_room_layers()
            let span = max(grid.z, 1.0)
            let room_w = grid.x * span
            // Each storey starts its rooms at another pane.
            let slide = floor(self.mat_room_seed(vec3(17.0, id.y, plane)).x * span)
            let room_x = (cell.x + slide) / span
            let room_id = floor(room_x)
            let seed = self.mat_room_seed(vec3(room_id, id.y, plane))
            let daylight = (self.sun_sky * 0.72 + self.sun_color * 0.055) * look.z
            if layers.z > 0.5 {
                var p = vec2(fract(room_x) * 2.0 - 1.0, inside.y / grid.y * 2.0 - 1.0)
                let flip = step(0.5, seed.y) * 2.0 - 1.0
                let depth = max(grid.w, 0.1)
                let cosine = max(dot(v, n), 0.06)
                let ray = vec2((0.0 - dot(tangent, v)) * flip * 2.0 * depth / room_w, (0.0 - v.y) * 2.0 * depth / grid.y) / cosine
                p.x = p.x * flip
                let dx = vec2(mx.x / room_w, my.x / room_w)
                let dy = vec2(mx.y / grid.y, my.y / grid.y) * 0.5
                // Furniture shifts against its walls in rooms some fifty
                // pixels wide and up. Smaller ones take the shell alone, as
                // do steep looks in, where one picture has nothing to show
                // behind a desk and would tear.
                let near = (1.0 - smoothstep(0.012, 0.024, max(foot.x / room_w, foot.y / grid.y))) * smoothstep(0.55, 0.85, cosine)
                let pick = min(floor(seed.x * layers.z), layers.z - 1.0)
                let lit = self.mat_room_view(pick, p, ray, near, vec2(dx.x, dy.x), vec2(dx.y, dy.y))
                // The pictures are lit rooms: their mid tones follow the day
                // outside, their clipped ceiling lights shine by themselves.
                let lamp = step(0.28, seed.z)
                let peak = max(lit.x, max(lit.y, lit.z))
                room = lit * daylight * (0.45 + 0.9 * seed.y) + lit * (self.sun_sky * (0.55 * lamp * smoothstep(0.72, 1.0, peak)))
            } else {
                room = daylight * (0.12 + 0.2 * seed.x)
            }
            // Blinds let down behind some panes, lit as the wall is.
            let drop = max(pane.z - 0.84, 0.0) * 4.8
            let head = (opening.z - inside.y) / max(opening.z - opening.y, 0.01)
            let slat = 0.82 + 0.18 * mix(sin(inside.y * 125.0), 0.0, smoothstep(0.006, 0.02, foot.y))
            let blind = self.mat_cover((drop - head) * grid.y, foot.y) * step(0.001, drop) * calm
            room = mix(room, (daylight * 0.3 + wall * 0.32) * slat, blind * 0.92)

            // What the glass wears: a film gathering at the sill and in the
            // corners, in the wall's own light.
            let grain = self.mat_room_seed(vec3(floor(m.x * 7.0), id.y, plane)).x
            let film = (0.018 + 0.05 * smoothstep(0.7, 1.0, head) * grain) * calm + 0.02
            let through = room * (look.x * (1.0 - fresnel))
            let mirror = env * fresnel
            let pane_color = mix(through + mirror, wall, film) + self.sun_color * (glint * fresnel * self.mat_sun_share(wall))
            // The mirror is one term the reflection pass can take out and
            // replace with what the screen shows: worth its trace on panes
            // wide enough to read, handed over gradually. Farther ones keep
            // the captured surroundings.
            let traced = fresnel * glass * (1.0 - smoothstep(0.03, 0.06, foot.x / grid.x))
            if glass > 0.5 && traced > 0.001 { self.ssr_surface(gn, 0.03, env * traced, vec3(traced, traced, traced), to_eye) }
            return mix(wall, pane_color, glass)
        }

        // How much of the sun reaches the pixel, from its lit wall: a pane in
        // shadow shows no glint.
        mat_sun_share: fn(wall: vec3) -> float {
            return smoothstep(0.1, 0.35, wall.y / max(self.sun_color.y, 0.0001))
        }

        // metres = (bay width, storey height, room depth). Glazing is
        // the pane's fraction of a bay in each direction. With room pictures
        // each bay is one furnished room (mat_facade); without, this analytic
        // room stands in.
        mat_interior: fn(wall: vec3, metres: vec3, glazing: vec2, building_seed: float) -> vec3 {
            if self.mat_room_layers().z > 0.5 {
                let open = clamp(glazing, vec2(0.0, 0.0), vec2(1.0, 1.0))
                return self.mat_facade(wall, vec4(metres.x, metres.y, 1.0, metres.z),
                    vec4(metres.x * (1.0 - open.x) * 0.5, metres.y * (1.0 - open.y) * 0.5, metres.y * (1.0 + open.y) * 0.5, 0.004),
                    vec4(0.78, 0.07, 0.55, building_seed))
            }
            let at = self.mat_pos()
            let v = normalize(self.toward_eye(at))
            let n0 = self.mat_geo_normal()
            let n = n0 * mix(-1.0, 1.0, step(0.0, dot(v, n0)))
            let h = vec3(n.z, 0.0, -n.x)
            let tangent = h / max(length(h), 0.00001)
            let up = cross(n, tangent)
            let cell = max(metres.xy, vec2(0.001))
            let coords = vec2(dot(at, tangent), dot(at, up)) / cell
            let pixel = max(0.0001, max(length(dFdx(coords)), length(dFdy(coords))))
            if abs(n.y) > 0.95 { return wall }
            let facing = clamp(dot(v, n), 0.0001, 1.0)
            let pane = clamp(glazing, vec2(0.0), vec2(1.0))
            let uv = fract(coords)
            let f = abs(uv - vec2(0.5))
            let d = f - pane * 0.5
            let rim = max(d.x, d.y)
            let aa = pixel * 0.5
            // Bare wall needs no reflection.
            if rim >= aa + 0.022 && pixel < 0.09 { return wall }
            let r = n * (2.0 * facing) - v
            let sun_dir = normalize(self.light_dir)
            let glint = max(0.0, dot(r, sun_dir))
            let direct = max(0.0, dot(n, sun_dir))
            let light = self.sun_color * direct
            let fresnel = 0.045 + 0.955 * pow(1.0 - facing, 5.0)
            let env = self.mat_reflection(at, r, 0.105)
            let sheen = env * vec3(0.88, 0.94, 0.96) + light * (8.0 * pow(glint, 420.0))
            let tinted = vec3(0.036, 0.046, 0.05) * (self.sun_sky + light * 0.31)
            let far_color = mix(wall, tinted + sheen * (0.31 + 0.69 * fresnel), pane.x * pane.y)
            if pixel >= 0.55 { return far_color }
            let seed = self.mat_room_seed(vec3(floor(coords), floor(dot(at, n) * 0.73 + 0.31) + building_seed))
            let distant = smoothstep(0.09, 0.55, pixel)
            var room = tinted
            if pixel < 0.26 && rim < aa {
                let ray = -vec2(dot(tangent, v), dot(up, v)) * (max(metres.z, 0.001) / facing) / cell
                let inside = self.mat_room_box(uv, ray, seed, pixel, self.sun_sky, light)
                room = mix(inside * vec3(0.72, 0.78, 0.78), tinted, smoothstep(0.052, 0.26, pixel))
            }
            let glass = mix(room, sheen, fresnel + (1.0 - fresnel) * 0.205)
            let metal = env * 0.067 + light * 0.039
            let bars = max(rim + 0.015, 0.009 - f.x)
            let frame = mix(glass, metal, smoothstep(-aa, aa, bars))
            let border = mix(frame, wall, smoothstep(0.012 - aa, 0.012 + aa, rim))
            return mix(border, far_color, distant)
        }
    }

    mod.draw.mat_facade_lighting = fn(direct: vec3, ambient: vec3) -> vec3 {
        return self.mat_interior(direct + ambient, self.params.xyz, vec2(0.91, 0.74), self.params.w)
    }

    // Light through the hooks: the sun and every clustered light pass
    // `light` (the clustered ones inside cluster_light), and the sums pass
    // `lighting`. Installed only on programs with either hook, so a
    // material without them keeps the stock composition bit for bit.
    mod.draw.mat_compose_hooked = fn(albedo: vec3, metal: float, a: vec3, s: vec3, l: vec3, ss: vec3, sa: vec3, sl: vec3, n: vec3, ldir: vec3, v: vec3, sun_rad: vec3, f: vec3, lobe: float) -> vec3 {
        // A hook may bend or replace the ambient specular, so the reflection
        // pass has no term it can take out. The surface still covers its
        // targets: what was drawn behind it must not reflect through.
        self.ssr_gloss_none()
        let ndl = max(dot(n, ldir), 0.0)
        let brdf = albedo * ((1.0 - metal) * ndl) + f * (lobe * ndl)
        let direct = self.mat_light(sun_rad, ldir, n, v, brdf) + albedo * ((1.0 - metal) * l) + sl
        let ambient = albedo * ((1.0 - metal) * a) + sa
        return self.mat_lighting(direct, ambient)
    }

    // Unlit: the surface colour lifted by params.w stops of HDR intensity
    // (0 = as authored), with no light, shadow or reflection. Lines, neon,
    // cards, UI in the world.
    mod.draw.mat_compose_unlit = fn(albedo: vec3, metal: float, a: vec3, s: vec3, l: vec3, ss: vec3, sa: vec3, sl: vec3, n: vec3, ldir: vec3, v: vec3, sun_rad: vec3, f: vec3, lobe: float) -> vec3 {
        return albedo * exp2(clamp(self.params.w, -16.0, 16.0))
    }

    // The error material: a hatched magenta surface, unlit, so a material
    // that failed to compile is unmistakable in a preview.
    mod.draw.mat_error_surface = fn(base: vec4) -> vec4 {
        let p = self.v_csm.xyz
        let s = step(0.5, fract((p.x + p.y + p.z) * 4.0))
        return vec4(mix(vec3(1.0, 0.0, 1.0), vec3(0.12, 0.0, 0.12), s), 1.0)
    }
    mod.draw.mat_compose_flat = fn(albedo: vec3, metal: float, a: vec3, s: vec3, l: vec3, ss: vec3, sa: vec3, sl: vec3, n: vec3, ldir: vec3, v: vec3, sun_rad: vec3, f: vec3, lobe: float) -> vec3 {
        return albedo
    }

    // ---- IBL (ibl.rs builds the texture) ------------------------------
    // detail_map holds one meta row: texels 0..8 the SH9 irradiance
    // coefficients, texel 9 = (levels, level_height, intensity, rotation in
    // radians), texel 10 = the local probes' (count, y0, slot width, slot
    // height), all zero without any, and from texel 16 three per local
    // probe: (pos, blend margin), (box min, flags), (box max, gain); then the
    // prefiltered atlas: `levels` equirect levels of `level_height` rows
    // (roughness k / (levels - 1)); then from row y0 the local probes'
    // slots, as many to a band of slot-height rows as fit the width, each
    // four octahedral levels (roughness k / 3) in wrap-bordered tiles
    // (ibl.rs `LOCAL_PROBE_*`).
    mod.draw.mat_ibl_meta = fn(i: float) -> vec4 {
        let size = self.detail_map.size()
        return self.detail_map.sample_nearest(vec2((i + 0.5) / size.x, 0.5 / size.y))
    }
    mod.draw.mat_ibl_dir = fn(d: vec3) -> vec3 {
        let r = self.mat_ibl_meta(9.0).w
        let c = cos(r)
        let s = sin(r)
        return vec3(d.x * c - d.z * s, d.y, d.x * s + d.z * c)
    }
    // One atlas level, bilinear by hand (float textures are unfiltered): rgb, and in alpha the keyless
    // luminance where the atlas keeps a key (ibl.rs `EnvAtlas::key_levels`).
    mod.draw.mat_ibl_level = fn(uv: vec2, k: float) -> vec4 {
        let size = self.detail_map.size()
        let meta = self.mat_ibl_meta(9.0)
        let w = size.x
        let h = meta.y
        let px = uv.x * w - 0.5
        let py = clamp(uv.y * h - 0.5, 0.0, h - 1.0)
        let x0 = floor(px)
        let y0 = floor(py)
        let fx = px - x0
        let fy = py - y0
        let xa = (x0 - floor(x0 / w) * w + 0.5) / w
        let xb = (x0 + 1.0 - floor((x0 + 1.0) / w) * w + 0.5) / w
        let ya = (1.0 + k * h + y0 + 0.5) / size.y
        let yb = (1.0 + k * h + min(y0 + 1.0, h - 1.0) + 0.5) / size.y
        let a = mix(self.detail_map.sample_nearest(vec2(xa, ya)), self.detail_map.sample_nearest(vec2(xb, ya)), fx)
        let b = mix(self.detail_map.sample_nearest(vec2(xa, yb)), self.detail_map.sample_nearest(vec2(xb, yb)), fx)
        return mix(a, b, fy)
    }
    // The prefiltered lookup along r at this roughness, all four channels
    // through the same weights: rgb radiance and the keyless luminance.
    mod.draw.mat_ibl_lookup = fn(r: vec3, rough: float) -> vec4 {
        let meta = self.mat_ibl_meta(9.0)
        let d = self.mat_ibl_dir(r)
        let uv = vec2(fract(0.5 + atan2(d.x, 0.0 - d.z) / 6.2831853), acos(clamp(d.y, -1.0, 1.0)) / 3.14159265)
        let lf = clamp(rough, 0.0, 1.0) * (meta.x - 1.0)
        let k0 = floor(lf)
        let k1 = min(k0 + 1.0, meta.x - 1.0)
        return mix(self.mat_ibl_level(uv, k0), self.mat_ibl_level(uv, k1), lf - k0) * meta.z
    }
    // Prefiltered specular radiance along r at this roughness: replaces the
    // analytic sky reflection.
    mod.draw.mat_ibl_sky_env = fn(r: vec3, rough: float) -> vec3 {
        return self.mat_ibl_lookup(r, rough).xyz
    }
    // SH9 irradiance for the ambient diffuse term (in the lane's
    // irradiance/pi units).
    mod.draw.mat_ibl_ambient = fn(n0: vec3, a: vec3) -> vec3 {
        let n = self.mat_ibl_dir(n0)
        var e = self.mat_ibl_meta(0.0).xyz * 0.282095
        e = e + self.mat_ibl_meta(1.0).xyz * (0.488603 * n.y)
        e = e + self.mat_ibl_meta(2.0).xyz * (0.488603 * n.z)
        e = e + self.mat_ibl_meta(3.0).xyz * (0.488603 * n.x)
        e = e + self.mat_ibl_meta(4.0).xyz * (1.092548 * n.x * n.y)
        e = e + self.mat_ibl_meta(5.0).xyz * (1.092548 * n.y * n.z)
        e = e + self.mat_ibl_meta(6.0).xyz * (0.315392 * (3.0 * n.z * n.z - 1.0))
        e = e + self.mat_ibl_meta(7.0).xyz * (1.092548 * n.x * n.z)
        e = e + self.mat_ibl_meta(8.0).xyz * (0.546274 * (n.x * n.x - n.y * n.y))
        return max(e, vec3(0.0, 0.0, 0.0)) * (self.mat_ibl_meta(9.0).z / 3.14159265)
    }

    // ---- local probes (ibl.rs `pack_local_probes`) --------------------
    // One texel of detail_map, at level zero: the probe reads run under
    // per-pixel branches, where implicit derivatives are undefined.
    mod.draw.mat_local_probe_texel = fn(x: float, y: float) -> vec4 {
        let size = self.detail_map.size()
        return self.detail_map.sample_nearest(vec2((x + 0.5) / size.x, (y + 0.5) / size.y), 0.0)
    }
    // Level k of the probe slot at `slot`, bilinear by hand inside the
    // level's wrap border (ibl.rs `fill_oct_border`): no read leaves its tile.
    mod.draw.mat_local_probe_level = fn(slot: vec2, uv: vec2, k: float) -> vec3 {
        var tile = vec3(#(LOCAL_PROBE_LEVEL_ORIGINS[0][0] as f64), #(LOCAL_PROBE_LEVEL_ORIGINS[0][1] as f64), #(LOCAL_PROBE_LEVEL_SIZES[0] as f64))
        if k > 0.5 { tile = vec3(#(LOCAL_PROBE_LEVEL_ORIGINS[1][0] as f64), #(LOCAL_PROBE_LEVEL_ORIGINS[1][1] as f64), #(LOCAL_PROBE_LEVEL_SIZES[1] as f64)) }
        if k > 1.5 { tile = vec3(#(LOCAL_PROBE_LEVEL_ORIGINS[2][0] as f64), #(LOCAL_PROBE_LEVEL_ORIGINS[2][1] as f64), #(LOCAL_PROBE_LEVEL_SIZES[2] as f64)) }
        if k > 2.5 { tile = vec3(#(LOCAL_PROBE_LEVEL_ORIGINS[3][0] as f64), #(LOCAL_PROBE_LEVEL_ORIGINS[3][1] as f64), #(LOCAL_PROBE_LEVEL_SIZES[3] as f64)) }
        let p = slot + tile.xy + vec2(1.0, 1.0) + uv * tile.z - vec2(0.5, 0.5)
        let b = floor(p)
        let f = p - b
        let top = mix(self.mat_local_probe_texel(b.x, b.y), self.mat_local_probe_texel(b.x + 1.0, b.y), f.x)
        let bottom = mix(self.mat_local_probe_texel(b.x, b.y + 1.0), self.mat_local_probe_texel(b.x + 1.0, b.y + 1.0), f.x)
        return mix(top, bottom, f.y).xyz
    }
    // Probe p's prefiltered radiance along world dir at this roughness, the
    // octahedral uv as the GI probes' gi_oct. No rotation: probes are
    // captured in world space.
    mod.draw.mat_local_probe_sample = fn(p: float, dir: vec3, rough: float) -> vec3 {
        let meta = self.mat_local_probe_texel(#(LOCAL_PROBE_META_TEXEL as f64), 0.0)
        let size = self.detail_map.size()
        let per_band = floor(size.x / meta.z)
        let band = floor((p + 0.5) / per_band)
        let slot = vec2((p - band * per_band) * meta.z, meta.y + band * meta.w)
        var o = dir.xy / max(abs(dir.x) + abs(dir.y) + abs(dir.z), 0.00001)
        if dir.z < 0.0 { o = (vec2(1.0, 1.0) - abs(o.yx)) * (step(vec2(0.0, 0.0), o) * 2.0 - vec2(1.0, 1.0)) }
        let uv = o * 0.5 + vec2(0.5, 0.5)
        let lf = clamp(rough, 0.0, 1.0) * #((LOCAL_PROBE_LEVELS - 1) as f64)
        let k0 = floor(lf)
        let k1 = min(k0 + 1.0, #((LOCAL_PROBE_LEVELS - 1) as f64))
        return mix(self.mat_local_probe_level(slot, uv, k0), self.mat_local_probe_level(slot, uv, k1), lf - k0)
    }
    // The local probes' share of the reflection at wp along r, as (rgb, w):
    // each of up to four probes ibl_active_probes names (-1 none) whose box
    // holds wp adds its box-projected sample x its weight x its gain. Summed
    // weights above 1 normalize to 1; below, the caller fills 1 - w from the
    // map. Without local probes it returns at once. ibl.rs
    // `local_probe_lookup` mirrors it.
    mod.draw.mat_local_probe_lookup = fn(wp: vec3, r: vec3, rough: float) -> vec4 {
        let meta = self.mat_local_probe_texel(#(LOCAL_PROBE_META_TEXEL as f64), 0.0)
        let size = self.detail_map.size()
        if meta.x < 0.5 || size.x < #(LOCAL_PROBE_SLOT_W as f64) { return vec4(0.0, 0.0, 0.0, 0.0) }
        let active = self.ibl_active_probes
        var sum = vec3(0.0, 0.0, 0.0)
        var sum_w = 0.0
        for i in 0..4 {
            let q = float(i)
            var pick = active.x
            if q > 0.5 { pick = active.y }
            if q > 1.5 { pick = active.z }
            if q > 2.5 { pick = active.w }
            if pick > -0.5 && pick < meta.x - 0.5 {
                let p = floor(pick + 0.5)
                let t = #(LOCAL_PROBE_RECORD_TEXEL as f64) + 3.0 * p
                let at = self.mat_local_probe_texel(t, 0.0)
                let lo = self.mat_local_probe_texel(t + 1.0, 0.0)
                let hi = self.mat_local_probe_texel(t + 2.0, 0.0)
                let e = min(wp - lo.xyz, hi.xyz - wp)
                let w = smoothstep(0.0, max(at.w, 0.001), min(min(e.x, e.y), e.z))
                if w > 0.001 {
                    // Lagarde's box projection: from the probe toward where
                    // the ray leaves its box.
                    let inv = vec3(1.0, 1.0, 1.0) / (r + (step(vec3(0.0, 0.0, 0.0), r) * 2.0 - vec3(1.0, 1.0, 1.0)) * 0.00001)
                    let tm = max((lo.xyz - wp) * inv, (hi.xyz - wp) * inv)
                    let d = normalize(wp + r * max(min(min(tm.x, tm.y), tm.z), 0.01) - at.xyz)
                    sum = sum + self.mat_local_probe_sample(p, d, rough) * (w * hi.w)
                    sum_w = sum_w + w
                }
            }
        }
        if sum_w > 1.0 { return vec4(sum / sum_w, 1.0) }
        return vec4(sum, sum_w)
    }

    // ---- the two lookups as a lane takes them -------------------------
    // The functions above return the map at its own scale x Ibl.intensity,
    // the same in every lane (the dome and a preview read them as they
    // are). A lane that lights with them puts its own scale on both
    // (ibl_ctl.y: 1 where a composite exposes the frame; the map's own
    // exposure in a display-referred lane, where the rig's fill carries
    // that exposure in its values), so a surface that takes the lookups and
    // the one beside it that takes the rig's hemisphere are exposed alike.
    // The fill comes from the map only while ibl_ctl.z is set: cleared, the
    // lane keeps the fill it passes in (an authored ambient, gathered GI)
    // and takes the reflection alone from the map.
    mod.draw.mat_ibl_lane_sky_env = fn(r: vec3, rough: float) -> vec3 {
        return self.mat_ibl_sky_env(r, rough) * self.ibl_ctl.y
    }
    // The lane's reflection beside a shadowed key lobe (`sky_env_lit`): the
    // removal takes the key's light out in its colour (key_tint.xyz, unit
    // luminance, from the preparation's full-minus-keyless sum), exact in all
    // three channels for a key that is one colour. A key that is not falls
    // back, by the measured fit key_tint.w, to taking out its luminance share
    // only (the lookup's own chroma). Exactly the plain lookup when lit
    // (vis 1) or without a Map key (key_spec.y 0), luminance identical at any fit.
    mod.draw.mat_ibl_lane_sky_env_lit = fn(r: vec3, rough: float, vis: float) -> vec3 {
        let e = self.mat_ibl_lookup(r, rough)
        let lum = max(dot(e.xyz, vec3(#(LUMINANCE[0]), #(LUMINANCE[1]), #(LUMINANCE[2]))), 0.00000001)
        let q = clamp(e.w / lum, 0.0, 1.0)
        let d = (1.0 - q) * (1.0 - vis) * step(0.5, self.key_spec.y)
        let kk = mix(e.xyz / lum, self.key_tint.xyz, self.key_tint.w)
        return max(e.xyz - (d * lum) * kk, vec3(0.0, 0.0, 0.0)) * self.ibl_ctl.y
    }
    // The lane's reflection at a surface point (`sky_env_lit_at`): the local
    // probes holding wp, under the lane's scale, and the map beside a
    // shadowed key lobe for the weight they leave.
    mod.draw.mat_ibl_lane_sky_env_local = fn(wp: vec3, r: vec3, rough: float, vis: float) -> vec3 {
        let local = self.mat_local_probe_lookup(wp, r, rough)
        return local.xyz * self.ibl_ctl.y + self.mat_ibl_lane_sky_env_lit(r, rough, vis) * (1.0 - local.w)
    }
    mod.draw.mat_ibl_lane_ambient = fn(n: vec3, a: vec3) -> vec3 {
        if self.ibl_ctl.z > 0.5 { return self.mat_ibl_ambient(n, a) * self.ibl_ctl.y }
        return a
    }
    // Car paint's clear coat on the lane paints a treeline over the horizon
    // of its reflection (`coat_treeline`: the analytic sky has none). The
    // map supplies its own horizon, so under it the reflection stays as the
    // coat took it.
    mod.draw.mat_ibl_coat_treeline = fn(env: vec3, r: vec3) -> vec3 {
        return env
    }
}

/// The engine overrides a program can carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Builtin {
    /// Route the sun and the sums through `light` / `lighting`.
    HookedCompose,
    /// The Unlit kind: the base colour lifted by the host's stops
    /// (`params.w`).
    Unlit,
    /// Unlit lighting on a program whose `params` are the author's: the
    /// surface colour as it is.
    Flat,
    /// The error material (surface and composition).
    Error,
    /// Image-based lighting from the atlas in `detail_map`, under the lane's
    /// control (`ibl_ctl`); the clear coat reflects the map with no analytic
    /// treeline over it.
    Ibl,
}

/// Register the built-in programs' functions (idempotent per VM).
pub fn register(vm: &mut ScriptVm) {
    let draw = script_eval!(vm, { mod.draw });
    if let Some(draw) = draw.as_object() {
        let present = vm.value(draw, id!(mat_compose_hooked));
        if present.as_object().is_some_and(|o| vm.is_fn(o)) {
            return;
        }
    }
    script_mod(vm);
}

/// The (method, function) overrides of a built-in, to pass as
/// `ProgramRequest::overrides`.
pub fn overrides(vm: &mut ScriptVm, builtin: Builtin) -> Vec<(LiveId, ScriptObject)> {
    register(vm);
    let f = |v: ScriptValue| v.as_object();
    let pairs: Vec<(LiveId, Option<ScriptObject>)> = match builtin {
        Builtin::HookedCompose => vec![(id!(mat_compose), f(script_eval!(vm, { mod.draw.mat_compose_hooked })))],
        Builtin::Unlit => vec![(id!(mat_compose), f(script_eval!(vm, { mod.draw.mat_compose_unlit })))],
        Builtin::Flat => vec![(id!(mat_compose), f(script_eval!(vm, { mod.draw.mat_compose_flat })))],
        Builtin::Error => vec![
            (id!(surface), f(script_eval!(vm, { mod.draw.mat_error_surface }))),
            (id!(mat_compose), f(script_eval!(vm, { mod.draw.mat_compose_flat }))),
        ],
        Builtin::Ibl => vec![
            (id!(mat_ibl_meta), f(script_eval!(vm, { mod.draw.mat_ibl_meta }))),
            (id!(mat_ibl_dir), f(script_eval!(vm, { mod.draw.mat_ibl_dir }))),
            (id!(mat_ibl_level), f(script_eval!(vm, { mod.draw.mat_ibl_level }))),
            (id!(mat_ibl_lookup), f(script_eval!(vm, { mod.draw.mat_ibl_lookup }))),
            (id!(mat_ibl_sky_env), f(script_eval!(vm, { mod.draw.mat_ibl_sky_env }))),
            (id!(mat_ibl_ambient), f(script_eval!(vm, { mod.draw.mat_ibl_ambient }))),
            (id!(mat_local_probe_texel), f(script_eval!(vm, { mod.draw.mat_local_probe_texel }))),
            (id!(mat_local_probe_level), f(script_eval!(vm, { mod.draw.mat_local_probe_level }))),
            (id!(mat_local_probe_sample), f(script_eval!(vm, { mod.draw.mat_local_probe_sample }))),
            (id!(mat_local_probe_lookup), f(script_eval!(vm, { mod.draw.mat_local_probe_lookup }))),
            (id!(mat_ibl_lane_sky_env_lit), f(script_eval!(vm, { mod.draw.mat_ibl_lane_sky_env_lit }))),
            (id!(mat_ibl_lane_sky_env_local), f(script_eval!(vm, { mod.draw.mat_ibl_lane_sky_env_local }))),
            // The lane's reflection and fill: the two lookups under ibl_ctl.
            (id!(sky_env), f(script_eval!(vm, { mod.draw.mat_ibl_lane_sky_env }))),
            // ... the reflection beside a shadowed key lobe ...
            (id!(sky_env_lit), f(script_eval!(vm, { mod.draw.mat_ibl_lane_sky_env_lit }))),
            // ... and at a surface point, through the local probes holding it.
            (id!(sky_env_lit_at), f(script_eval!(vm, { mod.draw.mat_ibl_lane_sky_env_local }))),
            (id!(mat_ambient), f(script_eval!(vm, { mod.draw.mat_ibl_lane_ambient }))),
            // No analytic treeline over the map's reflection in the clear coat.
            (id!(coat_treeline), f(script_eval!(vm, { mod.draw.mat_ibl_coat_treeline }))),
        ],
    };
    pairs.into_iter().filter_map(|(id, o)| o.filter(|o| vm.is_fn(*o)).map(|o| (id, o))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_draw::makepad_platform::makepad_script::{
        shader_backend::ShaderBackend, shader_compile::{compile_shader, ShaderCompileOptions},
    };

    /// The IBL overrides lower on every backend for a lane that reflects
    /// through `sky_env_lit_at`, the local probes' reads included.
    #[test]
    fn the_ibl_overrides_lower_on_every_backend() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw:mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            let base = script_eval!(vm, {
                use mod.prelude.widgets_internal.*
                mod.draw.DrawQuad{
                    detail_map: texture_2d(float)
                    ibl_ctl: uniform(vec4(1.0, 1.0, 1.0, 0.0))
                    key_spec: uniform(vec4(0.0, 0.0, 0.0, 0.0))
                    key_tint: uniform(vec4(0.0, 0.0, 0.0, 0.0))
                    ibl_active_probes: uniform(vec4(-1.0, -1.0, -1.0, -1.0))
                    sky_env_lit_at: fn(wp: vec3, r: vec3, rough: float, vis: float) -> vec3 {
                        return vec3(0.0, 0.0, 0.0)
                    }
                    pixel: fn() {
                        let r = normalize(vec3(self.pos.x - 0.5, 0.3, -1.0))
                        return vec4(self.sky_env_lit_at(vec3(self.pos * 4.0, 1.0), r, self.pos.y, 1.0), 1.0)
                    }
                }
            }).as_object().expect("the test lane");
            let program = vm.heap_mut().new_with_proto_no_vec(base.into());
            for (id, f) in overrides(vm, Builtin::Ibl) {
                assert!(vm.set_value(program, id, f).is_nil(), "install {id}");
            }
            for (backend, vulkan) in [(ShaderBackend::Metal, false), (ShaderBackend::Hlsl, false), (ShaderBackend::Glsl, false), (ShaderBackend::Wgsl, true)] {
                let compiled = compile_shader(vm, program, &ShaderCompileOptions::new(backend, false, vulkan, backend == ShaderBackend::Glsl, false));
                let view = compiled.view();
                assert!(!view.has_errors, "{backend:?}: {}", view.error_report);
            }
        });
    }
}
