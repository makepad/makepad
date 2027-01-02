//! The shaders of glass with rooms behind it.
//!
//! `mod.draw.Glazing` is what a pane shows, from its place alone: the grid of panes and
//! storeys, the room behind, the film and blinds on the glass, how the light divides
//! between the picture and the traced room. The material lane (`mod.draw.SceneGlazed`)
//! and the two passes of renderer/portals.rs take it in, so they agree to the bit on
//! which share each of them draws.

use super::*;
use super::{pictures::PICTURE_RANGE, shell};

/// A room is traced from this many pixels of its width or height on, whichever is less,
/// and wholly so from [`TRACED_WHOLE`].
pub(crate) const TRACED_FROM: f64 = 48.0;
const TRACED_WHOLE: f64 = 56.0;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    mod.draw.Glazing = {
        // Where the rooms' grid starts, and 1 while the portal pass draws the near rooms.
        glaze_place: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // The grid's x axis in the world's x and z.
        glaze_turn: uniform(vec2(1.0, 0.0))
        // A `Glazing` (portals/mod.rs): (pane width, half a mullion, sill, head),
        // (room side, storey, kits, seed), (tint, reflectance), (grime, share of rooms
        // lit after dark, daylight indoors, lean).
        glaze_pane: fn() -> vec4 { return vec4(1.5, 0.04, 0.9, 3.8) }
        glaze_room: fn() -> vec4 { return vec4(6.0, 4.0, 0.0, 0.0) }
        glaze_glass: fn() -> vec4 { return vec4(0.86, 0.9, 0.88, 0.06) }
        glaze_wear: fn() -> vec4 { return vec4(0.05, 0.6, 0.8, 0.005) }

        glaze_random: fn(id: vec3) -> vec3 {
            var p = fract(id * vec3(0.1031, 0.11369, 0.13787))
            p = p + dot(p, p.yzx + vec3(19.19))
            return fract((p.xxy + p.yxx) * p.zyx)
        }
        glaze_vector: fn(v: vec3) -> vec3 {
            let t = self.glaze_turn
            return vec3(v.x * t.x + v.z * t.y, v.y, v.z * t.x - v.x * t.y)
        }
        glaze_point: fn(p: vec3) -> vec3 { return self.glaze_vector(p - self.glaze_place.xyz) }

        // The plan axes a wall with this normal lines up with, and the side of a room it
        // is: 0 is +x, 1 is +z, 2 is -x, 3 is -z. A building's four walls share one pair
        // of axes however it is turned, so a corner room is one room from both.
        glaze_axes: fn(n: vec3) -> vec3 {
            var a = n.xz / max(length(n.xz), 0.00001)
            var side = 0.0
            for i in 0..3 {
                if a.x <= 0.002 || a.y < -0.002 {
                    a = vec2(a.y, 0.0 - a.x)
                    side = side + 1.0
                }
            }
            return vec3(a.x, a.y, side)
        }
        glaze_in_plan: fn(v: vec3, axes: vec3) -> vec3 {
            return vec3(dot(v.xz, axes.xy), v.y, dot(v.xz, vec2(0.0 - axes.y, axes.x)))
        }
        glaze_out: fn(side: float) -> vec3 {
            if side < 0.5 { return vec3(1.0, 0.0, 0.0) }
            if side < 1.5 { return vec3(0.0, 0.0, 1.0) }
            if side < 2.5 { return vec3(-1.0, 0.0, 0.0) }
            return vec3(0.0, 0.0, -1.0)
        }
        // Along a wall of that side, of a point or direction in plan axes.
        glaze_along: fn(p: vec3, side: float) -> float {
            if side < 0.5 || (side > 1.5 && side < 2.5) { return p.z }
            return p.x
        }
        // A wall's point in plan axes, moved onto the grid line nearest to the wall; a wall
        // halfway between two takes the outer one at every pixel.
        glaze_on_grid: fn(p: vec3, side: float) -> vec3 {
            let out = self.glaze_out(side)
            let size = self.glaze_room().x
            let off = dot(p, out)
            return p + out * (floor(off / size + 0.501) * size - off)
        }
        // The room behind such a point.
        glaze_cell: fn(q: vec3, side: float) -> vec3 {
            let room = self.glaze_room()
            return floor((q - self.glaze_out(side) * (room.x * 0.01)) / vec3(room.x, room.y, room.x))
        }

        // A room's kit, its quarter turns, whether it is mirrored, and its chance of light.
        glaze_layout: fn(cell: vec3) -> vec4 {
            let room = self.glaze_room()
            let r = self.glaze_random(cell + vec3(room.w * 7.0 + 3.0, room.w + 11.0, 5.0))
            let turn = min(floor(r.y * 8.0), 7.0)
            let mirror = step(3.5, turn)
            return vec4(min(floor(r.x * room.z), max(room.z - 1.0, 0.0)), turn - mirror * 4.0, mirror, r.z)
        }
        // A point of the room (`size` its side) or a direction (`size` 0) as its kit has it.
        glaze_to_kit: fn(v: vec3, size: float, layout: vec4) -> vec3 {
            var x = v.x
            let z = v.z
            if layout.z > 0.5 { x = size - x }
            if layout.y < 0.5 { return vec3(x, v.y, z) }
            if layout.y < 1.5 { return vec3(z, v.y, size - x) }
            if layout.y < 2.5 { return vec3(size - x, v.y, size - z) }
            return vec3(size - z, v.y, x)
        }
        glaze_kit_side: fn(side: float, layout: vec4) -> float {
            var s = side
            if layout.z > 0.5 && (side < 0.5 || (side > 1.5 && side < 2.5)) { s = 2.0 - side }
            return modf(s + 3.0 * layout.y, 4.0)
        }

        // The rooms' light: the sky through the window, and the lamps of a room, which
        // come on as the day goes.
        glaze_day: fn(sky: vec3, sun: vec3) -> vec3 {
            return (sky * 0.9 + sun * 0.07) * self.glaze_wear().z
        }
        glaze_lamp: fn(cell: vec3, layout: vec4, sky: vec3, sun: vec3) -> vec3 {
            let day = dot(sky + sun * 0.3, vec3(0.2126, 0.7152, 0.0722))
            let dark = 1.0 - smoothstep(0.05, 0.4, day)
            let share = self.glaze_wear().y * mix(0.3, 1.0, dark)
            if layout.w >= share { return vec3(0.0, 0.0, 0.0) }
            let r = self.glaze_random(cell.zxy + vec3(2.0, 31.0, self.glaze_room().w))
            return mix(vec3(1.0, 0.72, 0.44), vec3(0.92, 0.9, 0.82), step(0.7, r.x)) * (0.35 + 0.3 * r.y)
        }
        // A little of its own colour for every room, so one kit does not repeat.
        glaze_tone: fn(cell: vec3) -> vec3 {
            let r = self.glaze_random(cell.yzx + vec3(13.0, 7.0, self.glaze_room().w))
            return vec3(0.86, 0.86, 0.86) + r * vec3(0.24, 0.18, 0.24)
        }

        // The share of a pixel `f` wide that a band covers, `d` inside
        // (positive) or outside its edge.
        glaze_cover: fn(d: float, f: float) -> float {
            return clamp(d / max(f, 0.00001) + 0.5, 0.0, 1.0)
        }
        glaze_far: fn(foot: vec2) -> vec2 {
            return smoothstep(vec2(0.35, 0.35), vec2(0.9, 0.9), foot / vec2(self.glaze_pane().x, self.glaze_room().y))
        }
        // The glass's share of the pixel at `m` (along the wall and up), `foot` wide: a
        // mullion thinner than the pixel fades to its mean and never flickers.
        glaze_open: fn(m: vec2, foot: vec2) -> float {
            let pane = self.glaze_pane()
            let storey = self.glaze_room().y
            let inside = fract(m / vec2(pane.x, storey)) * vec2(pane.x, storey)
            let across = self.glaze_cover(min(inside.x, pane.x - inside.x) - pane.y, foot.x)
            let up = self.glaze_cover(min(inside.y - pane.z, pane.w - inside.y), foot.y)
            let far = self.glaze_far(foot)
            return mix(across, 1.0 - 2.0 * pane.y / pane.x, far.x) * mix(up, (pane.w - pane.z) / storey, far.y)
        }
        // What is on a pane: how it leans (x, y), the dirt's cover and the blind's.
        glaze_sheet: fn(m: vec2, foot: vec2, wall: float) -> vec4 {
            let pane = self.glaze_pane()
            let wear = self.glaze_wear()
            let storey = self.glaze_room().y
            let at = m / vec2(pane.x, storey)
            let id = floor(at)
            let far = self.glaze_far(foot)
            let calm = 1.0 - max(far.x, far.y)
            let r = self.glaze_random(vec3(id.x, id.y, wall + 3.0))
            // Every pane sits a little out of true: a reflection breaks at each mullion
            // instead of running on like one mirror.
            let lean = ((r.xy - vec2(0.5, 0.5)) * 2.0 + fract(at) - vec2(0.5, 0.5)) * (wear.w * calm)
            // Dirt gathers at the sill and in streaks below the head.
            let head = (pane.w - fract(at.y) * storey) / max(pane.w - pane.z, 0.01)
            let grain = self.glaze_random(vec3(floor(m.x * 7.0), id.y, wall)).x
            let film = wear.x * (0.6 + 1.1 * smoothstep(0.7, 1.0, head) * grain * calm)
            let drop = max(r.z - 0.84, 0.0) * 4.8
            let blind = self.glaze_cover((drop - head) * storey, foot.y) * step(0.001, drop) * calm
            return vec4(lean.x, lean.y, clamp(film, 0.0, 1.0), blind * 0.92)
        }
        // The pane's own normal.
        glaze_normal: fn(n: vec3, axes: vec3, sheet: vec4) -> vec3 {
            var along = vec3(axes.x, 0.0, axes.y)
            if axes.z < 0.5 || (axes.z > 1.5 && axes.z < 2.5) { along = vec3(0.0 - axes.y, 0.0, axes.x) }
            return normalize(n + along * sheet.x + vec3(0.0, sheet.y, 0.0))
        }
        glaze_fresnel: fn(facing: float) -> float {
            let least = self.glaze_glass().w
            let k = 1.0 - clamp(facing, 0.02, 1.0)
            let k2 = k * k
            return least + (1.0 - least) * (k2 * k2 * k)
        }
        // The share of the room's light that passes the pane.
        glaze_through: fn(sheet: vec4, fresnel: float) -> float {
            return (1.0 - sheet.z) * (1.0 - fresnel) * (1.0 - sheet.w)
        }
        // How much of the room the portal pass draws, from how large it is on screen.
        glaze_traced: fn(foot: vec2) -> float {
            let room = self.glaze_room()
            if room.z < 0.5 { return 0.0 }
            let size = min(room.x / max(foot.x, 0.00001), room.y / max(foot.y, 0.00001))
            return smoothstep(#(TRACED_FROM), #(TRACED_WHOLE), size)
        }
    }

    // The material lane's glass: reflections, dirt, blinds, and the rooms' pictures where
    // the portal pass does not draw the room.
    mod.draw.SceneGlazed = {
        ..mod.draw.Glazing
        // First picture layer of the rooms' light and of their depth; z is 1 with rooms.
        glaze_layers: fn() -> vec3 { return vec3(0.0, 0.0, 0.0) }
        glaze_picture_uv: fn(q: vec2, room: float, inset: float) -> vec2 {
            let page = room - floor(room / #((ROOMS_ACROSS * ROOMS_ACROSS) as f64)) * #((ROOMS_ACROSS * ROOMS_ACROSS) as f64)
            let row = floor(page / #(ROOMS_ACROSS as f64))
            let column = page - row * #(ROOMS_ACROSS as f64)
            let at = clamp(vec2(0.5 + q.x * 0.5, 0.5 - q.y * 0.5), vec2(inset, inset), vec2(1.0 - inset, 1.0 - inset))
            return (vec2(column, row) + at) / #(ROOMS_ACROSS as f64)
        }
        // A room seen from the point p of its window (-1..1 across and up) along `ray`,
        // the same units per room depth: (returned light, the day's share of it). A point
        // t of the depth in lands at p / (1 + t) in the picture. Near, the picture's
        // depth is marched and furniture shifts against the walls; `near` 0 takes the
        // room's shell alone.
        glaze_picture: fn(room: float, p: vec2, ray: vec2, near: float, foot: vec2, dx: vec2, dy: vec2) -> vec4 {
            let layers = self.glaze_layers()
            let layer = floor(room / #((ROOMS_ACROSS * ROOMS_ACROSS) as f64))
            let inset = clamp(max(foot.x, foot.y), 0.004, 0.45)
            let side = step(vec2(0.0, 0.0), ray) * 2.0 - vec2(1.0, 1.0)
            let reach = (side - p) / (side * max(abs(ray), vec2(0.00001, 0.00001)))
            let shell = clamp(min(reach.x, reach.y), 0.0, 1.0)
            var t = shell
            if near > 0.0 {
                var before = 0.0
                var gap = 0.0
                var found = 0.0
                for i in 0..10 {
                    if found < 0.5 {
                        let at = shell * (float(i) + 1.0) * 0.1
                        let uv = self.glaze_picture_uv((p + ray * at) / (1.0 + at), room, inset)
                        let over = at - self.mat_picture(vec3(uv.x, uv.y, layers.y + layer), dx, dy).x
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
            let uv = self.glaze_picture_uv((p + ray * t) / (1.0 + t), room, inset)
            let scale = 1.0 / (1.0 + t)
            let root = self.mat_picture(vec3(uv.x, uv.y, layers.x + layer), dx * scale, dy * scale).xyz
            let day = self.mat_picture(vec3(uv.x, uv.y, layers.y + layer), dx * scale, dy * scale).y
            return vec4(root * root * #(PICTURE_RANGE as f64), day)
        }

        // Glass in front of furnished rooms. `wall` is the lit surface around it.
        mat_glazed: fn(wall: vec3) -> vec3 {
            let at = self.mat_pos()
            let to_eye = self.toward_eye(at)
            let v = self.glaze_vector(normalize(to_eye))
            let n0 = self.glaze_vector(self.mat_geo_normal())
            let n = n0 * mix(-1.0, 1.0, step(0.0, dot(v, n0)))
            let axes = self.glaze_axes(n)
            let q = self.glaze_on_grid(self.glaze_in_plan(self.glaze_point(at), axes), axes.z)
            let m = vec2(self.glaze_along(q, axes.z), q.y)
            let mx = dFdx(m)
            let my = dFdy(m)
            let foot = abs(mx) + abs(my)
            if abs(n.y) > 0.5 { return wall }
            let glass = self.glaze_open(m, foot)
            if glass <= 0.002 { return wall }

            let cell = self.glaze_cell(q, axes.z)
            let out = self.glaze_out(axes.z)
            let sheet = self.glaze_sheet(m, foot, dot(cell, out) * 4.0 + axes.z)
            let pane = self.glaze_normal(n, axes, sheet)
            let facing = dot(v, pane)
            let fresnel = self.glaze_fresnel(facing)
            let t = self.glaze_turn
            let gn = vec3(pane.x * t.x - pane.z * t.y, pane.y, pane.x * t.y + pane.z * t.x)
            let r = gn * (2.0 * facing) - normalize(to_eye)
            let env = self.mat_reflection(at, r, 0.02)
            let glint = pow(max(dot(r, normalize(self.light_dir)), 0.0), 900.0) * 26.0

            let room = self.glaze_room()
            let day = self.glaze_day(self.sun_sky, self.sun_color)
            var seen = vec3(0.0, 0.0, 0.0)
            if self.glaze_layers().z > 0.5 {
                // The passes draw faces turned to the eye.
                let picture = 1.0 - self.glaze_traced(foot) * self.glaze_place.w * step(0.0, dot(v, n0))
                if picture > 0.0 {
                    let layout = self.glaze_layout(cell)
                    let side = self.glaze_kit_side(axes.z, layout)
                    let spot = self.glaze_to_kit(q - cell * vec3(room.x, room.y, room.x), room.x, layout)
                    let ray = self.glaze_to_kit(self.glaze_in_plan(v, axes) * -1.0, 0.0, layout)
                    let inward = max(dot(v, n), 0.06)
                    let p = vec2(self.glaze_along(spot, side) / room.x, spot.y / room.y) * 2.0 - vec2(1.0, 1.0)
                    let slope = vec2(self.glaze_along(ray, side), ray.y * room.x / room.y) * (2.0 / inward)
                    let share = foot / room.xy
                    let near = (1.0 - smoothstep(0.012, 0.024, max(share.x, share.y))) * smoothstep(0.55, 0.85, inward)
                    let scale = 1.0 / #(ROOMS_ACROSS as f64)
                    let lit = self.glaze_picture(layout.x * 4.0 + side, p, slope, near, share,
                        vec2(mx.x / room.x, mx.y / room.y) * scale, vec2(my.x / room.x, my.y / room.y) * scale)
                    let lamp = self.glaze_lamp(cell, layout, self.sun_sky, self.sun_color)
                    seen = lit.xyz * (day * lit.w + lamp * (1.0 - lit.w)) * self.glaze_tone(cell) * picture
                }
            } else {
                seen = day * (0.12 + 0.2 * self.glaze_random(cell).x)
            }

            let slat = 0.82 + 0.18 * mix(sin(q.y * 125.0), 0.0, smoothstep(0.006, 0.02, foot.y))
            let blind = (day * 0.3 + wall * 0.32) * (slat * sheet.w * (1.0 - sheet.z) * (1.0 - fresnel))
            let through = seen * self.glaze_glass().xyz * self.glaze_through(sheet, fresnel)
            let mirror = env * (fresnel * (1.0 - sheet.z))
            // A pane in shadow shows no glint.
            let sunlit = smoothstep(0.1, 0.35, wall.y / max(self.sun_color.y, 0.0001))
            let pane_color = through + blind + mirror + wall * sheet.z + self.sun_color * (glint * fresnel * sunlit)
            // The mirror is one term the reflection pass can take out and replace with
            // what the screen shows: worth its trace on panes wide enough to read,
            // handed over gradually. Farther ones keep the captured surroundings.
            let traced = fresnel * glass * (1.0 - smoothstep(0.03, 0.06, foot.x / self.glaze_pane().x))
            if glass > 0.5 && traced > 0.001 { self.ssr_surface(gn, 0.03, env * traced, vec3(traced, traced, traced), to_eye) }
            return mix(wall, pane_color, glass)
        }
    }
    mod.draw.mat_glazed_lighting = fn(direct: vec3, ambient: vec3) -> vec3 { return self.mat_glazed(direct + ambient) }

    // What the two passes share: the glazed meshes again, kept where they are what the
    // scene shows.
    mod.draw.PortalGlass = {
        ..mod.draw.Glazing
        alpha_blend: false
        cull_mode: @None
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.GameMeshVertexAo, geom.GameMeshAoGeom)
        depth_tex: texture_2d(float)
        u_pane: uniform(vec4(1.5, 0.04, 0.9, 3.8))
        u_room: uniform(vec4(6.0, 4.0, 0.0, 0.0))
        u_glass: uniform(vec4(0.86, 0.9, 0.88, 0.06))
        u_wear: uniform(vec4(0.05, 0.6, 0.8, 0.005))
        glaze_pane: fn() -> vec4 { return self.u_pane }
        glaze_room: fn() -> vec4 { return self.u_room }
        glaze_glass: fn() -> vec4 { return self.u_glass }
        glaze_wear: fn() -> vec4 { return self.u_wear }
        // The scene's camera, from positions relative to `u_origin`.
        u_clip: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        u_origin: uniform(vec3(0.0, 0.0, 0.0))
        u_eye: uniform(vec3(0.0, 0.0, 0.0))
        // xy: depth d to view depth y / (d + x), z: scene pixels a pixel here.
        u_view: uniform(vec4(0.0, 1.0, 1.0, 0.0))
        sun_sky: uniform(vec3(0.0, 0.0, 0.0))
        sun_color: uniform(vec3(0.0, 0.0, 0.0))
        v_at: varying(vec3f)
        v_normal: varying(vec3f)
        v_clip: varying(vec3f)
        oct_decode: mod.draw.DrawSceneSkinned.oct_decode

        vertex: fn() {
            let p = self.transform * vec4(self.geom.px, self.geom.py, self.geom.pz, 1.0)
            let clip = self.u_clip * vec4(p.xyz - self.u_origin, 1.0)
            self.v_at = p.xyz
            self.v_normal = (self.transform * vec4(self.oct_decode(unpack2f16(self.geom.nrm)), 0.0)).xyz
            self.v_clip = vec3(clip.x, clip.y, clip.w)
            self.vertex_pos = clip
        }
        portal_uv: fn() -> vec2 {
            return vec2(self.v_clip.x / self.v_clip.z * 0.5 + 0.5, 0.5 - self.v_clip.y / self.v_clip.z * 0.5)
        }
        // Whether the scene shows this very surface here, not one a few centimetres in front.
        // A plane's depth is linear on screen, so it is known at the centre of the depth's own
        // texel; what is left between the two is a few steps of the float it is kept in.
        portal_shown: fn(uv: vec2) -> bool {
            let d = self.u_view.y / self.v_clip.z - self.u_view.x
            let size = self.depth_tex.size()
            let aside = (floor(uv * size) + vec2(0.5, 0.5)) / size - uv
            let dx = dFdx(d)
            let dy = dFdy(d)
            let there = d + dx * aside.x / dFdx(uv.x) + dy * aside.y / dFdy(uv.y)
            return abs(self.depth_tex.sample_nearest(uv, 0.0).x - there) <= 0.0000006 + (abs(dx) + abs(dy)) * 0.1
        }
    }

    // The rooms of an uploaded atlas.
    mod.draw.RoomAtlas = {
        ..mod.draw.RayBvhTriangles
        rooms_tex: texture_2d(float)
        // First texel of the materials, the nodes, the triangles and the shells' light
        // (portals/mod.rs `atlas`).
        u_bases: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_size: uniform(vec3(6.0, 4.0, 6.0))
        room_texel: fn(i: u32) -> vec4 {
            let row = i / #(ATLAS_WIDTH as u32)
            let column = i - row * #(ATLAS_WIDTH as u32)
            let size = self.rooms_tex.size()
            return self.rooms_tex.sample_nearest(vec2((f32(column) + 0.5) / size.x, (f32(row) + 0.5) / size.y), 0.0)
        }
        fetch_bvh: fn(i: u32) -> vec4 { return self.room_texel(u32(self.u_bases.y) + i) }
        fetch_tri: fn(i: u32) -> vec4 { return self.room_texel(u32(self.u_bases.z) + i) }
        // Where a ray leaves the room (shell.rs `exit`): (t, -1 - face, u, v).
        room_exit: fn(ro: vec3, rd: vec3) -> vec4 {
            let ahead = step(vec3(0.0, 0.0, 0.0), rd)
            let least = (ahead * 2.0 - vec3(1.0, 1.0, 1.0)) * max(abs(rd), vec3(0.000001, 0.000001, 0.000001))
            let reach = max((ahead * self.u_size - ro) / least, vec3(0.0, 0.0, 0.0))
            let t = min(reach.x, min(reach.y, reach.z))
            let at = clamp((ro + rd * t) / self.u_size, vec3(0.0, 0.0, 0.0), vec3(1.0, 1.0, 1.0))
            if t == reach.x { return vec4(t, -1.0 - ahead.x, at.z, at.y) }
            if t == reach.y { return vec4(t, -3.0 - ahead.y, at.x, at.z) }
            return vec4(t, -5.0 - ahead.z, at.x, at.y)
        }
        // What a ray into a room ends on: its furniture (`trace_triangles`) or the shell.
        trace_room: fn(room: vec4, ro: vec3, rd: vec3) -> vec4 {
            let exit = self.room_exit(ro, rd)
            let hit = self.trace_triangles(ro, rd, exit.x, u32(room.x), u32(room.y), u32(room.z))
            if hit.y >= 0.0 { return hit }
            return exit
        }
        // Daylight, lamps and material of the shell of the set's `index`th room.
        shell_light: fn(index: float, hit: vec4) -> vec3 {
            let face = -1.0 - hit.y
            let at = hit.zw * #(shell::CELLS as f64)
            let cell = min(floor(at), vec2(#(shell::CELLS as f64 - 1.0), #(shell::CELLS as f64 - 1.0)))
            let f = at - cell
            let row = u32(self.u_bases.w + index * #(shell::SHELL_TEXELS as f64) + (face * #(shell::CELLS as f64 + 1.0) + cell.y) * #(shell::CELLS as f64) + cell.x)
            let ends = mix(self.room_texel(row), self.room_texel(row + #(shell::CELLS as u32)), f.y)
            let light = mix(ends.xy, ends.zw, f.x)
            return vec3(light.x, light.y, step(1.5, face) * step(face, 3.5) * (face - 1.0))
        }
        // What the hit surface returns: its albedo under the day's light and under the lamps'.
        room_surface: fn(index: float, room: vec4, hit: vec4, day: vec3, lamp: vec3) -> vec3 {
            var received = vec3(0.0, 0.0, 0.0)
            if hit.y >= 0.0 { received = self.triangle_light(hit, u32(room.z)).xyz } else { received = self.shell_light(index, hit) }
            let surface = self.room_texel(u32(self.u_bases.x + room.w + received.z))
            return surface.xyz * (day * received.x + lamp * (received.y + surface.w))
        }
    }

    // One ray into the room behind the pixel: its light and the view depth it ends at.
    mod.draw.DrawPortalTrace = mod.std.set_type_default() do #(DrawPortalTrace::script_shader(vm)){
        ..mod.draw.PortalGlass,
        ..mod.draw.RoomAtlas
        color_format: @Rgba16F

        fragment: fn() {
            let n = self.glaze_vector(normalize(self.v_normal))
            let to_eye = self.u_eye - self.v_at
            let v = self.glaze_vector(normalize(to_eye))
            let axes = self.glaze_axes(n)
            let q = self.glaze_on_grid(self.glaze_in_plan(self.glaze_point(self.v_at), axes), axes.z)
            let m = vec2(self.glaze_along(q, axes.z), q.y)
            let here = abs(dFdx(m)) + abs(dFdy(m))
            let shown = self.portal_shown(self.portal_uv())
            if !shown || abs(n.y) > 0.5 || dot(v, n) < 0.0 { discard() }
            // The composite reads the texels around a pixel: draw one more either way.
            let pane = self.glaze_pane()
            let up = fract(m.y / self.u_room.y) * self.u_room.y
            if up < pane.z - here.y * 2.0 || up > pane.w + here.y * 2.0 { discard() }
            if self.glaze_traced(here * (0.95 / self.u_view.z)) <= 0.0 { discard() }

            let cell = self.glaze_cell(q, axes.z)
            let layout = self.glaze_layout(cell)
            let ro = self.glaze_to_kit(q - cell * vec3(self.u_room.x, self.u_room.y, self.u_room.x), self.u_room.x, layout)
            let rd = self.glaze_to_kit(self.glaze_in_plan(v, axes) * -1.0, 0.0, layout)
            let index = layout.x * 4.0 + self.glaze_kit_side(axes.z, layout)
            let room = self.room_texel(u32(index))
            let hit = self.trace_room(room, ro, rd)
            let day = self.glaze_day(self.sun_sky, self.sun_color)
            let light = self.room_surface(index, room, hit, day, self.glaze_lamp(cell, layout, self.sun_sky, self.sun_color))
            let end = self.u_clip * vec4(self.v_at - normalize(to_eye) * hit.x - self.u_origin, 1.0)
            let toned = light * self.glaze_tone(cell)
            self.fb0 = vec4(toned.x, toned.y, toned.z, end.w)
        }
    }

    // The traced rooms added to the scene through their glass, at the scene's own
    // resolution, and the depth each such pixel shows for the temporal resolve.
    mod.draw.DrawPortalApply = mod.std.set_type_default() do #(DrawPortalApply::script_shader(vm)){
        ..mod.draw.PortalGlass
        // Premultiplied over with no alpha adds.
        alpha_blend: true
        fb1: fragment_output(1, vec4f)
        traced_tex: texture_2d(float)
        lin_ctl: uniform(vec4(1.0, 1.0, 1.0, 1.0))
        fog_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_eye: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_sun: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_glow: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_color: uniform(vec3(0.0, 0.0, 0.0))
        fog_density: uniform(0.0)
        scene_fog: mod.draw.ClusteredLighting.scene_fog
        air_fogged: mod.draw.ClusteredLighting.air_fogged

        // The four texels around `uv`, of those that hold a room.
        portal_room: fn(uv: vec2) -> vec4 {
            let size = self.traced_tex.size()
            let p = uv * size - vec2(0.5, 0.5)
            let base = floor(p)
            let f = p - base
            var sum = vec4(0.0, 0.0, 0.0, 0.0)
            var share = 0.0
            var most = 0.0
            var depth = 0.0
            for i in 0..4 {
                let k = float(i)
                let corner = vec2(k - floor(k * 0.5) * 2.0, floor(k * 0.5))
                let texel = self.traced_tex.sample_nearest((base + corner + vec2(0.5, 0.5)) / size, 0.0)
                let along = mix(vec2(1.0, 1.0) - f, f, corner)
                let w = (along.x * along.y + 0.0001) * step(0.0001, texel.w)
                sum = sum + texel * w
                share = share + w
                if w > most { most = w depth = texel.w }
            }
            return vec4(sum.xyz / max(share, 0.00001), depth)
        }
        fragment: fn() {
            let n = self.glaze_vector(normalize(self.v_normal))
            let v = self.glaze_vector(normalize(self.u_eye - self.v_at))
            let axes = self.glaze_axes(n)
            let q = self.glaze_on_grid(self.glaze_in_plan(self.glaze_point(self.v_at), axes), axes.z)
            let m = vec2(self.glaze_along(q, axes.z), q.y)
            let foot = abs(dFdx(m)) + abs(dFdy(m))
            let uv = self.portal_uv()
            let shown = self.portal_shown(uv)
            if !shown || abs(n.y) > 0.5 || dot(v, n) < 0.0 { discard() }
            let glass = self.glaze_open(m, foot)
            let traced = self.glaze_traced(foot)
            if glass <= 0.002 || traced <= 0.0 { discard() }

            let cell = self.glaze_cell(q, axes.z)
            let sheet = self.glaze_sheet(m, foot, dot(cell, self.glaze_out(axes.z)) * 4.0 + axes.z)
            let fresnel = self.glaze_fresnel(dot(v, self.glaze_normal(n, axes, sheet)))
            let through = self.glaze_through(sheet, fresnel)
            let room = self.portal_room(uv)
            // The air's own light is in the scene already: only what it lets pass.
            let fog = self.scene_fog(0.0, self.v_at, self.fog_density)
            let air = self.air_fogged(vec3(1.0, 1.0, 1.0), fog, self.v_at) - self.air_fogged(vec3(0.0, 0.0, 0.0), fog, self.v_at)
            let add = room.xyz * self.u_glass.xyz * air * (through * glass * traced)
            self.fb0 = vec4(add.x, add.y, add.z, 0.0)
            // The room's depth where the pixel is mostly room: panes full of sky, blinds
            // and mullions move with the wall.
            var depth = 0.0
            if room.w > 0.0 && traced * through * glass > 0.4 { depth = self.u_view.y / room.w - self.u_view.x }
            self.fb1 = vec4(depth, 0.0, 0.0, 1.0)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawPortalTrace {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawPortalApply {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
}
