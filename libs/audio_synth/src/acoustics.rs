//! Room-box acoustics, solved on the control thread from the same boxes and
//! portals a scene authors for its rooms.
//!
//! - [`room_to_reverb`]: a room's reverb from its box: the Eyring RT60
//!   (`0.161·V / (−S·ln(1−α))`), a pre-delay from its narrow span, loop
//!   damping and wet level from its absorption, and a parallel-wall
//!   slap-back between hard facing walls.
//! - [`evaluate_listener_room`]: the listener's room, blended over
//!   [`DOORWAY_M`] toward the room (or the outdoors) behind a nearby open
//!   portal, so walking through a door crossfades the space.
//! - [`compute_early_taps`]: first-order image sources of the six walls;
//!   the four strongest become a voice's [`EarlyTaps`].
//! - [`propagate_source`]: the shortest way from a source in another room to
//!   the listener through the portals (Dijkstra over the rooms, on the stack
//!   up to [`MAX_STACK_ROOMS`]), as a virtual position along the last portal
//!   and an occlusion from bends and closed doors.
//!
//! What comes out is values for the bus's commands (`Room`, `Slapback`,
//! `VoiceEarlyTaps`, an emitter's position and occlusion, `Muffle`); none of
//! it runs on the audio thread.
#![forbid(unsafe_code)]

use crate::dsp::finite;
use crate::reverb::{RoomParams, RoomPreset};
pub use crate::reverb::SlapbackParams;
pub use crate::spatial::{EarlyTaps, EARLY_LEN, EARLY_TAPS};
use crate::spatial::{Listener3, V3, SPEED_OF_SOUND};

/// Rooms [`propagate_source`] solves in stack scratch; a larger world pays
/// one allocation per call (control thread only).
pub const MAX_STACK_ROOMS: usize = 64;
/// How far from a portal's opening its other side starts to blend in, m.
pub const DOORWAY_M: f32 = 1.5;
/// The latest early reflection, ms after the direct sound.
pub const MAX_EARLY_MS: f32 = 40.0;
/// Occlusion never closes completely: something always leaks through.
pub const MAX_OCCLUSION: f32 = 0.98;
/// How much a fully closed door passes: `1 − 0.85·closed` per door.
const DOOR_BLOCK: f32 = 0.85;
/// Transmission lost per radian of bend around portal edges.
const BEND_LOSS: f32 = 0.6;

/// An opening in a room's wall.
#[derive(Clone, Debug, PartialEq)]
pub struct AcousticPortal {
    /// Centre of the opening.
    pub pos: V3,
    /// Facing of the opening (either way through it).
    pub normal: V3,
    /// Width and height of the opening, m.
    pub size: [f32; 2],
    /// The room on the other side; `None` is the outdoors.
    pub to_room: Option<u16>,
    /// 0 open .. 1 shut (a door).
    pub closed: f32,
}

/// A room as an axis-aligned box.
#[derive(Clone, Debug, PartialEq)]
pub struct AcousticRoom {
    pub min: V3,
    pub max: V3,
    /// Average wall absorption, 0.02 (tiled pool) .. 0.95 (anechoic).
    pub absorption: f32,
    /// The slap-back gain, when the author sets it; otherwise derived from
    /// the absorption and the span.
    pub slapback: Option<f32>,
    /// A reverb the author chose instead of the derived one.
    pub reverb_override: Option<RoomParams>,
    pub portals: Vec<AcousticPortal>,
}

impl AcousticRoom {
    pub fn new(min: V3, max: V3, absorption: f32) -> Self {
        AcousticRoom { min, max, absorption, slapback: None, reverb_override: None, portals: Vec::new() }
    }

    /// Side lengths, each at least 0.1 m.
    pub fn size(&self) -> V3 {
        std::array::from_fn(|i| finite(self.max[i] - self.min[i], 0.0).abs().max(0.1))
    }

    pub fn volume(&self) -> f32 {
        let [x, y, z] = self.size();
        x * y * z
    }

    pub fn contains(&self, p: V3) -> bool {
        (0..3).all(|i| p[i] >= self.min[i].min(self.max[i]) && p[i] <= self.max[i].max(self.min[i]))
    }

    fn alpha(&self) -> f32 {
        finite(self.absorption, 0.3).clamp(0.02, 0.95)
    }
}

#[inline]
fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn dot(a: V3, b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross(a: V3, b: V3) -> V3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

#[inline]
fn length(a: V3) -> f32 {
    dot(a, a).sqrt()
}

fn normalize(a: V3) -> Option<V3> {
    let l = length(a);
    (l > 1.0e-6 && l.is_finite()).then(|| [a[0] / l, a[1] / l, a[2] / l])
}

/// The angle between two directions; exact for parallel ones, where `acos`
/// of a rounded dot product is not.
fn angle(a: V3, b: V3) -> f32 {
    length(cross(a, b)).atan2(dot(a, b))
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Eyring's reverberation time of a box of `size` (m) with average wall
/// absorption `absorption`, clamped to 0.18..6 s.
pub fn eyring_rt60(size: V3, absorption: f32) -> f32 {
    let [x, y, z] = size.map(|s| finite(s, 0.0).abs().max(0.1));
    let volume = x * y * z;
    let surface = 2.0 * (x * y + y * z + z * x);
    let alpha = finite(absorption, 0.3).clamp(0.02, 0.95);
    (0.161 * volume / (-surface * (1.0 - alpha).ln()).max(0.05)).clamp(0.18, 6.0)
}

/// The reverb and slap-back a room's box implies.
pub fn room_to_reverb(room: &AcousticRoom) -> (RoomParams, SlapbackParams) {
    let size = room.size();
    let alpha = room.alpha();
    let volume = room.volume();
    let hard = 1.0 - alpha;
    let narrow = size[0].min(size[2]);
    let mean_span = (size[0] + size[1] + size[2]) / 3.0;
    let damp_hz = (1800.0 + hard.powf(1.4) * 7200.0).clamp(1800.0, 9500.0);
    let derived = RoomParams {
        decay_s: eyring_rt60(size, alpha),
        damp_hz,
        predelay_ms: (narrow * 0.5 / SPEED_OF_SOUND * 1000.0).clamp(2.0, 65.0),
        // Hard walls return a strong early pattern spaced by the room's size.
        er_level: (0.2 + 0.55 * hard).clamp(0.2, 0.75),
        er_spacing_ms: (mean_span * 0.5 / SPEED_OF_SOUND * 1000.0).clamp(1.0, 30.0),
        wet: (0.14 + hard * 0.28 * (volume.cbrt() / 12.0).clamp(0.5, 1.3)).clamp(0.10, 0.48),
    };
    let reverb = room.reverb_override.unwrap_or(derived);
    // Facing walls the voice bounces between: the round trip from the middle.
    let in_span = (3.0..=32.0).contains(&narrow);
    let gain = match room.slapback {
        Some(gain) => finite(gain, 0.0).clamp(0.0, 0.6),
        None if alpha < 0.28 && in_span => ((0.28 - alpha) * 1.4).clamp(0.0, 0.42),
        None => 0.0,
    };
    let slapback = if gain > 0.0 {
        SlapbackParams { delay_ms: (narrow / SPEED_OF_SOUND * 1000.0).clamp(8.0, 95.0), gain, damp_hz }
    } else {
        SlapbackParams::OFF
    };
    (reverb, slapback)
}

/// The room a point is in: the smallest box holding it, `None` outdoors.
pub fn room_at(rooms: &[AcousticRoom], pos: V3) -> Option<u16> {
    rooms
        .iter()
        .enumerate()
        .take(u16::MAX as usize)
        .filter(|(_, r)| r.contains(pos))
        .min_by(|a, b| a.1.volume().total_cmp(&b.1.volume()).then(a.0.cmp(&b.0)))
        .map(|(i, _)| i as u16)
}

/// What the listener's space sounds like.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ListenerRoom {
    /// The room the listener stands in, `None` outdoors.
    pub room: Option<u16>,
    pub reverb: RoomParams,
    pub slapback: SlapbackParams,
    /// How much of the outdoors the listener hears: 1 outside, 0 inside,
    /// 0.5 in the plane of an open door to outside.
    pub outdoor: f32,
}

fn side(rooms: &[AcousticRoom], room: Option<u16>) -> (RoomParams, SlapbackParams, f32) {
    match room.and_then(|r| rooms.get(r as usize)) {
        Some(r) => {
            let (reverb, slap) = room_to_reverb(r);
            (reverb, slap, 0.0)
        }
        None => (RoomPreset::Outdoor.params(), SlapbackParams::OFF, 1.0),
    }
}

fn blend_room(a: RoomParams, b: RoomParams, t: f32) -> RoomParams {
    RoomParams {
        decay_s: lerp(a.decay_s, b.decay_s, t),
        damp_hz: lerp(a.damp_hz, b.damp_hz, t),
        predelay_ms: lerp(a.predelay_ms, b.predelay_ms, t),
        er_level: lerp(a.er_level, b.er_level, t),
        er_spacing_ms: lerp(a.er_spacing_ms, b.er_spacing_ms, t),
        wet: lerp(a.wet, b.wet, t),
    }
}

fn blend_slapback(a: SlapbackParams, b: SlapbackParams, t: f32) -> SlapbackParams {
    // A side without an echo fades the other's out at its own delay.
    let (delay_ms, damp_hz) = match (a.gain > 0.0, b.gain > 0.0) {
        (true, false) => (a.delay_ms, a.damp_hz),
        (false, true) => (b.delay_ms, b.damp_hz),
        _ => (lerp(a.delay_ms, b.delay_ms, t), lerp(a.damp_hz, b.damp_hz, t)),
    };
    SlapbackParams { delay_ms, gain: lerp(a.gain, b.gain, t), damp_hz }
}

/// A portal's plane: its normal, the width and height axes in it, and the
/// opening's half extents along them.
fn portal_frame(portal: &AcousticPortal) -> (V3, V3, V3, [f32; 2]) {
    let n = normalize(portal.normal).unwrap_or([0.0, 0.0, 1.0]);
    let up = if n[1].abs() > 0.9 { [0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0] };
    let u = normalize(cross(up, n)).unwrap_or([1.0, 0.0, 0.0]);
    let v = cross(n, u);
    (n, u, v, portal.size.map(|s| finite(s, 0.0).abs() * 0.5))
}

/// Distance from `p` to a portal's opening (a rectangle in its plane).
pub fn portal_distance(portal: &AcousticPortal, p: V3) -> f32 {
    let (n, u, v, half) = portal_frame(portal);
    let rel = sub(p, portal.pos);
    let du = (dot(rel, u).abs() - half[0]).max(0.0);
    let dv = (dot(rel, v).abs() - half[1]).max(0.0);
    let dn = dot(rel, n);
    (du * du + dv * dv + dn * dn).sqrt()
}

/// Where a path from `from` heading for `toward` passes a portal: the
/// straight line's crossing of its plane, held inside the opening.
fn crossing(portal: &AcousticPortal, from: V3, toward: V3) -> V3 {
    let (n, u, v, half) = portal_frame(portal);
    let line = sub(toward, from);
    let across = dot(line, n);
    let hit = if across.abs() > 1.0e-6 {
        let s = dot(sub(portal.pos, from), n) / across;
        [from[0] + line[0] * s, from[1] + line[1] * s, from[2] + line[2] * s]
    } else {
        from
    };
    let rel = sub(hit, portal.pos);
    let cu = finite(dot(rel, u), 0.0).clamp(-half[0], half[0]);
    let cv = finite(dot(rel, v), 0.0).clamp(-half[1], half[1]);
    std::array::from_fn(|i| portal.pos[i] + u[i] * cu + v[i] * cv)
}

/// The listener's space: the room they stand in, crossfaded toward what is
/// behind the nearest open portal within [`DOORWAY_M`] of its opening (half
/// way in the doorway's plane, so stepping through is continuous). A portal
/// counts from either side: the room's own, and any portal of another room
/// that leads into this one (or, outdoors, out of its room).
pub fn evaluate_listener_room(rooms: &[AcousticRoom], listener_pos: V3) -> ListenerRoom {
    let here = room_at(rooms, listener_pos);
    let mut best: Option<(f32, Option<u16>)> = None;
    for (index, room) in rooms.iter().enumerate().take(u16::MAX as usize) {
        let owner = Some(index as u16);
        for portal in &room.portals {
            let behind = if owner == here {
                portal.to_room
            } else if portal.to_room == here {
                owner
            } else {
                continue;
            };
            if behind == here {
                continue;
            }
            let open = 1.0 - finite(portal.closed, 0.0).clamp(0.0, 1.0);
            let t = smoothstep(DOORWAY_M, 0.0, portal_distance(portal, listener_pos)) * 0.5 * open;
            if t > best.map_or(0.0, |b| b.0) {
                best = Some((t, behind));
            }
        }
    }
    let (reverb, slapback, outdoor) = side(rooms, here);
    let Some((t, behind)) = best else {
        return ListenerRoom { room: here, reverb, slapback, outdoor };
    };
    let (other, other_slap, other_outdoor) = side(rooms, behind);
    ListenerRoom {
        room: here,
        reverb: blend_room(reverb, other, t),
        slapback: blend_slapback(slapback, other_slap, t),
        outdoor: lerp(outdoor, other_outdoor, t),
    }
}

/// The listener's room's first-order reflections of a source in the same
/// room, for a voice's `EarlyRefl` at the bus `rate`: each wall's image
/// source, its delay after the direct sound (at most [`MAX_EARLY_MS`] and
/// the reflection buffer), a gain from the wall's reflectivity
/// `sqrt(1 − α)` over its path, and an equal-power pan from its direction.
/// The four strongest, ordered by delay.
pub fn compute_early_taps(room: &AcousticRoom, listener: &Listener3, source_pos: V3, rate: f32) -> EarlyTaps {
    let rate = finite(rate, 48_000.0).clamp(8_000.0, 384_000.0);
    let alpha = room.alpha();
    let reflectivity = (1.0 - alpha).sqrt();
    let direct = length(sub(source_pos, listener.pos));
    let max_delay = (MAX_EARLY_MS * 0.001 * rate).min((EARLY_LEN - 2) as f32);
    let right = normalize(listener.right).unwrap_or([1.0, 0.0, 0.0]);
    // (gain, delay, left, right, wall)
    let mut images = [(0.0f32, 0.0f32, 0.0f32, 0.0f32, 0usize); 6];
    for (wall, image) in images.iter_mut().enumerate() {
        let axis = wall / 2;
        let plane = if wall % 2 == 0 { room.min[axis] } else { room.max[axis] };
        let mut pos = source_pos;
        pos[axis] = 2.0 * plane - source_pos[axis];
        let to_image = sub(pos, listener.pos);
        let path = length(to_image);
        let excess = (path - direct).max(0.001);
        let delay = (excess / SPEED_OF_SOUND * rate).clamp(1.0, max_delay);
        let gain = finite(reflectivity / (1.0 + 0.5 * path), 0.0);
        let pan = normalize(to_image).map_or(0.0, |d| dot(d, right).clamp(-1.0, 1.0));
        let a = (pan + 1.0) * core::f32::consts::FRAC_PI_4;
        *image = (gain, delay, gain * a.cos(), gain * a.sin(), wall);
    }
    // The strongest first (ties by wall, so the choice is deterministic),
    // then the kept four in arrival order.
    images.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.4.cmp(&b.4)));
    let kept = &mut images[..EARLY_TAPS];
    kept.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then(a.4.cmp(&b.4)));
    let mut taps = EarlyTaps {
        damp_hz: (2000.0 + (1.0 - alpha).powf(1.4) * 14_000.0).clamp(2000.0, 16_000.0),
        ..EarlyTaps::default()
    };
    for (tap, &(_, delay, l, r, _)) in taps.taps.iter_mut().zip(kept.iter()) {
        *tap = (delay.round() as u16, l, r);
    }
    taps
}

/// Dijkstra scratch per room (plus the outdoors as the last node).
#[derive(Clone, Copy)]
struct Hop {
    /// Path length from the source to `at`.
    dist: f32,
    /// Where the path enters this room: the source, or where it passes a
    /// portal's opening.
    at: V3,
    /// Direction of travel into `at`.
    dir: V3,
    /// Radians the path has turned so far.
    bend: f32,
    /// Share passed by the doors so far.
    pass: f32,
    reached: bool,
    done: bool,
}

const UNREACHED: Hop =
    Hop { dist: f32::INFINITY, at: [0.0; 3], dir: [0.0; 3], bend: 0.0, pass: 1.0, reached: false, done: false };

/// A sound from `source_pos` in `source_room` as the listener at
/// `listener_pos` in `listener_room` hears it (`None` = outdoors): along the
/// shortest chain of portals (each passed where the straight line toward
/// the listener crosses it, held inside its opening), it arrives from the
/// last portal's direction at the whole path's distance, occluded by the
/// bends it takes and the doors it passes (`0..=`[`MAX_OCCLUSION`]). The same room, or a
/// room index the world does not have, is the source as it is; no way
/// through is the source fully occluded.
pub fn propagate_source(
    rooms: &[AcousticRoom],
    listener_room: Option<u16>,
    listener_pos: V3,
    source_room: Option<u16>,
    source_pos: V3,
) -> (V3, f32) {
    let nodes = rooms.len() + 1;
    if nodes <= MAX_STACK_ROOMS + 1 {
        let mut hops = [UNREACHED; MAX_STACK_ROOMS + 1];
        solve(rooms, &mut hops[..nodes], listener_room, listener_pos, source_room, source_pos)
    } else {
        let mut hops = vec![UNREACHED; nodes];
        solve(rooms, &mut hops, listener_room, listener_pos, source_room, source_pos)
    }
}

fn solve(
    rooms: &[AcousticRoom],
    hops: &mut [Hop],
    listener_room: Option<u16>,
    listener_pos: V3,
    source_room: Option<u16>,
    source_pos: V3,
) -> (V3, f32) {
    let outdoor = rooms.len();
    let node = |room: Option<u16>| match room {
        None => Some(outdoor),
        Some(r) if (r as usize) < outdoor => Some(r as usize),
        Some(_) => None,
    };
    let (Some(src), Some(dst)) = (node(source_room), node(listener_room)) else { return (source_pos, 0.0) };
    if src == dst {
        return (source_pos, 0.0);
    }
    hops[src] = Hop { dist: 0.0, at: source_pos, reached: true, ..UNREACHED };
    loop {
        let mut next = None;
        let mut nearest = f32::INFINITY;
        for (i, hop) in hops.iter().enumerate() {
            if hop.reached && !hop.done && hop.dist < nearest {
                nearest = hop.dist;
                next = Some(i);
            }
        }
        let Some(u) = next else { break };
        hops[u].done = true;
        if u == dst {
            break;
        }
        let from = hops[u];
        for (owner, room) in rooms.iter().enumerate() {
            for portal in &room.portals {
                let other = if owner == u {
                    node(portal.to_room)
                } else if node(portal.to_room) == Some(u) {
                    Some(owner)
                } else {
                    continue;
                };
                let Some(v) = other else { continue };
                if v == u || hops[v].done {
                    continue;
                }
                let at = crossing(portal, from.at, listener_pos);
                let step = sub(at, from.at);
                let dist = from.dist + length(step);
                if !(dist < hops[v].dist) {
                    continue;
                }
                let dir = normalize(step).unwrap_or(from.dir);
                let turn = if u == src || from.dir == [0.0; 3] { 0.0 } else { angle(from.dir, dir) };
                let door = 1.0 - DOOR_BLOCK * finite(portal.closed, 0.0).clamp(0.0, 1.0);
                hops[v] = Hop {
                    dist,
                    at,
                    dir,
                    bend: from.bend + turn,
                    pass: from.pass * door,
                    reached: true,
                    done: false,
                };
            }
        }
    }
    let end = hops[dst];
    if !end.reached {
        return (source_pos, MAX_OCCLUSION);
    }
    let tail = sub(listener_pos, end.at);
    let total = end.dist + length(tail);
    let last_turn = match normalize(tail) {
        Some(out) if end.dir != [0.0; 3] => angle(end.dir, out),
        _ => 0.0,
    };
    let bend = end.bend + last_turn;
    let occlusion = finite(1.0 - end.pass / (1.0 + BEND_LOSS * bend), MAX_OCCLUSION).clamp(0.0, MAX_OCCLUSION);
    let toward = normalize(sub(end.at, listener_pos))
        .or_else(|| normalize(sub(source_pos, listener_pos)))
        .unwrap_or([0.0, 0.0, -1.0]);
    let virtual_pos = [
        listener_pos[0] + toward[0] * total,
        listener_pos[1] + toward[1] * total,
        listener_pos[2] + toward[2] * total,
    ];
    (virtual_pos, occlusion)
}

/// The bus muffle for a listener `depth_m` under water (0 above it).
pub fn underwater_muffle(depth_m: f32) -> f32 {
    let depth = finite(depth_m, 0.0);
    if depth > 0.0 {
        (0.5 + depth * 0.25).clamp(0.0, 0.92)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn portal(pos: V3, normal: V3, to_room: Option<u16>) -> AcousticPortal {
        AcousticPortal { pos, normal, size: [1.2, 2.2], to_room, closed: 0.0 }
    }

    /// Two 6 × 3 × 6 rooms side by side along x, a door between them in the
    /// shared wall at x = 6, and a door from the second to outside at x = 12.
    fn two_rooms(hard: f32, soft: f32) -> Vec<AcousticRoom> {
        let mut a = AcousticRoom::new([0.0, 0.0, 0.0], [6.0, 3.0, 6.0], hard);
        a.portals.push(portal([6.0, 1.1, 3.0], [1.0, 0.0, 0.0], Some(1)));
        let mut b = AcousticRoom::new([6.0, 0.0, 0.0], [12.0, 3.0, 6.0], soft);
        b.portals.push(portal([12.0, 1.1, 3.0], [1.0, 0.0, 0.0], None));
        vec![a, b]
    }

    #[test]
    fn eyring_rt60_grows_with_size_and_falls_with_absorption() {
        let mut last = 0.0;
        for i in 0..=40 {
            let side = 2.0 + i as f32;
            let rt = eyring_rt60([side, side * 0.5, side], 0.3);
            assert!(rt >= last && rt.is_finite(), "size {side}: {rt} after {last}");
            if side >= 6.0 && rt < 6.0 {
                assert!(rt > last, "strictly longer inside the clamps at {side}");
            }
            last = rt;
        }
        let mut last = f32::INFINITY;
        for i in 0..=93 {
            let alpha = 0.02 + i as f32 * 0.01;
            let rt = eyring_rt60([12.0, 5.0, 20.0], alpha);
            assert!(rt <= last, "alpha {alpha}: {rt} after {last}");
            if (0.05..0.5).contains(&alpha) {
                assert!(rt < last);
            }
            last = rt;
        }
        // Eyring sits below Sabine (0.161·V / (S·α)) for the same room.
        let (v, s, a) = (12.0 * 5.0 * 20.0, 2.0 * (60.0 + 100.0 + 240.0), 0.4);
        assert!(eyring_rt60([12.0, 5.0, 20.0], a) < 0.161 * v / (s * a));
        assert!(eyring_rt60([f32::NAN, 1.0, 1.0], f32::NAN).is_finite());
    }

    #[test]
    fn a_hard_room_rings_bright_and_slaps_a_soft_one_does_not() {
        let hard = AcousticRoom::new([0.0; 3], [8.0, 4.0, 10.0], 0.05);
        let soft = AcousticRoom::new([0.0; 3], [8.0, 4.0, 10.0], 0.6);
        let (hr, hs) = room_to_reverb(&hard);
        let (sr, ss) = room_to_reverb(&soft);
        assert!(hr.decay_s > sr.decay_s && hr.damp_hz > sr.damp_hz && hr.wet > sr.wet);
        assert!(hs.gain > 0.2, "tiles between walls 8 m apart slap: {hs:?}");
        assert!((hs.delay_ms - 8.0 / SPEED_OF_SOUND * 1000.0).abs() < 0.01);
        assert_eq!(ss.gain, 0.0);
        assert_eq!(hr.predelay_ms, (4.0 / SPEED_OF_SOUND * 1000.0).clamp(2.0, 65.0));
        // An author's slap-back wins, and an override replaces the derived reverb.
        let set = AcousticRoom { slapback: Some(0.3), reverb_override: Some(RoomPreset::Cave.params()), ..soft.clone() };
        let (r, s) = room_to_reverb(&set);
        assert_eq!(r, RoomPreset::Cave.params());
        assert_eq!(s.gain, 0.3);
        // A closet is too narrow for a distinct echo.
        assert_eq!(room_to_reverb(&AcousticRoom::new([0.0; 3], [2.0, 2.5, 2.0], 0.05)).1.gain, 0.0);
    }

    #[test]
    fn the_doorway_crossfade_is_continuous_and_reaches_both_rooms() {
        let rooms = two_rooms(0.05, 0.7);
        let (hard, _) = room_to_reverb(&rooms[0]);
        let (soft, _) = room_to_reverb(&rooms[1]);
        let span = hard.decay_s - soft.decay_s;
        assert!(span > 0.5);
        let mut last = evaluate_listener_room(&rooms, [1.0, 1.5, 3.0]);
        assert_eq!(last.room, Some(0));
        assert_eq!(last.reverb, hard, "deep in the room there is no blend");
        assert_eq!(last.outdoor, 0.0);
        let mut at_door = None;
        // Walk from the first room through both doors to the outside, 1 cm at a time.
        for step in 1..=1500 {
            let x = 1.0 + step as f32 * 0.01;
            let now = evaluate_listener_room(&rooms, [x, 1.5, 3.0]);
            let jump = (now.reverb.decay_s - last.reverb.decay_s).abs();
            assert!(jump < span * 0.02, "decay jumped {jump} at x = {x}");
            assert!((now.reverb.wet - last.reverb.wet).abs() < 0.01, "wet jumped at x = {x}");
            assert!((now.outdoor - last.outdoor).abs() < 0.02, "outdoor jumped at x = {x}");
            assert!((now.slapback.gain - last.slapback.gain).abs() < 0.01, "slap-back jumped at x = {x}");
            if (x - 6.0).abs() < 0.005 {
                at_door = Some(now);
            }
            last = now;
        }
        let door = at_door.unwrap();
        assert!((door.reverb.decay_s - (hard.decay_s + soft.decay_s) * 0.5).abs() < span * 0.02, "half way in the door's plane");
        assert_eq!(last.room, None);
        assert_eq!(last.outdoor, 1.0);
        assert_eq!(last.reverb, RoomPreset::Outdoor.params());
        let inner = evaluate_listener_room(&rooms, [9.0, 1.5, 3.0]);
        assert_eq!(inner.room, Some(1));
        let by_exit = evaluate_listener_room(&rooms, [11.5, 1.5, 3.0]);
        assert!(by_exit.outdoor > 0.2 && by_exit.outdoor < 0.5, "the outdoors rises toward an open door: {}", by_exit.outdoor);
        // A shut door blends nothing.
        let mut shut = rooms.clone();
        shut[0].portals[0].closed = 1.0;
        assert_eq!(evaluate_listener_room(&shut, [5.9, 1.5, 3.0]).reverb, hard);
        // Beside the opening, a metre along the wall, the blend is weaker.
        let beside = evaluate_listener_room(&rooms, [5.5, 1.5, 5.0]);
        let front = evaluate_listener_room(&rooms, [5.5, 1.5, 3.0]);
        assert!((beside.reverb.decay_s - hard.decay_s).abs() < (front.reverb.decay_s - hard.decay_s).abs());
    }

    #[test]
    fn early_taps_are_the_four_strongest_walls_in_arrival_order() {
        let room = AcousticRoom::new([0.0; 3], [10.0, 4.0, 16.0], 0.1);
        // Listener near the left (x = 0) wall, facing -z; source ahead.
        let listener = Listener3 { pos: [1.0, 1.7, 8.0], ..Listener3::default() };
        let taps = compute_early_taps(&room, &listener, [2.0, 1.7, 5.0], 48_000.0);
        let delays: Vec<u16> = taps.taps.iter().map(|t| t.0).collect();
        assert!(delays.windows(2).all(|w| w[0] <= w[1]), "{delays:?}");
        assert!(delays.iter().all(|&d| d >= 1 && d as f32 <= 0.040 * 48_000.0));
        // The near left wall's image arrives first and sits left.
        let (_, l, r) = taps.taps[0];
        assert!(l > r, "{:?}", taps.taps[0]);
        let direct = 10.0f32.sqrt();
        let left_image = ((1.0f32 + 2.0).powi(2) + 9.0).sqrt();
        let expected = ((left_image - direct) / SPEED_OF_SOUND * 48_000.0).round() as u16;
        assert_eq!(taps.taps[0].0, expected);
        // Gains fall with path length, so the far x = 10 wall is dropped for nearer ones.
        let gains: Vec<f32> = taps.taps.iter().map(|t| t.1.hypot(t.2)).collect();
        let far_right = ((2.0 * 10.0 - 2.0 - 1.0f32).powi(2) + 9.0).sqrt();
        let far_gain = 0.9f32.sqrt() / (1.0 + 0.5 * far_right);
        assert!(gains.iter().all(|&g| g > far_gain - 1.0e-6), "{gains:?} vs {far_gain}");
        // Equal-power pan keeps each tap's energy at its gain.
        for &(_, l, r) in &taps.taps {
            assert!(l >= 0.0 && r >= 0.0);
        }
        assert!(taps.damp_hz > 12_000.0);
        // A carpeted room reflects less and darker.
        let soft = compute_early_taps(&AcousticRoom::new([0.0; 3], [10.0, 4.0, 16.0], 0.8), &listener, [2.0, 1.7, 5.0], 48_000.0);
        assert!(soft.taps[0].1 < taps.taps[0].1 && soft.damp_hz < taps.damp_hz);
        // Huge rooms clamp to the reflection window.
        let hall = AcousticRoom::new([-200.0, -200.0, -200.0], [200.0, 200.0, 200.0], 0.1);
        let far = compute_early_taps(&hall, &listener, [2.0, 1.7, 5.0], 48_000.0);
        assert!(far.taps.iter().all(|t| t.0 as f32 <= 0.040 * 48_000.0 + 0.5));
        let rate96 = compute_early_taps(&hall, &listener, [2.0, 1.7, 5.0], 96_000.0);
        assert!(rate96.taps.iter().all(|t| (t.0 as usize) < EARLY_LEN - 1));
    }

    #[test]
    fn a_source_next_door_comes_through_the_door() {
        let rooms = two_rooms(0.3, 0.3);
        let listener = [9.0, 1.7, 3.0];
        let source = [2.0, 1.7, 3.0];
        let (pos, occlusion) = propagate_source(&rooms, Some(1), listener, Some(0), source);
        // Straight through an open door: no bend, no occlusion, from the
        // door's direction at the path's length.
        assert!(occlusion < 1.0e-3, "{occlusion}");
        assert!(length(sub(pos, source)) < 1.0e-3, "{pos:?}");
        assert_eq!(propagate_source(&rooms, Some(1), listener, Some(1), source), (source, 0.0));
        let (_, outside) = propagate_source(&rooms, Some(0), [3.0, 1.7, 3.0], None, [20.0, 1.7, 3.0]);
        assert!(outside < 1.0e-3, "a straight line through two open doors: {outside}");
        // No way through: fully occluded where it is; an unknown room is left alone.
        let mut sealed = rooms.clone();
        sealed[0].portals.clear();
        assert_eq!(propagate_source(&sealed, Some(1), listener, Some(0), source), (source, MAX_OCCLUSION));
        assert_eq!(propagate_source(&rooms, Some(1), listener, Some(9), source), (source, 0.0));
    }

    #[test]
    fn a_source_round_two_corners_is_heard_from_the_last_door_and_occluded() {
        // An L: room 0 opens east into room 1 near its south end, room 1
        // opens north into room 2 near its east end.
        let mut a = AcousticRoom::new([0.0, 0.0, 0.0], [6.0, 3.0, 6.0], 0.3);
        a.portals.push(portal([6.0, 1.1, 1.0], [1.0, 0.0, 0.0], Some(1)));
        let mut b = AcousticRoom::new([6.0, 0.0, 0.0], [12.0, 3.0, 6.0], 0.3);
        b.portals.push(portal([11.0, 1.1, 6.0], [0.0, 0.0, 1.0], Some(2)));
        let c = AcousticRoom::new([6.0, 0.0, 6.0], [12.0, 3.0, 12.0], 0.3);
        let rooms = vec![a, b, c];
        let listener = [7.0, 1.7, 11.0];
        let source = [1.0, 1.7, 1.0];
        assert_eq!(room_at(&rooms, listener), Some(2));
        let (pos, occlusion) = propagate_source(&rooms, Some(2), listener, Some(0), source);
        // The path passes the first door at its north edge and the second
        // at its west edge, the nearest the openings allow to a straight line.
        let (first, second) = ([6.0, 1.7, 1.6], [10.4, 1.7, 6.0]);
        let path = length(sub(first, source)) + length(sub(second, first)) + length(sub(listener, second));
        assert!((length(sub(pos, listener)) - path).abs() < 1.0e-3, "{pos:?}");
        assert!(path > length(sub(source, listener)));
        let toward_door = normalize(sub(second, listener)).unwrap();
        assert!(dot(toward_door, normalize(sub(pos, listener)).unwrap()) > 0.9999, "heard from the last door");
        assert!(occlusion > 0.3 && occlusion < 0.8, "two bends: {occlusion}");
        // A shut door between them muffles much more.
        let mut shut = rooms.clone();
        shut[1].portals[0].closed = 1.0;
        let (_, closed) = propagate_source(&shut, Some(2), listener, Some(0), source);
        assert!(closed > occlusion + 0.3 && closed <= MAX_OCCLUSION, "{closed} vs {occlusion}");
        // The portal counts from either side: the listener in the first room hears the same path back.
        let (_, back) = propagate_source(&rooms, Some(0), source, Some(2), listener);
        assert!(back > 0.3 && back < 0.8, "{back}");
    }

    #[test]
    fn propagation_beyond_the_stack_scratch_still_finds_its_way() {
        // A corridor of 80 rooms, 3 m each, doors in line along x.
        let rooms: Vec<AcousticRoom> = (0..80)
            .map(|i| {
                let x = i as f32 * 3.0;
                let mut r = AcousticRoom::new([x, 0.0, 0.0], [x + 3.0, 3.0, 3.0], 0.3);
                if i + 1 < 80 {
                    r.portals.push(portal([x + 3.0, 1.5, 1.5], [1.0, 0.0, 0.0], Some(i as u16 + 1)));
                }
                r
            })
            .collect();
        let (pos, occlusion) = propagate_source(&rooms, Some(79), [238.5, 1.5, 1.5], Some(0), [1.5, 1.5, 1.5]);
        assert!(occlusion < 1.0e-3);
        assert!((pos[0] - 1.5).abs() < 1.0e-2, "{pos:?}");
        assert_eq!(room_at(&rooms, [100.0, 1.0, 1.0]), Some(33));
    }

    #[test]
    fn underwater_muffle_deepens_with_depth() {
        assert_eq!(underwater_muffle(0.0), 0.0);
        assert_eq!(underwater_muffle(f32::NAN), 0.0);
        assert!((underwater_muffle(0.4) - 0.6).abs() < 1.0e-6);
        assert_eq!(underwater_muffle(10.0), 0.92);
    }
}
