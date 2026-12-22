//! Local reflection probes: one box-projected GGX probe per room, packed into
//! the IBL lane texture (render-material `pack_local_probes`) so the lane's
//! reflection reads the room around a surface and not only the global map.
//!
//! This file is the device-free half: where the probes go, which of them a
//! view reads, what each holds and how it packs. `renderer/ibl.rs` runs it
//! per frame and binds the result.
//!
//! - Placement: a room has one probe at its anchor. A room longer than
//!   [`SEGMENT_LENGTH`] along x or z has one per segment, each boxed over its
//!   own segment widened by [`SEGMENT_OVERLAP`] where it meets a neighbour, so
//!   the lane cross-fades between them. At most [`MAX_LOCAL_PROBES`] probes
//!   exist at once: when the rooms want more, the ones nearest the eye win.
//! - Content: a probe holds the bound environment prefiltered
//!   ([`makepad_render_material::ibl::prefilter_octahedral_probe`]), filled
//!   by a background job once per environment; a capture of the room itself
//!   replaces a probe's `Arc<OctProbe>` through [`ReflectionProbes::set_probe`].
//! - A view reads at most four probes ([`select_active_probes`]).
#![forbid(unsafe_code)]

use crate::makepad_math::*;
use makepad_render_material::ibl::{pack_local_probes, IblTexture, LocalProbeRecord, OctProbe, LOCAL_PROBE_SLOT_H, MAX_LOCAL_PROBES};
use makepad_scene::{room_at, IblSource, RoomBox};
use std::sync::Arc;

/// The longest span of one probe along x or z, metres.
pub const SEGMENT_LENGTH: f32 = 16.0;
/// How far a segment's box reaches past its seam into the neighbour, metres.
pub const SEGMENT_OVERLAP: f32 = 1.0;
/// Weights fall to zero this far inside a probe's box faces, metres.
pub const BLEND_MARGIN: f32 = 0.5;
pub const SEGMENT_BLEND_MARGIN: f32 = 1.0;
/// Rows a band of local probe slots adds under the atlas.
pub const LOCAL_SLOT_ROWS: usize = LOCAL_PROBE_SLOT_H;
/// Probes one view reads (the lane's `ibl_active_probes`).
pub const ACTIVE_PROBES: usize = 4;

/// One probe's place: where it captures from and the box its reflections
/// project onto and its weight fades inside.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProbePlacement {
    /// Index into the rooms.
    pub room: usize,
    /// Position of the segment in its room (x-major), 0 for a whole room.
    pub segment: usize,
    pub pos: Vec3f,
    pub box_min: Vec3f,
    pub box_max: Vec3f,
    pub blend_margin: f32,
}

impl ProbePlacement {
    pub fn record(&self) -> LocalProbeRecord {
        LocalProbeRecord {
            pos: [self.pos.x, self.pos.y, self.pos.z],
            blend_margin: self.blend_margin,
            box_min: [self.box_min.x, self.box_min.y, self.box_min.z],
            flags: 0.0,
            box_max: [self.box_max.x, self.box_max.y, self.box_max.z],
            gain: 1.0,
        }
    }

    /// How far `p` is from the box: 0 inside it.
    pub fn distance_to(&self, p: Vec3f) -> f32 {
        let d = |v: f32, lo: f32, hi: f32| (lo - v).max(v - hi).max(0.0);
        vec3f(d(p.x, self.box_min.x, self.box_max.x), d(p.y, self.box_min.y, self.box_max.y), d(p.z, self.box_min.z, self.box_max.z)).length()
    }

    fn volume(&self) -> f32 {
        let s = self.box_max - self.box_min;
        s.x * s.y * s.z
    }
}

fn segments(lo: f32, hi: f32) -> usize {
    (((hi - lo) / SEGMENT_LENGTH).ceil() as usize).max(1)
}

/// Room `index`'s probes: one, or a grid of segments along x and z when it is
/// longer than [`SEGMENT_LENGTH`] that way.
pub fn room_probes(index: usize, room: &RoomBox) -> Vec<ProbePlacement> {
    let anchor = room.probe_anchor();
    let (nx, nz) = (segments(room.min.x, room.max.x), segments(room.min.z, room.max.z));
    let split = nx * nz > 1;
    let mut out = Vec::with_capacity(nx * nz);
    // The box edge of segment `i` of `n` on one axis, widened into its neighbours.
    let span = |lo: f32, hi: f32, n: usize, i: usize| {
        let step = (hi - lo) / n as f32;
        let (a, b) = (lo + step * i as f32, lo + step * (i + 1) as f32);
        (if i == 0 { lo } else { (a - SEGMENT_OVERLAP).max(lo) }, if i + 1 == n { hi } else { (b + SEGMENT_OVERLAP).min(hi) }, (a + b) * 0.5)
    };
    for ix in 0..nx {
        for iz in 0..nz {
            let (x0, x1, cx) = span(room.min.x, room.max.x, nx, ix);
            let (z0, z1, cz) = span(room.min.z, room.max.z, nz, iz);
            let pos = vec3f(if nx > 1 { cx } else { anchor.x }, anchor.y, if nz > 1 { cz } else { anchor.z });
            out.push(ProbePlacement {
                room: index,
                segment: ix * nz + iz,
                pos,
                box_min: vec3f(x0, room.min.y, z0),
                box_max: vec3f(x1, room.max.y, z1),
                blend_margin: if split { SEGMENT_BLEND_MARGIN } else { BLEND_MARGIN },
            });
        }
    }
    out
}

/// The probes of `rooms`, at most `max` (and [`MAX_LOCAL_PROBES`]), in room
/// order. Over the cap, the probes whose boxes lie nearest `eye` stay (the
/// smaller box first on a tie, so a closet beats the hall around it).
pub fn place_reflection_probes(rooms: &[RoomBox], max: usize, eye: Vec3f) -> Vec<ProbePlacement> {
    let max = max.min(MAX_LOCAL_PROBES);
    let mut all: Vec<ProbePlacement> = rooms.iter().enumerate().filter(|(_, r)| r.validate(0, 1).is_ok()).flat_map(|(i, r)| room_probes(i, r)).collect();
    if all.len() > max {
        all.sort_by(|a, b| a.distance_to(eye).total_cmp(&b.distance_to(eye)).then(a.volume().total_cmp(&b.volume())).then((a.room, a.segment).cmp(&(b.room, b.segment))));
        all.truncate(max);
        all.sort_by_key(|p| (p.room, p.segment));
    }
    all
}

/// The up to four probes a view from `eye` reads: those whose boxes hold it,
/// then the nearest, the smaller box first on a tie. Indices into
/// `placements` as floats (the lane's `ibl_active_probes`), -1 for none.
pub fn select_active_probes(placements: &[ProbePlacement], eye: Vec3f) -> [f32; ACTIVE_PROBES] {
    let mut order: Vec<usize> = (0..placements.len()).collect();
    order.sort_by(|&a, &b| {
        let (a, b) = (&placements[a], &placements[b]);
        a.distance_to(eye).total_cmp(&b.distance_to(eye)).then(a.volume().total_cmp(&b.volume()))
    });
    let mut active = [-1.0; ACTIVE_PROBES];
    for (slot, index) in active.iter_mut().zip(order) {
        *slot = index as f32;
    }
    active
}

/// What a probe's content was made from: the bound preparation, so a new map,
/// intensity, rotation or preparation fills again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FillKey {
    pub source: IblSource,
    pub intensity: u32,
    pub rotation: u32,
    pub generation: u64,
}

/// The renderer's reflection probes: placements, contents and what the lane
/// texture holds.
#[derive(Default)]
pub struct ReflectionProbes {
    enabled: bool,
    rooms_rev: Option<u64>,
    eye_room: Option<usize>,
    placements: Vec<ProbePlacement>,
    probes: Vec<Option<Arc<OctProbe>>>,
    fill: Option<(FillKey, Arc<OctProbe>)>,
    /// The probes the lane texture holds, in pack order.
    packed: Vec<ProbePlacement>,
    /// The placement and content revision the lane texture was packed for.
    packed_rev: Option<u64>,
    revision: u64,
    active: [f32; ACTIVE_PROBES],
    /// The scene seen from the places the host declared (scene_captures.rs).
    pub(crate) captures: crate::scene_captures::SceneCaptures,
}

impl ReflectionProbes {
    pub fn new() -> Self {
        Self { active: [-1.0; ACTIVE_PROBES], ..Default::default() }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, on: bool) {
        if self.enabled == on {
            return;
        }
        self.enabled = on;
        self.revision += 1;
        if !on {
            self.rooms_rev = None;
            self.placements.clear();
            self.probes.clear();
            self.eye_room = None;
        }
    }

    pub fn placements(&self) -> &[ProbePlacement] {
        &self.placements
    }

    /// Place the rooms' probes again when the rooms changed, or, over the
    /// cap, when the eye moved to another room. Content a placement shares
    /// with the last one (the fill) carries over. True when the set changed.
    pub fn sync_placement(&mut self, rooms: &[RoomBox], rooms_rev: u64, eye: Vec3f) -> bool {
        if !self.enabled {
            return false;
        }
        let eye_room = room_at(rooms, eye);
        let over_cap = self.placements.len() >= MAX_LOCAL_PROBES;
        if self.rooms_rev == Some(rooms_rev) && (!over_cap || self.eye_room == eye_room) {
            return false;
        }
        self.rooms_rev = Some(rooms_rev);
        self.eye_room = eye_room;
        let placements = place_reflection_probes(rooms, MAX_LOCAL_PROBES, eye);
        if placements == self.placements {
            return false;
        }
        self.probes = placements.iter().map(|_| self.fill.as_ref().map(|(_, p)| p.clone())).collect();
        self.placements = placements;
        self.revision += 1;
        true
    }

    /// The key of the fill the probes hold, if any.
    pub fn fill_key(&self) -> Option<FillKey> {
        self.fill.as_ref().map(|(k, _)| *k)
    }

    /// Fill every probe with `probe`, made for `key`.
    pub fn set_fill(&mut self, key: FillKey, probe: Arc<OctProbe>) {
        self.probes.iter_mut().for_each(|p| *p = Some(probe.clone()));
        self.fill = Some((key, probe));
        self.revision += 1;
    }

    /// Replace one probe's content (a capture of its own room).
    pub fn set_probe(&mut self, index: usize, probe: Arc<OctProbe>) {
        if let Some(slot) = self.probes.get_mut(index) {
            *slot = Some(probe);
            self.revision += 1;
        }
    }

    /// Whether the fill still needs making: probes exist and the fill is not `key`'s.
    pub fn wants_fill(&self, key: FillKey) -> bool {
        !self.placements.is_empty() && self.fill_key() != Some(key)
    }

    /// Captured over total, `None` while off or without rooms.
    pub fn progress(&self) -> Option<f32> {
        (self.enabled && !self.placements.is_empty()).then(|| self.probes.iter().flatten().count() as f32 / self.placements.len() as f32)
    }

    /// Whether the lane texture lacks what this state holds: probes captured
    /// since it was packed, or probes packed that are gone. False when there
    /// is nothing to put in it and nothing to take out.
    pub fn needs_pack(&self) -> bool {
        let want = self.probes.iter().flatten().count() > 0;
        self.packed_rev != Some(self.revision) && (want || !self.packed.is_empty())
    }

    /// Pack the captured probes into `ibl` (replacing any packed before) and
    /// return how many.
    pub fn pack(&mut self, ibl: &mut IblTexture) -> usize {
        let owned: Vec<(ProbePlacement, Arc<OctProbe>)> =
            self.placements.iter().zip(&self.probes).filter_map(|(p, c)| c.as_ref().map(|c| (*p, c.clone()))).collect();
        let records: Vec<(LocalProbeRecord, &OctProbe)> = owned.iter().map(|(p, c)| (p.record(), &**c)).collect();
        let n = pack_local_probes(ibl, &records);
        self.packed = owned.iter().take(n).map(|(p, _)| *p).collect();
        self.packed_rev = Some(self.revision);
        n
    }

    /// The lane texture was replaced by one with no probes in it.
    pub fn texture_replaced(&mut self) {
        self.packed.clear();
        self.packed_rev = None;
        self.active = [-1.0; ACTIVE_PROBES];
    }

    /// Choose this frame's `ibl_active_probes` for `eye` from what is packed.
    pub fn update_active(&mut self, eye: Vec3f) -> [f32; ACTIVE_PROBES] {
        self.active = if self.enabled && !self.packed.is_empty() { select_active_probes(&self.packed, eye) } else { [-1.0; ACTIVE_PROBES] };
        self.active
    }

    pub fn active(&self) -> [f32; ACTIVE_PROBES] {
        self.active
    }

    #[cfg(test)]
    pub fn packed_len(&self) -> usize {
        self.packed.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_render_material::ibl::{
        local_probe_lookup, pack_ibl, prefilter, sh9, EnvMap, LOCAL_PROBE_META_TEXEL, LOCAL_PROBE_SLOT_H, LOCAL_PROBE_SLOT_W,
    };

    fn room(name: &str, x0: f32, x1: f32, z1: f32) -> RoomBox {
        RoomBox::new(name, vec3f(x0, 0.0, 0.0), vec3f(x1, 4.0, z1))
    }

    fn texel(ibl: &IblTexture, x: usize) -> [f32; 4] {
        ibl.data[x * 4..x * 4 + 4].try_into().unwrap()
    }

    fn slot() -> Arc<OctProbe> {
        Arc::new(OctProbe { data: vec![[0.5, 0.25, 0.125, 1.0]; LOCAL_PROBE_SLOT_W * LOCAL_PROBE_SLOT_H] })
    }

    fn key(generation: u64) -> FillKey {
        FillKey { source: IblSource::Procedural(0), intensity: 1.0f32.to_bits(), rotation: 0, generation }
    }

    #[test]
    fn a_room_gets_one_probe_at_its_anchor_and_a_long_hall_one_per_segment() {
        let small = room("a", 0.0, 8.0, 6.0);
        let probes = room_probes(0, &small);
        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].pos, small.probe_anchor());
        assert_eq!((probes[0].box_min, probes[0].box_max), (small.min, small.max));
        let exact = room("b", 0.0, 16.0, 6.0);
        assert_eq!(room_probes(0, &exact).len(), 1, "16 m is still one probe");

        let hall = room("hall", 0.0, 40.0, 10.0);
        let probes = room_probes(3, &hall);
        assert_eq!(probes.len(), 3);
        assert!(probes.iter().all(|p| p.room == 3 && p.box_max.x - p.box_min.x <= 40.0 / 3.0 + 2.0 * SEGMENT_OVERLAP + 1e-4));
        assert_eq!((probes[0].box_min.x, probes[2].box_max.x), (0.0, 40.0), "the ends reach the walls");
        for pair in probes.windows(2) {
            assert!(pair[0].box_max.x - pair[1].box_min.x >= 2.0 * SEGMENT_OVERLAP - 1e-4, "neighbours overlap to cross-fade");
        }
        assert!(probes.iter().all(|p| p.box_min.z == 0.0 && p.box_max.z == 10.0 && p.box_min.y == 0.0 && p.box_max.y == 4.0));
        assert!((probes[1].pos.x - 20.0).abs() < 1e-4 && probes[1].pos.z == hall.probe_anchor().z);
        let deep = room("deep", 0.0, 10.0, 40.0);
        assert_eq!(room_probes(0, &deep).len(), 3, "a hall along z splits along z");
        let plaza = room("plaza", 0.0, 20.0, 20.0);
        assert_eq!(room_probes(0, &plaza).len(), 4, "both axes over the span split both");
    }

    #[test]
    fn at_most_24_probes_exist_and_the_nearest_rooms_win() {
        let rooms: Vec<RoomBox> = (0..30).map(|i| room(&format!("r{i}"), i as f32 * 10.0, i as f32 * 10.0 + 8.0, 8.0)).collect();
        let eye = vec3f(2.0, 1.6, 4.0);
        let placed = place_reflection_probes(&rooms, 24, eye);
        assert_eq!(placed.len(), 24);
        assert_eq!(placed.iter().map(|p| p.room).collect::<Vec<_>>(), (0..24).collect::<Vec<_>>(), "rooms around the eye stay, in room order");
        let far = place_reflection_probes(&rooms, 24, vec3f(295.0, 1.6, 4.0));
        assert_eq!(far.iter().map(|p| p.room).collect::<Vec<_>>(), (6..30).collect::<Vec<_>>(), "the cap follows the eye");
        assert_eq!(place_reflection_probes(&rooms, 100, eye).len(), 24, "the atlas never holds more");
        assert_eq!(place_reflection_probes(&rooms, 5, eye).len(), 5);
        let few = place_reflection_probes(&rooms[..3], 24, eye);
        assert_eq!(few.len(), 3, "under the cap the eye changes nothing");
        let nested = vec![room("hall", 0.0, 12.0, 12.0), room("closet", 2.0, 4.0, 4.0)];
        let one = place_reflection_probes(&nested, 1, vec3f(3.0, 1.0, 3.0));
        assert_eq!(one[0].room, 1, "a closet beats the hall around it");
        let mut bad = room("flat", 0.0, 5.0, 5.0);
        bad.max.y = 0.0;
        assert!(place_reflection_probes(&[bad], 24, eye).is_empty(), "an invalid room has no probe");
    }

    #[test]
    fn a_view_reads_the_rooms_around_the_eye_first_and_at_most_four() {
        let rooms: Vec<RoomBox> = (0..6).map(|i| room(&format!("r{i}"), i as f32 * 10.0, i as f32 * 10.0 + 8.0, 8.0)).collect();
        let placed = place_reflection_probes(&rooms, 24, Vec3f::default());
        assert_eq!(select_active_probes(&placed, vec3f(25.0, 1.6, 4.0)), [2.0, 3.0, 1.0, 4.0], "the room holding the eye, then the nearest");
        let two = &placed[..2];
        assert_eq!(select_active_probes(two, vec3f(1.0, 1.0, 1.0)), [0.0, 1.0, -1.0, -1.0], "fewer than four leave -1");
        assert_eq!(select_active_probes(&[], Vec3f::default()), [-1.0; 4]);
        let nested = place_reflection_probes(&[room("hall", 0.0, 12.0, 12.0), room("closet", 2.0, 4.0, 4.0)], 24, Vec3f::default());
        assert_eq!(select_active_probes(&nested, vec3f(3.0, 1.0, 3.0))[0], 1.0, "inside both, the smaller room leads");
    }

    #[test]
    fn placement_follows_the_rooms_and_keeps_the_fill() {
        let mut state = ReflectionProbes::new();
        let rooms = vec![room("a", 0.0, 8.0, 8.0), room("b", 10.0, 18.0, 8.0)];
        assert!(!state.sync_placement(&rooms, 1, Vec3f::default()), "off: nothing is placed");
        assert_eq!(state.progress(), None);
        state.set_enabled(true);
        assert!(state.sync_placement(&rooms, 1, Vec3f::default()));
        assert!(!state.sync_placement(&rooms, 1, vec3f(50.0, 0.0, 0.0)), "the same rooms and an eye that moved place nothing again");
        assert_eq!(state.placements().len(), 2);
        assert_eq!(state.progress(), Some(0.0));
        assert!(state.wants_fill(key(1)));
        state.set_fill(key(1), slot());
        assert!(!state.wants_fill(key(1)) && state.wants_fill(key(2)));
        assert_eq!(state.progress(), Some(1.0));
        let more = vec![rooms[0].clone(), rooms[1].clone(), room("c", 20.0, 28.0, 8.0)];
        assert!(state.sync_placement(&more, 2, Vec3f::default()));
        assert_eq!(state.progress(), Some(1.0), "a new room takes the fill that is already made");
        state.set_enabled(false);
        assert_eq!((state.progress(), state.placements().len()), (None, 0));
    }

    #[test]
    fn packing_keeps_the_meta_texels_and_the_active_set_follows_the_packed_texture() {
        let env = EnvMap::constant(32, [0.2, 0.3, 0.4]);
        let mut ibl = pack_ibl(&prefilter(&env, 128, 2), &sh9(&env), 1.0, 0.0);
        let before = ibl.clone();
        let mut state = ReflectionProbes::new();
        state.set_enabled(true);
        let rooms = vec![room("a", 0.0, 8.0, 8.0), room("b", 10.0, 18.0, 8.0)];
        state.sync_placement(&rooms, 1, Vec3f::default());
        assert!(!state.needs_pack(), "nothing captured, nothing to pack");
        state.set_fill(key(1), slot());
        assert!(state.needs_pack());
        assert_eq!(state.pack(&mut ibl), 2);
        assert!(!state.needs_pack(), "packed once");
        for i in (0..10).chain(11..16) {
            assert_eq!(texel(&ibl, i), texel(&before, i), "meta texel {i}");
        }
        assert_eq!(texel(&ibl, LOCAL_PROBE_META_TEXEL)[0], 2.0);
        assert_eq!(state.update_active(vec3f(12.0, 1.0, 4.0)), [1.0, 0.0, -1.0, -1.0]);
        let sample = local_probe_lookup(&ibl, [4.0, 1.0, 4.0], [0.0, 1.0, 0.0], 0.0, [0.0, -1.0, -1.0, -1.0]);
        assert!((sample[3] - 1.0).abs() < 1e-4 && (sample[0] - 0.5).abs() < 1e-4, "the lane lookup reads the packed probe: {sample:?}");
        state.set_enabled(false);
        assert!(state.needs_pack(), "probes packed and now gone");
        assert_eq!(state.pack(&mut ibl), 0, "off packs nothing");
        assert!(!state.needs_pack());
        assert_eq!(texel(&ibl, LOCAL_PROBE_META_TEXEL)[0], 0.0);
        assert_eq!((ibl.width, ibl.height), (before.width, before.height), "no probes, the texture is as it was");
        assert_eq!(ibl.data, before.data);
        assert_eq!(state.update_active(Vec3f::default()), [-1.0; 4]);
        state.set_enabled(true);
        state.sync_placement(&rooms, 1, Vec3f::default());
        state.set_fill(key(2), slot());
        state.pack(&mut ibl);
        state.texture_replaced();
        assert_eq!(state.update_active(Vec3f::default()), [-1.0; 4], "a replaced texture holds no probes");
        assert!(state.needs_pack(), "and is packed again");
        assert_eq!(state.packed_len(), 0);
    }
}
