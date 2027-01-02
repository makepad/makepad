//! Furnished rooms behind glass.
//!
//! A facade is flat: its glazed surfaces show rooms that are not in the world's
//! geometry. A [`RoomSpec`] holds a few furnished rooms (kits) as small meshes; a worker
//! builds them once into a [`RoomSet`]: each kit's BVH, seen through each of its four
//! sides, with the light every corner receives through that window and from the room's
//! lamps traced and stored. A ray into a room then costs one walk through its furniture and
//! `albedo * (daylight * sky + lamps * lamp colour)`, with no shadow ray.
//!
//! Every glazed pixel finds its room from its place alone ([`shader`]): the facade's grid
//! cell picks the kit, a quarter turn, a mirror and a tint, so neighbouring panes look into
//! one room, and so do the two faces of a corner.
//!
//! - Near, the portal pass (renderer/portals.rs) traces the room at half resolution and
//!   adds it to the scene behind the material's own reflections.
//! - Where a room covers under some fifty pixels, and on devices that do not trace, the
//!   material reads [`RoomSet::pictures`]: the same rooms, rendered by the same tracer.

mod bake;
mod pictures;
pub(crate) mod shader;
mod shell;
#[cfg(test)]
mod tests;

pub use pictures::{RoomPictures, ROOMS_ACROSS};

use makepad_draw::*;
use makepad_ray_bvh::realtime::TriBvh;

/// A room is seen through one of its sides: +x, +z, -x, -z.
pub const ROOM_SIDES: usize = 4;
/// The narrowest pane a material may ask for, in metres.
pub(crate) const LEAST_PANE: f32 = 0.05;
/// Texels a row of the atlas holds.
pub const ATLAS_WIDTH: usize = 512;

/// A matte surface: linear albedo, and what it gives off while the lamps are lit, as a
/// multiple of the albedo.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RoomMaterial {
    pub albedo: [f32; 3],
    pub glow: f32,
}

/// A triangle of a room's furniture. `normal` points out of the solid.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomTri {
    pub corners: [Vec3f; 3],
    pub normal: Vec3f,
    /// Index into the kit's materials.
    pub material: u32,
    /// The side whose wall it hangs on: it is not there when that wall is the window.
    pub wall: Option<usize>,
}

/// A lamp shining every way: the irradiance over pi it gives a surface facing it, one
/// metre away.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomLamp {
    pub at: Vec3f,
    pub power: f32,
}

/// One furnished room, in metres: x and z run from 0 to the set's side, y from 0 to its
/// storey. The builder adds the shell. Furniture keeps clear of the walls: any of them may be
/// the window, and rays start in its plane.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoomKit {
    pub walls: [f32; 3],
    pub floor: [f32; 3],
    pub ceiling: [f32; 3],
    /// Drawn back at both ends of the window.
    pub curtains: Option<[f32; 3]>,
    pub materials: Vec<RoomMaterial>,
    pub furniture: Vec<RoomTri>,
    pub lamps: Vec<RoomLamp>,
}

/// The rooms of a facade: square in plan, `side` metres wide and deep.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoomSpec {
    pub side: f32,
    pub storey: f32,
    pub kits: Vec<RoomKit>,
}

/// One kit seen through one side.
#[derive(Clone, Debug)]
pub struct Room {
    /// Its furniture and curtains.
    pub bvh: TriBvh,
    /// Daylight and lamps at the corners of its walls, floor and ceiling.
    shell: Vec<[f32; 2]>,
    /// First of its materials in [`RoomSet::materials`].
    pub first_material: usize,
}

/// The built rooms: kit `k` through side `s` is `rooms[k * ROOM_SIDES + s]`.
#[derive(Clone, Debug)]
pub struct RoomSet {
    pub side: f32,
    pub storey: f32,
    pub rooms: Vec<Room>,
    pub materials: Vec<RoomMaterial>,
}

/// What a ray into a room meets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomHit {
    pub t: f32,
    pub albedo: [f32; 3],
    /// Shares of the sky's and of the lamps' light the surface returns.
    pub daylight: f32,
    pub lamps: f32,
}

impl RoomSet {
    pub fn build(spec: &RoomSpec) -> Result<Self, String> {
        if spec.kits.is_empty() { return Err("a room set needs at least one room".into()); }
        if !(spec.side > 0.5 && spec.storey > 0.5 && spec.side.is_finite() && spec.storey.is_finite()) {
            return Err("a room is at least half a metre wide and high".into());
        }
        let (mut rooms, mut materials) = (Vec::with_capacity(spec.kits.len() * ROOM_SIDES), Vec::new());
        for kit in &spec.kits {
            if kit.furniture.iter().any(|t| t.material as usize >= kit.materials.len()) {
                return Err("a room's triangle names a material it does not have".into());
            }
            // The pool's other jobs get their turn between two rooms.
            let _ = makepad_platform::thread::checkpoint_when_due();
            let first_material = materials.len();
            let baked = bake::bake(kit, spec.side, spec.storey);
            materials.extend(baked.materials);
            rooms.extend(baked.sides.into_iter().map(|(bvh, shell)| Room { bvh, shell, first_material }));
        }
        Ok(Self { side: spec.side, storey: spec.storey, rooms, materials })
    }

    pub fn kits(&self) -> usize { self.rooms.len() / ROOM_SIDES }

    pub fn triangles(&self) -> usize { self.rooms.iter().map(|r| r.bvh.tris.len()).sum() }

    fn size(&self) -> Vec3f { vec3f(self.side, self.storey, self.side) }

    /// What a ray from within a room, or from its window, ends on.
    pub fn trace(&self, room: usize, ro: Vec3f, rd: Vec3f) -> RoomHit {
        let room = &self.rooms[room];
        let exit = shell::exit(self.size(), ro, rd);
        let (t, material, daylight, lamps) = match room.bvh.trace(ro, rd, exit.t) {
            Some(hit) => {
                let tri = &room.bvh.tris[hit.tri as usize];
                let (daylight, lamps) = tri.light(hit.u, hit.v);
                (hit.t, tri.material as usize, daylight, lamps)
            }
            None => {
                let light = |k: usize| shell::around(&exit).iter().map(|&(corner, w)| room.shell[corner][k] * w).sum();
                (exit.t, shell::face_material(exit.face), light(0), light(1))
            }
        };
        let material = self.materials[room.first_material + material];
        RoomHit { t, albedo: material.albedo, daylight, lamps: lamps + material.glow }
    }

    /// The atlas the portal pass reads: a record per room (first node, nodes, first
    /// triangle, first material), the materials, then every room's shell light, nodes and
    /// triangles.
    pub fn atlas(&self) -> RoomAtlas {
        let nodes: usize = self.rooms.iter().map(|r| r.bvh.nodes.len()).sum();
        let material_base = self.rooms.len();
        let shell_base = material_base + self.materials.len();
        let node_base = shell_base + self.rooms.len() * shell::SHELL_TEXELS;
        let tri_base = node_base + nodes * 2;
        let count = tri_base + self.triangles() * makepad_ray_bvh::realtime::TRI_TEXELS;
        let height = count.div_ceil(ATLAS_WIDTH);
        let mut texels = Vec::with_capacity(height * ATLAS_WIDTH * 4);
        let (mut node, mut tri) = (0, 0);
        for room in &self.rooms {
            texels.extend([node as f32, room.bvh.nodes.len() as f32, tri as f32, room.first_material as f32]);
            node += room.bvh.nodes.len();
            tri += room.bvh.tris.len();
        }
        for m in &self.materials { texels.extend([m.albedo[0], m.albedo[1], m.albedo[2], m.glow]); }
        for room in &self.rooms { texels.extend(shell::texels(&room.shell)); }
        for room in &self.rooms { texels.extend(makepad_ray_bvh::node_texels(&room.bvh.nodes)); }
        for room in &self.rooms { texels.extend(room.bvh.tri_texels()); }
        texels.resize(height * ATLAS_WIDTH * 4, 0.0);
        RoomAtlas { texels, height, bases: [material_base, node_base, tri_base, shell_base].map(|b| b as f32), size: self.size() }
    }
}

/// [`RoomSet::atlas`]: RGBA32F texels, [`ATLAS_WIDTH`] a row.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomAtlas {
    texels: Vec<f32>,
    height: usize,
    /// First texel of the materials, the nodes, the triangles and the shells' light.
    bases: [f32; 4],
    size: Vec3f,
}

impl RoomAtlas {
    pub fn bytes(&self) -> usize { self.texels.len() * 4 }

    pub fn upload(self, cx: &mut Cx) -> RoomTexture {
        RoomTexture {
            bases: self.bases,
            size: self.size,
            texture: Texture::new_with_format(cx, TextureFormat::VecRGBAf32 {
                width: ATLAS_WIDTH, height: self.height, data: Some(self.texels), updated: TextureUpdated::Full,
            }),
        }
    }
}

/// An uploaded [`RoomAtlas`], shared by the materials that show its rooms.
#[derive(Clone)]
pub struct RoomTexture {
    texture: Texture,
    bases: [f32; 4],
    size: Vec3f,
}

impl RoomTexture {
    /// For a shader with `mod.draw.RoomAtlas`, whose `rooms_tex` is texture `slot`.
    pub fn bind(&self, cx: &Cx, vars: &mut DrawVars, slot: usize) {
        vars.set_uniform(cx, id!(u_bases), &self.bases);
        vars.set_uniform(cx, id!(u_size), &[self.size.x, self.size.y, self.size.z]);
        vars.set_texture(slot, &self.texture);
    }
}

/// A material's glass and the rooms behind it. The panes themselves are the material's
/// `params`: pane width, half a mullion's width, and the glass's sill and head within the
/// storey, in metres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Glazing {
    pub side: f32,
    pub storey: f32,
    /// How many kits the rooms are picked from; 0 shows plain dark rooms.
    pub kits: usize,
    pub seed: f32,
    /// What the glass lets through, per channel.
    pub tint: [f32; 3],
    /// Its reflectance seen square on.
    pub reflectance: f32,
    /// How much of the glass the dirt covers.
    pub grime: f32,
    /// The share of rooms with their lamps on after dark.
    pub lit: f32,
    /// The rooms' daylight against the sky's.
    pub daylight: f32,
    /// How far panes stand out of true, in radians.
    pub lean: f32,
    /// First picture layers of the rooms' light and of their depth.
    pub layers: [usize; 2],
}

impl Default for Glazing {
    fn default() -> Self {
        Self {
            side: 6.0, storey: 4.0, kits: 0, seed: 0.0, tint: [0.86, 0.9, 0.88], reflectance: 0.06, grime: 0.05,
            lit: 0.6, daylight: 0.8, lean: 0.005, layers: [0, 0],
        }
    }
}

impl Glazing {
    pub(crate) fn room(&self) -> [f32; 4] { [self.side, self.storey, self.kits as f32, self.seed] }
    pub(crate) fn glass(&self) -> [f32; 4] { [self.tint[0], self.tint[1], self.tint[2], self.reflectance] }
    pub(crate) fn wear(&self) -> [f32; 4] { [self.grime, self.lit, self.daylight, self.lean] }

    pub(crate) fn finite(&self) -> bool {
        self.room().into_iter().chain(self.glass()).chain(self.wear()).all(f32::is_finite) && self.side > 0.0 && self.storey > 0.0
    }
}
