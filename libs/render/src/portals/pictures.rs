//! The rooms as pictures, for where they are small or cannot be traced.
//!
//! Each room is seen square on through its window from a pinhole one room depth in front
//! of it: a point `t` of the depth in lands at `p / (1 + t)`, so every wall keeps one
//! vanishing point whatever the angle it is later looked at from. One picture holds the
//! light a surface returns, another its depth and how much of that light is the day's.

use super::*;
use super::bake::from_side;

/// Rooms along each side of a picture.
pub const ROOMS_ACROSS: usize = 3;
/// The brightest light a picture holds.
pub(super) const PICTURE_RANGE: f32 = 2.0;

/// RGBA8 rows, `size` pixels square, as many of each kind as the rooms need.
pub struct RoomPictures {
    pub size: usize,
    /// The square root of the returned light over [`PICTURE_RANGE`].
    pub light: Vec<Vec<u8>>,
    /// x: depth over the room's, y: the day's share of the light.
    pub depth: Vec<Vec<u8>>,
}

impl RoomSet {
    pub fn picture_layers(kits: usize) -> usize { (kits * ROOM_SIDES).div_ceil(ROOMS_ACROSS * ROOMS_ACROSS) }

    /// Every room's picture, `size` pixels to a side of the pictures they are laid out in.
    pub fn pictures(&self, size: usize) -> RoomPictures {
        let layers = Self::picture_layers(self.kits());
        let (mut light, mut depth) = (vec![vec![0u8; size * size * 4]; layers], vec![vec![0u8; size * size * 4]; layers]);
        let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        let tile = size as f32 / ROOMS_ACROSS as f32;
        for (layer, (light, depth)) in light.iter_mut().zip(&mut depth).enumerate() {
            for y in 0..size {
                let _ = makepad_platform::thread::checkpoint_when_due();
                for x in 0..size {
                    let (u, v) = ((x as f32 + 0.5) / tile, (y as f32 + 0.5) / tile);
                    let (column, row) = ((u as usize).min(ROOMS_ACROSS - 1), (v as usize).min(ROOMS_ACROSS - 1));
                    let room = (layer * ROOMS_ACROSS + row) * ROOMS_ACROSS + column;
                    // The set's last picture may have places to spare.
                    let room = room % self.rooms.len();
                    let q = [(u - column as f32) * 2.0 - 1.0, 1.0 - (v - row as f32) * 2.0];
                    let (t, returned, day) = self.seen(room, q);
                    let at = (y * size + x) * 4;
                    let rgb = returned.map(|c| byte((c / PICTURE_RANGE).sqrt()));
                    light[at..at + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
                    depth[at..at + 4].copy_from_slice(&[byte(t), byte(day), 0, 255]);
                }
            }
        }
        RoomPictures { size, light, depth }
    }

    /// Depth, light and the day's share of it at `q` (-1 to 1 across and up) of a room's
    /// picture.
    pub(super) fn seen(&self, room: usize, q: [f32; 2]) -> (f32, [f32; 3], f32) {
        let window = room % ROOM_SIDES;
        let point = |scale: f32, inward: f32| from_side(self.side, window,
            (q[0] * scale + 1.0) * 0.5 * self.side, (q[1] * scale + 1.0) * 0.5 * self.storey, inward);
        let from = point(1.0, 0.0);
        let hit = self.trace(room, from, point(2.0, self.side) - from);
        let total = hit.daylight + hit.lamps;
        (hit.t, hit.albedo.map(|a| a * total), hit.daylight / total.max(1e-6))
    }
}
