use super::*;
use super::bake::{form_factor, from_side};

/// A box from `lo` to `hi`.
fn block(lo: Vec3f, hi: Vec3f, material: u32) -> Vec<RoomTri> {
    let mut out = Vec::new();
    for axis in 0..3 {
        for up in [false, true] {
            let at = |u: bool, v: bool| {
                let pick = |k: usize, lo: f32, hi: f32| match (k + 3 - axis) % 3 {
                    0 => if up { hi } else { lo },
                    1 => if u { hi } else { lo },
                    _ => if v { hi } else { lo },
                };
                vec3f(pick(0, lo.x, hi.x), pick(1, lo.y, hi.y), pick(2, lo.z, hi.z))
            };
            let sign = if up { 1.0 } else { -1.0 };
            let normal = vec3f(if axis == 0 { sign } else { 0.0 }, if axis == 1 { sign } else { 0.0 }, if axis == 2 { sign } else { 0.0 });
            let (a, b, c, d) = (at(false, false), at(true, false), at(true, true), at(false, true));
            out.push(RoomTri { corners: [a, b, c], normal, material, wall: None });
            out.push(RoomTri { corners: [a, c, d], normal, material, wall: None });
        }
    }
    out
}

pub(crate) fn spec() -> RoomSpec {
    let kit = |x: f32| RoomKit {
        walls: [0.6, 0.55, 0.5], floor: [0.3, 0.2, 0.1], ceiling: [0.8; 3], curtains: Some([0.5, 0.2, 0.2]),
        materials: vec![RoomMaterial { albedo: [0.1, 0.4, 0.2], glow: 0.0 }, RoomMaterial { albedo: [0.9, 0.8, 0.6], glow: 2.0 }],
        furniture: [
            block(vec3f(x, 0.0, 2.0), vec3f(x + 2.0, 0.75, 3.0), 0),
            block(vec3f(x + 0.9, 0.75, 2.4), vec3f(x + 1.1, 1.1, 2.6), 1),
        ].concat(),
        lamps: vec![RoomLamp { at: vec3f(x + 1.0, 1.3, 2.5), power: 1.0 }],
    };
    RoomSpec { side: 6.0, storey: 4.0, kits: vec![kit(1.0), kit(3.0), kit(0.4)] }
}

fn rays(set: &RoomSet, side: usize, mut each: impl FnMut(Vec3f, Vec3f)) {
    for i in 0..11 {
        for j in 0..7 {
            let from = from_side(set.side, side, (i as f32 + 0.5) / 11.0 * set.side, (j as f32 + 0.5) / 7.0 * set.storey, 0.0);
            for (a, u) in [(0.0, 0.0), (0.9, -0.2), (-1.7, 0.6), (4.0, 0.1), (0.2, -3.0)] {
                each(from, (from_side(set.side, side, a, u, 1.0) - from_side(set.side, side, 0.0, 0.0, 0.0)).normalize());
            }
        }
    }
}

/// Whatever pane a ray enters through, it ends on the room: no gap, no early stop.
#[test]
fn every_ray_into_a_room_ends_on_it() {
    let set = RoomSet::build(&spec()).unwrap();
    assert_eq!((set.kits(), set.rooms.len()), (3, 12));
    for room in 0..set.rooms.len() {
        rays(&set, room % ROOM_SIDES, |ro, rd| {
            let hit = set.trace(room, ro, rd);
            let at = ro + rd * hit.t;
            for (v, extent) in [(at.x, set.side), (at.y, set.storey), (at.z, set.side)] { assert!(v > -1e-3 && v < extent + 1e-3, "{at:?}"); }
            assert!(hit.daylight.is_finite() && hit.lamps.is_finite() && hit.daylight >= 0.0 && hit.lamps >= 0.0);
        });
    }
}

#[test]
fn the_window_lights_a_room_by_its_solid_angle() {
    // A square facing a parallel square of the same size, one side away, seen from its middle: 0.2395.
    let quad = |z: f32| [vec3f(-0.5, -0.5, z), vec3f(0.5, -0.5, z), vec3f(0.5, 0.5, z), vec3f(-0.5, 0.5, z)];
    let centre = form_factor(Vec3f::default(), vec3f(0.0, 0.0, 1.0), quad(1.0));
    assert!((centre - 0.2395).abs() < 0.001, "{centre}");
    // Half of a plane that starts at the horizon, and nothing from behind.
    let wide = [vec3f(-1e4, 0.0, 1.0), vec3f(1e4, 0.0, 1.0), vec3f(1e4, 1e4, 1.0), vec3f(-1e4, 1e4, 1.0)];
    assert!((form_factor(Vec3f::default(), vec3f(0.0, 0.0, 1.0), wide) - 0.5).abs() < 1e-3);
    assert_eq!(form_factor(Vec3f::default(), vec3f(0.0, 0.0, -1.0), quad(1.0)), 0.0);

    // What hangs on the window's wall is not there; seen through another side it is.
    let mut hung = spec();
    let picture = block(vec3f(5.0, 1.0, 5.95), vec3f(5.6, 1.6, 6.0), 0).into_iter().map(|t| RoomTri { wall: Some(1), ..t });
    hung.kits[0].furniture.extend(picture);
    let hung = RoomSet::build(&hung).unwrap();
    assert!(hung.trace(1, vec3f(5.3, 1.3, 6.0), vec3f(0.0, 0.0, -1.0)).t > 1.0);
    assert!(hung.trace(3, vec3f(5.3, 1.3, 5.5), vec3f(0.0, 0.0, 1.0)).t < 0.46);

    // The floor by the window is brighter than the floor at the back, the lamp's table lit by the lamp.
    let set = RoomSet::build(&spec()).unwrap();
    // At corners of the floor's grid, where its light is baked and not blended.
    let floor = |inward: f32| set.trace(1, from_side(6.0, 1, 5.0, 1.0, inward), vec3f(0.0, -1.0, 0.0));
    assert!(floor(1.0).daylight > 2.0 * floor(5.0).daylight, "{:?} {:?}", floor(1.0), floor(5.0));
    let table = set.trace(1, vec3f(1.6, 1.5, 2.2), vec3f(0.0, -1.0, 0.0));
    assert!((table.t - 0.75).abs() < 1e-4 && table.lamps > 4.0 * floor(5.0).lamps, "{table:?}");
}

/// The atlas a shader reads holds the set, texel for texel.
#[test]
fn the_atlas_and_the_pictures_hold_the_traced_rooms() {
    let set = RoomSet::build(&spec()).unwrap();
    let atlas = set.atlas();
    let texel = |i: usize| <[f32; 4]>::try_from(&atlas.texels[i * 4..i * 4 + 4]).unwrap();
    let [materials, nodes, tris, shells] = atlas.bases.map(|b| b as usize);
    for (r, room) in set.rooms.iter().enumerate() {
        let [node, count, tri, material] = texel(r).map(|v| v as usize);
        assert_eq!((count, material), (room.bvh.nodes.len(), room.first_material));
        assert_eq!(texel(materials + material)[..3], set.materials[room.first_material].albedo);
        let first = &room.bvh.tris[0];
        assert_eq!(texel(tris + tri * 4), [first.tri.v0.x, first.tri.v0.y, first.tri.v0.z, first.daylight[0]]);
        // The ceiling's second row of corners, its third cell.
        let at = shell::corner(3, 2, 1);
        let (a, b) = (room.shell[at], room.shell[at + 1]);
        assert_eq!(texel(shells + r * shell::SHELL_TEXELS + (3 * 7 + 1) * 6 + 2), [a[0], a[1], b[0], b[1]]);
        assert_eq!(texel(nodes + node * 2)[..], makepad_ray_bvh::node_texels(&room.bvh.nodes[..1])[..4]);
    }
    assert_eq!(atlas.bytes(), atlas.height * ATLAS_WIDTH * 16);

    let size = 48;
    let pictures = set.pictures(size);
    assert_eq!((pictures.light.len(), pictures.depth.len()), (RoomSet::picture_layers(3), 2));
    // Room 4: the first layer's middle tile. Its middle pixel looks straight in.
    let at = (24 * size + 24) * 4;
    let (t, light, day) = set.seen(4, [2.0 * 0.5 / 16.0, -2.0 * 0.5 / 16.0]);
    let read = pictures.light[0][at] as f32 / 255.0;
    assert!((pictures.depth[0][at] as f32 / 255.0 - t).abs() < 0.03, "{t}");
    assert!((read * read * 2.0 - light[0]).abs() < 0.03 && (pictures.depth[0][at + 1] as f32 / 255.0 - day).abs() < 0.03, "{light:?} {day}");
}

#[test]
fn a_room_set_refuses_what_it_cannot_build() {
    assert!(RoomSet::build(&RoomSpec { kits: Vec::new(), ..spec() }).is_err());
    assert!(RoomSet::build(&RoomSpec { side: f32::NAN, ..spec() }).is_err());
    let mut bad = spec();
    bad.kits[0].furniture[0].material = 9;
    assert!(RoomSet::build(&bad).is_err());
}

#[test]
fn the_portal_passes_compile_on_every_backend() {
    crate::custom_material::tests::with_vm(|vm| {
        for (name, id) in [("room trace", shader::DrawPortalTrace::script_type_id_static()), ("room apply", shader::DrawPortalApply::script_type_id_static())] {
            let program = vm.heap().type_default_for_id(id).unwrap();
            crate::shaders::check_scene_backends(vm, program, name);
        }
        assert!(vm.take_errors().is_empty());
    });
}
