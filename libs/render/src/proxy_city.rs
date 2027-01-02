//! The static world as a few thousand boxes, for reflections of what is off the screen.
//!
//! A sharp reflection whose screen-space ray finds nothing walks these boxes instead
//! (ssr.rs `DrawSsrFarTrace`). A box stands for a building, a slab, a wall or a tree and
//! holds what a mirror needs of it: the mean colour of its sides and its top, the rhythm
//! of its windows, and how much of the sun and the sky each face sees, baked. A hit costs
//! one walk and a few texels; it casts no further rays.
//!
//! - [`CitySource`] is the renderer's snapshot (renderer/proxy_city.rs): box solids and the
//!   placed models. [`CitySource::assemble`] turns it into boxes on a worker: a model that
//!   fills its bounds becomes a box; any other colours the box it hangs on.
//! - [`ProxyCity`] is the boxes, their BVH and their baked light. [`ProxyCity::seen`] is
//!   the CPU twin of the shader's `city_seen`.
//! - [`CityState`] keeps one built and uploaded: it rebuilds when the world's static
//!   content has settled, and bakes the sun again when it has moved.

use crate::cloud_dome::HASH;
use crate::fast_gi::Mesh;
use makepad_draw::*;
use makepad_draw::makepad_platform::thread::{checkpoint_when_due, Class, TaskHandle};
use makepad_ray_bvh::{node_texels, nodes_facing, realtime::{BoxBvh, BoxHit, OrientedBox, BOX_TEXELS}, FlatNode};
use std::sync::Arc;

/// Boxes a city holds. Past it the smallest go, and the log says so.
pub const MAX_BOXES: usize = 4096;
pub const ATLAS_WIDTH: usize = 512;
/// Texels a box's look takes, after the boxes themselves:
///
/// ```text
/// (sides' colour, crown's taper + 1, or 0) (top's colour, glass share) (glow, lit share)
/// (bay, storey, pane's share of the bay, of the storey) (pane's middle in the storey, reflectance, seed, 0)
/// then per face (sun at its foot, sun at its head, sky at its foot, sky at its head)
/// ```
pub const LOOK_TEXELS: usize = 11;
/// Tree crowns a ray may pass beside before it gives up.
const CROWNS: usize = 4;
const SKY_RAYS: usize = 14;
/// Metres a shadow ray reaches.
const BAKE_REACH: f32 = 600.0;
/// The sun is baked again once it has moved this far (cosine; about 1.5 degrees).
const SUN_MOVED: f32 = 0.999_66;
/// Frames the static world must stand still before its city is built.
const SETTLED: u32 = 20;
/// Milliseconds a frame may spend on copying meshes for the worker.
const COPY_MS: f64 = 0.5;
/// How far (m) behind a box's face the panes and panels it is coloured by may be set.
const SET_BACK: f32 = 0.8;
/// A cut-out mesh wider than this many times its height is no single plant.
const PLANT_WIDTH: f32 = 3.0;
/// Triangles a model's placements may have together to colour boxes one by one; past it
/// each placement does so by its mean sides.
const FINE_TRIANGLES: usize = 400_000;

/// The windows of a facade, in metres and shares.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Windows {
    pub bay: f32,
    pub storey: f32,
    /// The pane's share of its bay and storey, and its middle's height in the storey.
    pub pane: [f32; 2],
    pub middle: f32,
    pub reflectance: f32,
    /// Share of windows lit after dark.
    pub lit: f32,
    pub seed: f32,
}

/// A box and its mean look, in linear light.
#[derive(Clone, Copy, Debug)]
pub struct ProxyBox {
    pub shape: OrientedBox,
    pub side: Vec3f,
    pub top: Vec3f,
    pub glow: Vec3f,
    /// The windows and the share of the sides they are on.
    pub windows: Option<(Windows, f32)>,
    /// A tree rather than a block: how much narrower its head is than its middle (0..1).
    pub crown: Option<f32>,
}

/// The light a hit is shaded with, `toward` pointing to the sun.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CityLight {
    pub toward: Vec3f,
    pub sun: Vec3f,
    pub sky: Vec3f,
    pub ground: Vec3f,
}

#[derive(Clone, Default)]
pub struct ProxyCity {
    bvh: BoxBvh,
    /// The tree in the order each quarter of the compass meets it ([`quarter`]).
    nodes: [Vec<FlatNode>; 4],
    /// In BVH order, as `light`.
    boxes: Vec<ProxyBox>,
    /// Per face: the sun's visibility at its foot and head, then the sky's.
    light: Vec<[[f32; 4]; 6]>,
    sun: Vec3f,
}

fn mul(a: Vec3f, b: Vec3f) -> Vec3f { vec3f(a.x * b.x, a.y * b.y, a.z * b.z) }
fn mix(a: f32, b: f32, t: f32) -> f32 { a + (b - a) * t }
fn mix3(a: Vec3f, b: Vec3f, t: f32) -> Vec3f { a + (b - a) * t }
fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
fn luminance(c: Vec3f) -> f32 { c.x * 0.2126 + c.y * 0.7152 + c.z * 0.0722 }
fn linear(c: Vec3f) -> Vec3f { vec3f(c.x.max(0.0).powf(2.2), c.y.max(0.0).powf(2.2), c.z.max(0.0).powf(2.2)) }

/// Which of [`ProxyCity::nodes`] a ray along `d` walks.
fn quarter(d: Vec3f) -> usize { (d.x < 0.0) as usize + (d.z < 0.0) as usize * 2 }

/// The outward normal of a face, along the box's axes.
fn face_normal(face: usize) -> Vec3f {
    let s = (face % 2) as f32 * 2.0 - 1.0;
    match face / 2 { 0 => vec3f(s, 0.0, 0.0), 1 => vec3f(0.0, s, 0.0), _ => vec3f(0.0, 0.0, s) }
}

/// Share of a filter `width` wide around `x` that a band of `share` in every unit covers,
/// its middle at `middle`.
fn band(x: f32, middle: f32, share: f32, width: f32) -> f32 {
    let w = width.clamp(0.001, 1.0);
    let covered = |x: f32| x.floor() * share + (x - x.floor()).min(share);
    let at = x - middle + share * 0.5;
    (covered(at + w * 0.5) - covered(at - w * 0.5)) / w
}

/// One number in 0..1 for a window.
fn cell_random(x: f32, y: f32, seed: f32) -> f32 {
    let cell = |v: f32| (v + 32768.0) as u32;
    let mut h = cell(x).wrapping_mul(HASH[0]) ^ cell(y).wrapping_mul(HASH[1]) ^ cell(seed).wrapping_mul(HASH[2]);
    h ^= h >> 13;
    h = h.wrapping_mul(HASH[3]);
    h ^= h >> 15;
    (h & 65535) as f32 / 65535.0
}

/// Directions of the bake's sky rays about +y, evenly over the cosine.
fn sky_ray(i: usize) -> Vec3f {
    let (u, turn) = ((i as f32 + 0.5) / SKY_RAYS as f32, i as f32 * 2.399_963);
    let r = u.sqrt();
    vec3f(r * turn.cos(), (1.0 - u).sqrt(), r * turn.sin())
}

impl ProxyCity {
    /// Boxes, their tree and their light; `None` when the job was given up.
    pub fn build(boxes: &[ProxyBox], toward: Vec3f) -> Option<Self> {
        let shapes: Vec<OrientedBox> = boxes.iter().map(|b| b.shape).collect();
        let bvh = BoxBvh::build(&shapes);
        let boxes: Vec<ProxyBox> = bvh.order.iter().map(|&i| boxes[i as usize]).collect();
        let mut city = Self { light: vec![[[1.0; 4]; 6]; boxes.len()], nodes: [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)].map(|(x, z)| nodes_facing(&bvh.nodes, x, z)), bvh, boxes, sun: toward };
        for i in 0..city.boxes.len() {
            checkpoint_when_due().ok()?;
            for face in 0..6 { for head in 0..2 { city.light[i][face][2 + head] = city.open_sky(i, face, head); } }
        }
        city.bake_sun(toward)?;
        Some(city)
    }

    fn trace(&self, ro: Vec3f, rd: Vec3f, reach: f32) -> Option<BoxHit> { self.bvh.trace_in(&self.nodes[quarter(rd)], ro, rd, reach) }

    pub fn is_empty(&self) -> bool { self.boxes.is_empty() }
    pub fn len(&self) -> usize { self.boxes.len() }

    /// A place on a face, just off it: `across` in -1..1, at its foot or its head.
    fn on_face(&self, i: usize, face: usize, across: f32, head: usize) -> (Vec3f, Vec3f) {
        let shape = &self.boxes[i].shape;
        let (h, n) = (shape.half(), face_normal(face));
        let up = head as f32 * 1.6 - 0.8;
        let at = match face / 2 {
            0 => vec3f(n.x * h.x, up * h.y, across * h.z),
            1 => vec3f(across * h.x, n.y * h.y, up * h.z),
            _ => vec3f(across * h.x, up * h.y, n.z * h.z),
        };
        let normal = shape.world_dir(n);
        (shape.center() + shape.world_dir(at) + normal * 0.05, normal)
    }

    fn open_sky(&self, i: usize, face: usize, head: usize) -> f32 {
        let (at, n) = self.on_face(i, face, 0.0, head);
        let side = if n.y.abs() < 0.9 { vec3f(0.0, 1.0, 0.0) } else { vec3f(1.0, 0.0, 0.0) };
        let x = Vec3f::cross(side, n).normalize();
        let z = Vec3f::cross(x, n);
        let (mut open, mut all) = (0.0, 0.0);
        for k in 0..SKY_RAYS {
            let r = sky_ray(k);
            let d = x * r.x + n * r.y + z * r.z;
            if d.y <= 0.0 { continue; }
            all += 1.0;
            if self.trace(at, d, BAKE_REACH).is_none() { open += 1.0; }
        }
        if all > 0.0 { open / all } else { 1.0 }
    }

    /// The sun's visibility over every face, with the sun `toward`.
    pub fn bake_sun(&mut self, toward: Vec3f) -> Option<()> {
        for i in 0..self.boxes.len() {
            checkpoint_when_due().ok()?;
            for face in 0..6 {
                for head in 0..2 {
                    let mut lit = 0.0;
                    for across in [-0.6, 0.0, 0.6] {
                        let (at, n) = self.on_face(i, face, across, head);
                        if n.dot(toward) > 0.0 && self.trace(at, toward, BAKE_REACH).is_none() { lit += 1.0 / 3.0; }
                    }
                    self.light[i][face][head] = lit;
                }
            }
        }
        self.sun = toward;
        Some(())
    }

    /// The city along a ray: premultiplied light, and its cover. `cone` is the width of the
    /// ray per metre.
    pub fn seen(&self, ro: Vec3f, rd: Vec3f, reach: f32, cone: f32, light: &CityLight) -> [f32; 4] {
        let mut from = 0.0;
        for _ in 0..CROWNS {
            let Some(hit) = self.trace(ro + rd * from, rd, reach - from) else { return [0.0; 4] };
            let t = from + hit.t;
            let i = hit.index as usize;
            let b = &self.boxes[i];
            let (p, d, h) = (b.shape.local_point(ro + rd * t), b.shape.local_dir(rd), b.shape.half());
            let seen = match b.crown {
                Some(taper) => self.crown(i, hit.face as usize, taper, p, d, h, light),
                None => Some(self.block(i, hit.face as usize, p, d, h, t * cone, light)),
            };
            if let Some(c) = seen {
                let cover = 1.0 - smoothstep(0.75, 1.0, t / reach);
                return [c.x * cover, c.y * cover, c.z * cover, cover];
            }
            from = t + 0.02;
        }
        [0.0; 4]
    }

    /// A tree where the ray passes its trunk nearest, or `None` where it passes beside it.
    fn crown(&self, i: usize, face: usize, taper: f32, p: Vec3f, d: Vec3f, h: Vec3f, light: &CityLight) -> Option<Vec3f> {
        let flat = d.x * d.x + d.z * d.z;
        let along = if flat > 0.0001 { ((0.0 - p.x * d.x - p.z * d.z) / flat).max(0.0) } else { h.y };
        let q = p + d * along;
        let v = q.y / (2.0 * h.y) + 0.5;
        if !(0.0..=1.0).contains(&v) { return None; }
        let (x, z) = (q.x / h.x, q.z / h.z);
        let ragged = cell_random((v * 14.0).floor(), if x + z > 0.0 { 1.0 } else { 0.0 }, i as f32);
        let round = (1.0 - (2.0 * v - 1.0) * (2.0 * v - 1.0)).max(0.0).sqrt();
        let width = mix(round, 1.0 - v, taper) * (0.72 + 0.28 * ragged);
        let off = (x * x + z * z).sqrt();
        if off > width { return None; }
        let toward_eye = (1.0 - (off / width.max(0.001)) * (off / width.max(0.001))).max(0.0).sqrt();
        let n = self.boxes[i].shape.world_dir(vec3f(x, 0.35, z) - d * toward_eye).normalize();
        let l = self.light[i][face];
        let sun = light.sun * ((n.dot(light.toward) * 0.7 + 0.3).max(0.0) * mix(l[0], l[1], v));
        let ambient = mix3(light.ground, light.sky, n.y * 0.5 + 0.5) * (0.3 + 0.7 * mix(l[2], l[3], v));
        // Leaves shade each other toward the trunk.
        Some(mul(self.boxes[i].side, sun + ambient) * (0.55 + 0.45 * v))
    }

    #[allow(clippy::too_many_arguments)]
    fn block(&self, i: usize, face: usize, p: Vec3f, d: Vec3f, h: Vec3f, width: f32, light: &CityLight) -> Vec3f {
        let b = &self.boxes[i];
        let local = face_normal(face);
        let n = b.shape.world_dir(local);
        let v = if face / 2 == 1 { 0.5 } else { (p.y / (2.0 * h.y) + 0.5).clamp(0.0, 1.0) };
        let l = self.light[i][face];
        let sun = light.sun * (n.dot(light.toward).max(0.0) * mix(l[0], l[1], v));
        let open = mix(l[2], l[3], v);
        let ambient = mix3(light.ground, light.sky, n.y * 0.5 + 0.5) * (0.3 + 0.7 * open);
        let wall = mul(if face == 3 { b.top } else { b.side }, sun + ambient);
        let mut seen = wall;
        if let (Some((w, share)), true) = (b.windows, face / 2 != 1) {
            let facing = (0.0 - d.dot(local)).max(0.05);
            let across = if face / 2 == 0 { p.z } else { p.x } / w.bay;
            let up = (p.y + h.y) / w.storey;
            let (wide, tall) = (width / (w.bay * facing), width / w.storey);
            let glass = share * band(across, 0.5, w.pane[0], wide) * band(up, w.middle, w.pane[1], tall);
            let away = d - local * (2.0 * d.dot(local));
            let away = b.shape.world_dir(away);
            let mirrored = mix3(light.ground, light.sky, smoothstep(-0.1, 0.3, away.y)) * (0.4 + 0.6 * open);
            let shine = w.reflectance + (1.0 - w.reflectance) * (1.0 - facing).max(0.0).powi(5);
            let day = luminance(light.sky + light.sun * 0.3);
            let lit = w.lit * mix(0.3, 1.0, 1.0 - smoothstep(0.05, 0.4, day));
            let on = if cell_random(across.floor(), up.floor(), w.seed + face as f32) < lit { 1.0 } else { 0.0 };
            let on = mix(on, lit, smoothstep(0.5, 1.5, wide.max(tall)));
            let room = light.sky * 0.06 + vec3f(1.0, 0.74, 0.46) * (on * 0.45);
            seen = mix3(seen, room * (1.0 - shine) + mirrored * shine, glass);
        }
        seen + b.glow
    }

    /// Nodes, boxes and looks, a row of [`ATLAS_WIDTH`] after another.
    pub fn atlas(&self) -> CityAtlas {
        let mut texels: Vec<f32> = self.nodes.iter().flat_map(|n| node_texels(n)).collect();
        let boxes = texels.len() / 4;
        texels.extend(self.bvh.box_texels());
        let looks = texels.len() / 4;
        for (b, light) in self.boxes.iter().zip(&self.light) {
            let (w, share) = b.windows.unwrap_or((Windows { bay: 1.0, storey: 1.0, pane: [0.0; 2], middle: 0.5, reflectance: 0.0, lit: 0.0, seed: 0.0 }, 0.0));
            texels.extend([b.side.x, b.side.y, b.side.z, b.crown.map_or(0.0, |t| t + 1.0)]);
            texels.extend([b.top.x, b.top.y, b.top.z, share]);
            texels.extend([b.glow.x, b.glow.y, b.glow.z, w.lit]);
            texels.extend([w.bay, w.storey, w.pane[0], w.pane[1]]);
            texels.extend([w.middle, w.reflectance, w.seed, 0.0]);
            for face in light { texels.extend(face); }
        }
        let height = (texels.len() / 4).div_ceil(ATLAS_WIDTH).max(1);
        texels.resize(height * ATLAS_WIDTH * 4, 0.0);
        CityAtlas { texels, height, bases: [self.bvh.nodes.len() as f32, boxes as f32, looks as f32] }
    }
}

/// A city as the shader reads it.
pub struct CityAtlas {
    texels: Vec<f32>,
    height: usize,
    /// How many nodes each quarter has, then the first texel of the boxes and of their looks.
    bases: [f32; 3],
}

impl CityAtlas {
    pub fn bytes(&self) -> usize { self.texels.len() * 4 }

    pub fn upload(self, cx: &mut Cx) -> CityTexture {
        let texture = Texture::new_with_format(cx, TextureFormat::VecRGBAf32 {
            width: ATLAS_WIDTH, height: self.height, data: Some(self.texels), updated: TextureUpdated::Full,
        });
        CityTexture { texture, height: self.height, bases: self.bases }
    }
}

#[derive(Clone)]
pub struct CityTexture {
    texture: Texture,
    height: usize,
    bases: [f32; 3],
}

impl CityTexture {
    /// For a program with `mod.draw.ProxyCity`, whose `city_tex` is texture `slot`. `reach`
    /// is how far (m) its rays go, `cone` their width per metre.
    pub fn bind(&self, cx: &Cx, dv: &mut DrawVars, slot: usize, reach: f32, cone: f32, light: &CityLight) {
        dv.set_texture(slot, &self.texture);
        dv.set_uniform(cx, id!(city_ctl), &[self.bases[0], self.bases[1], self.bases[2], reach]);
        dv.set_uniform(cx, id!(city_texels), &[1.0 / ATLAS_WIDTH as f32, 1.0 / self.height as f32]);
        for (name, v, w) in [(id!(city_toward), light.toward, cone), (id!(city_sun), light.sun, 0.0), (id!(city_sky), light.sky, 0.0), (id!(city_ground), light.ground, 0.0)] {
            dv.set_uniform(cx, name, &[v.x, v.y, v.z, w]);
        }
    }
}

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    // `ProxyCity::seen`, statement for statement. `city_tex` is declared here: a program
    // spreads this after its own textures.
    mod.draw.ProxyCity = {
        ..mod.draw.RayBvhBoxes
        city_tex: texture_2d(float)
        // Nodes in each quarter's tree (0: no city), the first texel of the boxes and of the looks, the rays' reach.
        city_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        city_texels: uniform(vec2(1.0, 1.0))
        // The sun's direction, and the rays' width per metre.
        city_toward: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        city_sun: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        city_sky: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        city_ground: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        city_texel: fn(i: u32) -> vec4 {
            let row = i / #(ATLAS_WIDTH as u32)
            let column = i - row * #(ATLAS_WIDTH as u32)
            return self.city_tex.sample_nearest(vec2(f32(column) + 0.5, f32(row) + 0.5) * self.city_texels, 0.0)
        }
        fetch_bvh: fn(i: u32) -> vec4 { return self.city_texel(i) }
        fetch_box: fn(i: u32) -> vec4 { return self.city_texel(u32(self.city_ctl.y) + i) }
        city_band: fn(x: float, middle: float, share: float, width: float) -> float {
            let w = clamp(width, 0.001, 1.0)
            let at = x - middle + share * 0.5
            let a = at + w * 0.5
            let b = at - w * 0.5
            return (floor(a) * share + min(a - floor(a), share) - floor(b) * share - min(b - floor(b), share)) / w
        }
        city_random: fn(x: float, y: float, seed: float) -> float {
            var h = (u32(x + 32768.0) * #(HASH[0])) ^ (u32(y + 32768.0) * #(HASH[1])) ^ (u32(seed + 32768.0) * #(HASH[2]))
            h = h ^ (h >> 13u)
            h = h * #(HASH[3])
            h = h ^ (h >> 15u)
            return f32(h & 65535u) / 65535.0
        }
        // `d` along a box's axes, in the world.
        city_world: fn(d: vec3, axis_x: vec3, axis_y: vec3) -> vec3 {
            return axis_x * d.x + axis_y * d.y + cross(axis_x, axis_y) * d.z
        }
        // The tree's colour and 1, or 0 where the ray passes beside it.
        city_crown: fn(index: float, side: vec4, l: vec4, p: vec3, d: vec3, h: vec3, axis_x: vec3, axis_y: vec3) -> vec4 {
            let none = vec4(0.0, 0.0, 0.0, 0.0)
            let flat = d.x * d.x + d.z * d.z
            var along = h.y
            if flat > 0.0001 { along = max((0.0 - p.x * d.x - p.z * d.z) / flat, 0.0) }
            let q = p + d * along
            let v = q.y / (2.0 * h.y) + 0.5
            if v < 0.0 || v > 1.0 { return none }
            let x = q.x / h.x
            let z = q.z / h.z
            var flank = 0.0
            if x + z > 0.0 { flank = 1.0 }
            let ragged = self.city_random(floor(v * 14.0), flank, index)
            let round = sqrt(max(1.0 - (2.0 * v - 1.0) * (2.0 * v - 1.0), 0.0))
            let width = mix(round, 1.0 - v, side.w - 1.0) * (0.72 + 0.28 * ragged)
            let off = sqrt(x * x + z * z)
            if off > width { return none }
            let share = off / max(width, 0.001)
            let n = normalize(self.city_world(vec3(x, 0.35, z) - d * sqrt(max(1.0 - share * share, 0.0)), axis_x, axis_y))
            let sun = self.city_sun.xyz * (max(dot(n, self.city_toward.xyz) * 0.7 + 0.3, 0.0) * mix(l.x, l.y, v))
            let ambient = mix(self.city_ground.xyz, self.city_sky.xyz, n.y * 0.5 + 0.5) * (0.3 + 0.7 * mix(l.z, l.w, v))
            return vec4(side.xyz * (sun + ambient) * (0.55 + 0.45 * v), 1.0)
        }
        city_block: fn(look: u32, side: vec3, l: vec4, face: float, p: vec3, d: vec3, h: vec3, width: float, axis_x: vec3, axis_y: vec3) -> vec3 {
            var local = vec3(0.0, 0.0, face * 2.0 - 9.0)
            if face < 1.5 { local = vec3(face * 2.0 - 1.0, 0.0, 0.0) }
            else if face < 3.5 { local = vec3(0.0, face * 2.0 - 5.0, 0.0) }
            let level = abs(local.y) > 0.5
            let n = self.city_world(local, axis_x, axis_y)
            var v = 0.5
            if !level { v = clamp(p.y / (2.0 * h.y) + 0.5, 0.0, 1.0) }
            let sun = self.city_sun.xyz * (max(dot(n, self.city_toward.xyz), 0.0) * mix(l.x, l.y, v))
            let open = mix(l.z, l.w, v)
            let ambient = mix(self.city_ground.xyz, self.city_sky.xyz, n.y * 0.5 + 0.5) * (0.3 + 0.7 * open)
            let top = self.city_texel(look + 1u)
            let glow = self.city_texel(look + 2u)
            var albedo = side
            if level && local.y > 0.0 { albedo = top.xyz }
            var seen = albedo * (sun + ambient)
            if top.w > 0.0 && !level {
                let grid = self.city_texel(look + 3u)
                let pane = self.city_texel(look + 4u)
                let facing = max(0.0 - dot(d, local), 0.05)
                var along = p.x
                if abs(local.x) > 0.5 { along = p.z }
                let across = along / grid.x
                let up = (p.y + h.y) / grid.y
                let wide = width / (grid.x * facing)
                let tall = width / grid.y
                let glass = top.w * self.city_band(across, 0.5, grid.z, wide) * self.city_band(up, pane.x, grid.w, tall)
                let away = self.city_world(d - local * (2.0 * dot(d, local)), axis_x, axis_y)
                let mirrored = mix(self.city_ground.xyz, self.city_sky.xyz, smoothstep(-0.1, 0.3, away.y)) * (0.4 + 0.6 * open)
                let shine = pane.y + (1.0 - pane.y) * pow(max(1.0 - facing, 0.0), 5.0)
                let day = dot(self.city_sky.xyz + self.city_sun.xyz * 0.3, vec3(0.2126, 0.7152, 0.0722))
                let lit = glow.w * mix(0.3, 1.0, 1.0 - smoothstep(0.05, 0.4, day))
                var on = 0.0
                if self.city_random(floor(across), floor(up), pane.z + face) < lit { on = 1.0 }
                on = mix(on, lit, smoothstep(0.5, 1.5, max(wide, tall)))
                let room = self.city_sky.xyz * 0.06 + vec3(1.0, 0.74, 0.46) * (on * 0.45)
                seen = mix(seen, room * (1.0 - shine) + mirrored * shine, glass)
            }
            return seen + glow.xyz
        }
        // The city along a ray (premultiplied light, cover).
        city_seen: fn(ro: vec3, rd: vec3) -> vec4 {
            let none = vec4(0.0, 0.0, 0.0, 0.0)
            let reach = self.city_ctl.w
            var tree = 0u
            if rd.x < 0.0 { tree = 1u }
            if rd.z < 0.0 { tree = tree + 2u }
            tree = tree * u32(self.city_ctl.x)
            var passed = 0.0
            for i in 0..#(CROWNS) {
                let hit = self.trace_boxes(ro + rd * passed, rd, reach - passed, tree, u32(self.city_ctl.x), 0u)
                if hit.y < 0.0 { return none }
                let t = passed + hit.x
                let index = u32(hit.y)
                let at = index * #(BOX_TEXELS as u32)
                let b0 = self.fetch_box(at)
                let b1 = self.fetch_box(at + 1u)
                let b2 = self.fetch_box(at + 2u)
                let h = vec3(b0.w, b1.w, b2.w)
                let p = self.box_frame(ro + rd * t - b0.xyz, b1.xyz, b2.xyz)
                let d = self.box_frame(rd, b1.xyz, b2.xyz)
                let look = u32(self.city_ctl.z) + index * #(LOOK_TEXELS as u32)
                let side = self.city_texel(look)
                let l = self.city_texel(look + 5u + u32(hit.z))
                var seen = none
                if side.w > 0.5 { seen = self.city_crown(hit.y, side, l, p, d, h, b1.xyz, b2.xyz) }
                else { seen = vec4(self.city_block(look, side.xyz, l, hit.z, p, d, h, t * self.city_toward.w, b1.xyz, b2.xyz), 1.0) }
                if seen.w > 0.5 { return seen * (1.0 - smoothstep(0.75, 1.0, t / reach)) }
                passed = t + 0.02
            }
            return none
        }
    }
}

/// A box solid of the world. `look`: its own encoded colour, or `None` where another mesh
/// draws its faces.
pub(crate) struct CitySolid {
    pub shape: OrientedBox,
    pub look: Option<Vec3f>,
    pub glow: Vec3f,
}

/// One material of a placed model.
pub(crate) struct CityLayer {
    pub mesh: Arc<Mesh>,
    pub emission: Vec3f,
    pub windows: Option<Windows>,
    pub cutout: bool,
}

pub(crate) struct CityModel {
    pub layers: Vec<CityLayer>,
    pub placements: Vec<(Mat4f, Vec3f)>,
}

#[derive(Default)]
pub(crate) struct CitySource {
    pub solids: Vec<CitySolid>,
    pub models: Vec<CityModel>,
}

/// What faces one way: area, colour and glow times area, and middle times area.
#[derive(Clone, Copy, Default)]
struct Patch { area: f32, colour: Vec3f, glow: Vec3f, middle: Vec3f, glass: f32 }

impl Patch {
    fn add(&mut self, area: f32, colour: Vec3f, glow: Vec3f, middle: Vec3f, glass: bool) {
        self.area += area;
        self.colour = self.colour + colour * area;
        self.glow = self.glow + glow * area;
        self.middle = self.middle + middle * area;
        if glass { self.glass += area; }
    }
}

/// The colours gathered on a box.
#[derive(Clone, Copy, Default)]
struct Dress { side: Patch, top: Patch, windows: Option<(Windows, f32)> }

impl Dress {
    fn add(&mut self, up: bool, patch: &Patch, windows: Option<Windows>) {
        let to = if up { &mut self.top } else { &mut self.side };
        to.area += patch.area;
        to.colour = to.colour + patch.colour;
        to.glow = to.glow + patch.glow;
        to.glass += patch.glass;
        if let Some(w) = windows.filter(|_| !up && patch.glass > self.windows.map_or(0.0, |w| w.1)) { self.windows = Some((w, patch.glass)); }
    }

    fn look(&self, shape: OrientedBox, fallback: Vec3f) -> ProxyBox {
        let mean = |p: &Patch, or: Vec3f| if p.area > 0.0 { p.colour * (1.0 / p.area) } else { or };
        let side = mean(&self.side, mean(&self.top, fallback));
        let area = (self.side.area + self.top.area).max(1.0e-6);
        ProxyBox {
            shape, side, top: mean(&self.top, side), glow: (self.side.glow + self.top.glow) * (1.0 / area),
            windows: self.windows.map(|w| (w.0, (self.side.glass / self.side.area.max(1.0e-6)).min(1.0))).filter(|w| w.1 > 0.1),
            crown: None,
        }
    }
}

fn point(m: &Mat4f, p: Vec3f) -> Vec3f { let p = m.transform_vec4(vec4(p.x, p.y, p.z, 1.0)); vec3f(p.x, p.y, p.z) }
fn direction(m: &Mat4f, d: Vec3f) -> Vec3f { let d = m.transform_vec4(vec4(d.x, d.y, d.z, 0.0)); vec3f(d.x, d.y, d.z) }

/// Every triangle of a layer: its corners' middle, its normal times twice its area, its
/// linear colour.
fn triangles(layer: &CityLayer, mut each: impl FnMut(Vec3f, Vec3f, Vec3f)) {
    let m = &layer.mesh;
    let image = m.image.as_ref().and_then(|i| i.texels());
    for ids in m.indices.chunks_exact(3) {
        let v = |k: usize| &m.vertices[ids[k] as usize * m.stride..];
        let at = |v: &[f32]| vec3f(v[0], v[1], v[2]);
        let (a, b, c) = (at(v(0)), at(v(1)), at(v(2)));
        let colour = (linear(m.vertex_color(v(0), image)) + linear(m.vertex_color(v(1), image)) + linear(m.vertex_color(v(2), image))) * (1.0 / 3.0);
        each((a + b + c) * (1.0 / 3.0), Vec3f::cross(b - a, c - a), colour);
    }
}

/// The face of a box that looks along `d`.
fn facing(d: Vec3f) -> usize {
    let (x, y, z) = (d.x.abs(), d.y.abs(), d.z.abs());
    let (axis, v) = if y >= x && y >= z { (1, d.y) } else if x >= z { (0, d.x) } else { (2, d.z) };
    axis * 2 + usize::from(v > 0.0)
}

impl CitySource {
    /// The boxes that stand for this snapshot; `None` when the job was given up.
    pub fn assemble(&self) -> Option<Vec<ProxyBox>> {
        let grey = vec3f(0.18, 0.18, 0.18);
        let shapes: Vec<OrientedBox> = self.solids.iter().map(|s| s.shape).collect();
        let bvh = BoxBvh::build(&shapes);
        let mut dress = vec![Dress::default(); shapes.len()];
        let mut boxes = Vec::new();
        // A patch of a mesh colours the solid it lies on, hangs before or is set back into.
        let on = |at: Vec3f, n: Vec3f, reach: f32| bvh.trace(at + n * SET_BACK, n * -1.0, reach + SET_BACK).map(|h| (bvh.order[h.index as usize] as usize, h.face));
        for model in &self.models {
            checkpoint_when_due().ok()?;
            let (mut lo, mut hi) = (vec3f(f32::MAX, f32::MAX, f32::MAX), vec3f(f32::MIN, f32::MIN, f32::MIN));
            for l in &model.layers { lo = Vec3f::min_componentwise(lo, l.mesh.lo); hi = Vec3f::max_componentwise(hi, l.mesh.hi); }
            if !(hi.x >= lo.x && hi.y >= lo.y && hi.z >= lo.z) { continue; }
            let size = hi - lo;
            let faces = [size.y * size.z, size.y * size.z, size.x * size.z, size.x * size.z, size.x * size.y, size.x * size.y];
            // Per layer and way it faces, its mean; and how much of the bounds is filled.
            let mut patches = vec![[Patch::default(); 6]; model.layers.len()];
            let (mut filled, mut leaves, mut all) = ([0.0f32; 6], 0.0, 0.0);
            let (mut head, mut middle) = ([0.0f32; 2], [0.0f32; 2]);
            for (l, sides) in model.layers.iter().zip(&mut patches) {
                triangles(l, |at, n, colour| {
                    let area = n.length() * 0.5;
                    if !(area > 0.0) { return; }
                    let face = facing(n);
                    sides[face].add(area, colour, l.emission, at, l.windows.is_some());
                    all += area;
                    if l.cutout { leaves += area; }
                    let share = |v: f32, lo: f32, size: f32| if size > 0.0 { (v - lo) / size } else { 0.5 };
                    let away = match face { 0 => share(at.x, lo.x, size.x), 1 => 1.0 - share(at.x, lo.x, size.x), 2 => share(at.y, lo.y, size.y), 3 => 1.0 - share(at.y, lo.y, size.y), 4 => share(at.z, lo.z, size.z), _ => 1.0 - share(at.z, lo.z, size.z) };
                    if away < 0.2 { filled[face] += area; }
                    let v = share(at.y, lo.y, size.y);
                    let r = ((at.x - (lo.x + hi.x) * 0.5) / size.x.max(0.01)).hypot((at.z - (lo.z + hi.z) * 0.5) / size.z.max(0.01));
                    if v > 0.75 { head = [head[0] + r * area, head[1] + area]; } else if v > 0.2 && v < 0.5 { middle = [middle[0] + r * area, middle[1] + area]; }
                });
            }
            let fill = (0..6).filter(|f| *f != 2).map(|f| (filled[f] / faces[f].max(1.0e-6)).min(1.0)).sum::<f32>() / 5.0;
            // Level meshes hold whole streets, and may keep a map in their texture's alpha.
            let plant = size.x.max(size.z) <= size.y * PLANT_WIDTH && model.layers.iter().all(|l| l.windows.is_none());
            let tree = plant && all > 0.0 && leaves > all * 0.4;
            let whole = |f: usize| patches.iter().zip(&model.layers).map(move |(p, l)| (p[f], l.windows));
            let mut own = Dress::default();
            for f in [0, 1, 4, 5, 3] { for (p, w) in whole(f) { own.add(f == 3, &p, w); } }
            let count: usize = model.layers.iter().map(|l| l.mesh.indices.len() / 3).sum();
            let fine = count.saturating_mul(model.placements.len()) <= FINE_TRIANGLES || model.placements.len() == 1;
            for (transform, tint) in &model.placements {
                checkpoint_when_due().ok()?;
                let axes = [direction(transform, vec3f(1.0, 0.0, 0.0)), direction(transform, vec3f(0.0, 1.0, 0.0)), direction(transform, vec3f(0.0, 0.0, 1.0))];
                let half = vec3f(size.x * axes[0].length(), size.y * axes[1].length(), size.z * axes[2].length()) * 0.5;
                let mut order = [half.x, half.y, half.z];
                order.sort_by(f32::total_cmp);
                let tint = linear(*tint);
                let stands = if tree { half.y >= 1.2 } else { fill > 0.45 && order[2] >= 1.2 && order[1] >= 0.7 && order[0] >= 0.35 };
                if stands {
                    let centre = point(transform, (lo + hi) * 0.5);
                    let shape = OrientedBox::new(centre, half, axes[0], axes[1]);
                    let mut b = own.look(shape, grey);
                    (b.side, b.top) = (mul(b.side, tint), mul(b.top, tint));
                    if tree {
                        let mean = |v: [f32; 2]| if v[1] > 0.0 { v[0] / v[1] } else { 0.0 };
                        b.crown = Some((1.0 - mean(head) / mean(middle).max(0.01)).clamp(0.0, 1.0));
                        b.windows = None;
                    }
                    boxes.push(b);
                    continue;
                }
                if tree || shapes.is_empty() { continue; }
                // A mirrored placement turns its triangles inside out.
                let hand = if Vec3f::cross(axes[0], axes[1]).dot(axes[2]) < 0.0 { -1.0 } else { 1.0 };
                let mut lay = |at: Vec3f, n: Vec3f, reach: f32, patch: Patch, windows: Option<Windows>| {
                    if let Some((solid, face)) = on(at, n, reach) { if face != 2 { dress[solid].add(face == 3, &patch, windows); } }
                };
                if fine {
                    for l in &model.layers {
                        triangles(l, |at, n, colour| {
                            let n = (Vec3f::cross(axes[1], axes[2]) * n.x + Vec3f::cross(axes[2], axes[0]) * n.y + Vec3f::cross(axes[0], axes[1]) * n.z) * hand;
                            let area = n.length() * 0.5;
                            if !(area > 0.0) { return; }
                            let mut p = Patch::default();
                            p.add(area, mul(colour, tint), l.emission, at, l.windows.is_some());
                            lay(point(transform, at), n.normalize(), 1.0, p, l.windows);
                        });
                    }
                } else {
                    for f in [0usize, 1, 3, 4, 5] {
                        let n = direction(transform, face_normal(f)).normalize();
                        for (p, w) in whole(f) {
                            if p.area <= 0.0 { continue; }
                            let at = point(transform, p.middle * (1.0 / p.area));
                            lay(at, n, 1.5, Patch { colour: mul(p.colour, tint), ..p }, w);
                        }
                    }
                }
            }
        }
        // A model standing in a solid is that solid's own drawing.
        let mut inside = boxes;
        inside.retain(|b| b.crown.is_some() || !self.solids.iter().any(|s| {
            let (p, h) = (s.shape.local_point(b.shape.center()), s.shape.half());
            p.x.abs() < h.x && p.y.abs() < h.y && p.z.abs() < h.z && b.shape.half().length() <= h.length() * 1.05
        }));
        let mut boxes = inside;
        for (s, d) in self.solids.iter().zip(&dress) {
            // Declared drawn by another mesh, and no mesh is there: nothing to see.
            if s.look.is_none() && d.side.area + d.top.area <= 0.0 { continue; }
            let mut b = d.look(s.shape, s.look.map_or(grey, linear));
            if let Some(own) = s.look { (b.side, b.top, b.glow) = (linear(own), linear(own), s.glow); }
            boxes.push(b);
        }
        for (i, b) in boxes.iter_mut().enumerate() { if let Some(w) = &mut b.windows { w.0.seed = (i % 8192) as f32; } }
        Some(boxes)
    }
}

/// The largest [`MAX_BOXES`], and how many were left out.
fn budgeted(mut boxes: Vec<ProxyBox>, most: usize) -> (Vec<ProxyBox>, usize) {
    let left = boxes.len().saturating_sub(most);
    if left > 0 {
        let size = |b: &ProxyBox| { let h = b.shape.half(); h.x * h.y + h.y * h.z + h.z * h.x };
        boxes.sort_by(|a, b| size(b).total_cmp(&size(a)));
        boxes.truncate(most);
    }
    (boxes, left)
}

/// A finished job: a new city, or the last one under a sun that moved.
struct Built { city: ProxyCity, atlas: CityAtlas, sun_only: bool, left: usize, ms: f64 }

/// What the city costs, for the log and the timings.
#[derive(Clone, Copy, Debug, Default)]
pub struct CityStats { pub boxes: usize, pub bytes: usize, pub worker_ms: f64, pub sun_ms: f64 }

/// Models still to copy for the worker: what to do with each, once.
pub(crate) type CityCopies = std::vec::IntoIter<crate::renderer::CityOrder>;

struct Gather { key: u64, source: CitySource, copies: CityCopies }

/// The one city of a renderer.
#[derive(Default)]
pub struct CityState {
    /// The static content last seen, and for how many frames.
    seen: (u64, u32),
    /// The content the city, or the one being built, is of.
    asked: Option<u64>,
    gather: Option<Gather>,
    job: Option<TaskHandle<Option<Built>>>,
    city: Option<Arc<ProxyCity>>,
    texture: Option<CityTexture>,
    pub stats: CityStats,
}

impl CityState {
    /// Nothing is traced: the next frame that wants a city builds it anew.
    pub(crate) fn release(&mut self) { *self = Self::default(); }

    pub(crate) fn texture(&self) -> Option<&CityTexture> { self.texture.as_ref() }

    /// Once the content `key` names has stood still, whether it wants a snapshot.
    pub(crate) fn wants(&mut self, key: u64) -> bool {
        self.seen = if self.seen.0 == key { (key, self.seen.1.saturating_add(1)) } else { (key, 0) };
        if self.gather.as_ref().is_some_and(|g| g.key != key) { (self.gather, self.asked) = (None, None); }
        self.asked != Some(key) && self.seen.1 >= SETTLED && self.gather.is_none() && self.job.is_none()
    }

    pub(crate) fn gather(&mut self, key: u64, source: CitySource, copies: Vec<crate::renderer::CityOrder>) {
        self.asked = Some(key);
        self.gather = Some(Gather { key, source, copies: copies.into_iter() });
    }

    /// Copy a few of the models the snapshot names, and hand the whole to the worker after
    /// the last. `copy` makes one.
    pub(crate) fn copy(&mut self, cx: &mut Cx, toward: Vec3f, mut copy: impl FnMut(&mut Cx, crate::renderer::CityOrder) -> Option<CityModel>) {
        let Some(g) = &mut self.gather else { return };
        let start = Cx::monotonic_now();
        while (Cx::monotonic_now() - start) * 1000.0 < COPY_MS {
            let Some(order) = g.copies.next() else {
                let Gather { source, .. } = self.gather.take().unwrap();
                self.job = cx.task_pool().submit(Class::Background, move || {
                    let start = Cx::monotonic_now();
                    let (boxes, left) = budgeted(source.assemble()?, MAX_BOXES);
                    let city = ProxyCity::build(&boxes, toward)?;
                    Some(Built { atlas: city.atlas(), city, sun_only: false, left, ms: (Cx::monotonic_now() - start) * 1000.0 })
                }).ok();
                return;
            };
            g.source.models.extend(copy(cx, order));
        }
    }

    /// Take what the worker finished; bake the sun again where it moved.
    pub(crate) fn step(&mut self, cx: &mut Cx, toward: Vec3f) {
        if let Some(done) = self.job.as_mut().and_then(|j| j.try_take()) {
            self.job = None;
            match done.ok().flatten() {
                Some(built) => {
                    self.stats.boxes = built.city.len();
                    self.stats.bytes = built.atlas.bytes();
                    if built.sun_only { self.stats.sun_ms = built.ms } else {
                        self.stats.worker_ms = built.ms;
                        let left = if built.left > 0 { format!("; the {} smallest are left out", built.left) } else { String::new() };
                        log!("proxy city: {} boxes, {} with windows, {} KB, {:.0} ms on the worker{left}", self.stats.boxes, built.city.boxes.iter().filter(|b| b.windows.is_some()).count(), self.stats.bytes / 1024, built.ms);
                    }
                    self.texture = (!built.city.is_empty()).then(|| built.atlas.upload(cx));
                    self.city = Some(Arc::new(built.city));
                }
                // Given up: ask again.
                None => self.asked = None,
            }
        }
        let Some(city) = self.city.as_ref().filter(|c| self.job.is_none() && !c.is_empty() && c.sun.dot(toward) < SUN_MOVED) else { return };
        let city = city.clone();
        self.job = cx.task_pool().submit(Class::Background, move || {
            let start = Cx::monotonic_now();
            let mut city = ProxyCity::clone(&city);
            city.bake_sun(toward)?;
            Some(Built { atlas: city.atlas(), city, sun_only: true, left: 0, ms: (Cx::monotonic_now() - start) * 1000.0 })
        }).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIGHT: CityLight = CityLight { toward: vec3f(0.6, 0.8, 0.0), sun: vec3f(3.0, 2.8, 2.5), sky: vec3f(0.5, 0.6, 0.8), ground: vec3f(0.2, 0.2, 0.2) };

    fn block(at: Vec3f, half: Vec3f, side: Vec3f) -> ProxyBox {
        let shape = OrientedBox::new(at, half, vec3f(1.0, 0.0, 0.0), vec3f(0.0, 1.0, 0.0));
        ProxyBox { shape, side, top: side, glow: Vec3f::default(), windows: None, crown: None }
    }

    /// A box mesh with its corners from `lo` to `hi`, in one packed colour.
    fn mesh(lo: Vec3f, hi: Vec3f, colour: u32) -> Arc<Mesh> {
        let (mut vertices, mut indices) = (Vec::new(), Vec::new());
        for face in 0..6 {
            let n = face_normal(face);
            let u = if face / 2 == 1 { vec3f(1.0, 0.0, 0.0) } else { vec3f(0.0, 1.0, 0.0) };
            let w = Vec3f::cross(n, u);
            let first = vertices.len() as u32 / 7;
            for (a, b) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let p = (n + u * a + w * b) * 0.5 + vec3f(0.5, 0.5, 0.5);
                vertices.extend([lo.x + (hi.x - lo.x) * p.x, lo.y + (hi.y - lo.y) * p.y, lo.z + (hi.z - lo.z) * p.z, 0.0, 0.0, f32::from_bits(colour), 0.0]);
            }
            indices.extend([first, first + 1, first + 2, first, first + 2, first + 3]);
        }
        Arc::new(Mesh::new(vertices, indices, 7, 5, None).unwrap())
    }

    fn layer(mesh: Arc<Mesh>) -> CityLayer { CityLayer { mesh, emission: Vec3f::default(), windows: None, cutout: false } }

    #[test]
    fn a_window_band_keeps_its_share_at_every_width() {
        assert!((band(0.5, 0.5, 0.4, 0.0) - 1.0).abs() < 1e-3);
        assert!(band(0.1, 0.5, 0.4, 0.0) < 1e-4);
        for width in [0.05, 0.3, 1.0] {
            let mean = (0..200).map(|i| band(i as f32 / 200.0, 0.5, 0.4, width)).sum::<f32>() / 200.0;
            assert!((mean - 0.4).abs() < 0.02, "{width}: {mean}");
        }
    }

    #[test]
    fn a_facade_is_shaded_by_its_street() {
        // Two towers across a street, the sun over the first.
        let boxes = [block(vec3f(12.0, 20.0, 0.0), vec3f(6.0, 20.0, 40.0), vec3f(0.5, 0.5, 0.5)), block(vec3f(-12.0, 20.0, 0.0), vec3f(6.0, 20.0, 40.0), vec3f(0.5, 0.5, 0.5))];
        let city = ProxyCity::build(&boxes, LIGHT.toward).unwrap();
        // From the street at the shaded tower's head and foot: +x is its sunward face.
        let at = |y: f32| city.seen(vec3f(0.0, y, 0.0), vec3f(-1.0, 0.0, 0.0), 500.0, 0.0, &LIGHT);
        let (foot, head) = (at(3.0), at(38.0));
        assert_eq!((foot[3], head[3]), (1.0, 1.0));
        assert!(head[0] > foot[0] * 2.0, "the street is in shade below: {foot:?} {head:?}");
        assert_eq!(city.seen(vec3f(0.0, 60.0, 0.0), vec3f(-1.0, 0.0, 0.0), 500.0, 0.0, &LIGHT), [0.0; 4], "over the roofs");
        assert_eq!(city.seen(vec3f(-12.0, 20.0, 0.0), vec3f(-1.0, 0.0, 0.0), 500.0, 0.0, &LIGHT), [0.0; 4], "out of its own box");
        let far = city.seen(vec3f(0.0, 38.0, 0.0), vec3f(-1.0, 0.0, 0.0), 6.5, 0.0, &LIGHT);
        assert!(far[3] < 0.5, "a hit fades out before the ray's end: {far:?}");
    }

    #[test]
    fn models_become_boxes_or_colour_the_box_they_hang_on() {
        let hang = |x: f32, y: f32, z: f32| Mat4f::translation(vec3f(x, y, z));
        let white = vec3f(1.0, 1.0, 1.0);
        let source = CitySource {
            solids: vec![
                CitySolid { shape: block(vec3f(0.0, 10.0, 0.0), vec3f(5.0, 10.0, 5.0), white).shape, look: None, glow: Vec3f::default() },
                CitySolid { shape: block(vec3f(90.0, 10.0, 0.0), vec3f(5.0, 10.0, 5.0), white).shape, look: None, glow: Vec3f::default() },
            ],
            models: vec![
                // Red panels, too thin to stand for themselves, on two sides of the first.
                CityModel { layers: vec![layer(mesh(vec3f(-5.0, -10.0, 0.0), vec3f(5.0, 10.0, 0.3), 0xff00_00ff))], placements: vec![(hang(0.0, 10.0, 5.0), white)] },
                // A house and a tree.
                CityModel { layers: vec![layer(mesh(vec3f(-3.0, 0.0, -3.0), vec3f(3.0, 6.0, 3.0), 0xff00_ff00))], placements: vec![(hang(30.0, 0.0, 0.0), white)] },
                CityModel { layers: vec![CityLayer { cutout: true, ..layer(mesh(vec3f(-1.0, 0.0, -1.0), vec3f(1.0, 6.0, 1.0), 0xff00_ff00)) }], placements: vec![(hang(50.0, 0.0, 0.0), white), (hang(55.0, 0.0, 0.0), white)] },
            ],
        };
        let boxes = source.assemble().unwrap();
        assert_eq!(boxes.len(), 4, "a solid nothing draws is left out: {boxes:#?}");
        assert_eq!(boxes.iter().filter(|b| b.crown.is_some()).count(), 2);
        let tower = boxes.iter().find(|b| b.shape.center().x == 0.0).unwrap();
        assert!(tower.side.x > 0.9 && tower.side.y < 0.01, "{tower:?}");
        let house = boxes.iter().find(|b| b.shape.center().x == 30.0).unwrap();
        assert!((house.shape.half().y - 3.0).abs() < 1e-4 && house.side.y > 0.9);
    }

    /// Panes stand back from the wall their box ends at, and still give it their rhythm.
    #[test]
    fn panes_set_back_into_a_wall_are_its_windows() {
        let white = vec3f(1.0, 1.0, 1.0);
        let windows = Windows { bay: 3.0, storey: 4.0, pane: [0.8, 0.6], middle: 0.5, reflectance: 0.08, lit: 0.5, seed: 0.0 };
        for back in [-0.1, 0.0, 0.4] {
            let source = CitySource {
                solids: vec![CitySolid { shape: block(vec3f(0.0, 10.0, 0.0), vec3f(5.0, 10.0, 5.0), white).shape, look: None, glow: Vec3f::default() }],
                models: vec![CityModel { layers: vec![CityLayer { windows: Some(windows), ..layer(mesh(vec3f(-5.0, 0.0, 0.0), vec3f(5.0, 20.0, 0.1), 0xff40_4040)) }], placements: vec![(Mat4f::translation(vec3f(0.0, 0.0, 4.9 - back)), white)] }],
            };
            let tower = source.assemble().unwrap().remove(0);
            assert!(tower.windows.is_some_and(|w| w.0.bay == 3.0 && w.1 > 0.9), "panes {back} m behind the face: {tower:?}");
        }
    }

    /// One mesh may draw the walls of a whole street, from a texture with alpha.
    #[test]
    fn a_street_of_walls_in_one_mesh_dresses_its_boxes() {
        let white = vec3f(1.0, 1.0, 1.0);
        let windows = Windows { bay: 1.5, storey: 4.0, pane: [0.9, 0.7], middle: 0.6, reflectance: 0.08, lit: 0.5, seed: 0.0 };
        let street = [(0.0, 0.0), (90.0, 0.0), (45.0, 60.0)];
        for windows in [Some(windows), None] {
            let wall = |(x, z): (f32, f32)| CityLayer { windows, cutout: true, ..layer(mesh(vec3f(x - 5.0, 0.0, z - 5.0), vec3f(x + 5.0, 20.0, z + 5.0), 0xff00_00ff)) };
            let source = CitySource {
                solids: street.map(|(x, z)| CitySolid { shape: block(vec3f(x, 10.0, z), vec3f(5.0, 10.0, 5.0), white).shape, look: None, glow: Vec3f::default() }).into(),
                models: vec![CityModel { layers: street.map(wall).into(), placements: vec![(Mat4f::identity(), white)] }],
            };
            let boxes = source.assemble().unwrap();
            assert_eq!(boxes.len(), 3, "{boxes:#?}");
            assert!(boxes.iter().all(|b| b.crown.is_none() && b.side.x > 0.9 && b.windows.is_some() == windows.is_some()), "{boxes:#?}");
        }
    }

    #[test]
    fn past_the_budget_the_smallest_boxes_go() {
        let boxes: Vec<ProxyBox> = (0..10).map(|i| block(vec3f(i as f32 * 9.0, 0.0, 0.0), vec3f(1.0, 1.0, 1.0) * (1.0 + i as f32), vec3f(1.0, 1.0, 1.0))).collect();
        let (kept, left) = budgeted(boxes.clone(), 4);
        assert_eq!((kept.len(), left), (4, 6));
        assert!(kept.iter().all(|b| b.shape.half().x >= 7.0));
        assert_eq!(budgeted(boxes, 10).1, 0);
    }

    #[test]
    fn the_far_trace_compiles_on_every_backend() {
        crate::custom_material::tests::with_vm(|vm| {
            let program = vm.heap().type_default_for_id(crate::ssr::DrawSsrFarTrace::script_type_id_static()).unwrap();
            crate::shaders::check_scene_backends(vm, program, "far reflections");
            assert!(vm.take_errors().is_empty());
        });
    }

    #[test]
    fn a_world_without_boxes_makes_no_city() {
        assert!(ProxyCity::build(&CitySource::default().assemble().unwrap(), LIGHT.toward).unwrap().is_empty());
        let mut state = CityState::default();
        assert!((0..SETTLED).all(|_| !state.wants(7)) && state.wants(7), "it waits for the world to stand still");
        assert!(!state.wants(8) && state.texture().is_none());
    }
}
