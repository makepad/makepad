//! Authored room volumes: one box per interior space, shared by every
//! consumer that needs to know where a room ends. The settled GI clamps its
//! probe lookups inside the receiver's room so light never leaks through a
//! thin wall, local reflection probes take their parallax box from it, and
//! the acoustics read the same walls. Pure data, application-neutral.
#![forbid(unsafe_code)]
use makepad_math::*;

/// The least and most a room's mean absorption may be: a room that reflects
/// everything rings forever, one that absorbs everything has no walls.
pub const ROOM_ABSORPTION_RANGE: (f32, f32) = (0.02, 0.98);

/// A room's default wall inset for the GI clamp, in metres.
pub const ROOM_CLAMP_MARGIN: f32 = 0.15;

/// How high above its floor a room's reflection probe sits by default:
/// about eye height, where reflections are seen from.
pub const ROOM_PROBE_HEIGHT: f32 = 1.6;

/// An opening in a room's wall: a doorway, a window, an arch.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomPortal {
    pub pos: Vec3f,
    /// Unit normal pointing from the owning room toward `to_room` (or out).
    pub normal: Vec3f,
    /// Opening width and height in metres.
    pub size: [f32; 2],
    /// Index into `World::rooms`; `None` opens to the exterior.
    pub to_room: Option<u16>,
    /// 0 a fully open doorway, 1 a closed door (sound and air sealed).
    pub closed: f32,
}

impl Default for RoomPortal {
    fn default() -> Self {
        Self { pos: Vec3f::default(), normal: vec3f(1.0, 0.0, 0.0), size: [1.0, 2.1], to_room: None, closed: 0.0 }
    }
}

impl RoomPortal {
    /// Check one portal of a world with `room_count` rooms, owned by room
    /// `owner`.
    pub fn validate(&self, owner: usize, room_count: usize) -> Result<(), String> {
        if !self.pos.is_finite() {
            return Err("position must be finite".into());
        }
        let n = self.normal.length();
        if !self.normal.is_finite() || !(0.99..=1.01).contains(&n) {
            return Err("normal must be a unit vector".into());
        }
        if !self.size.iter().all(|s| s.is_finite() && *s > 0.0) {
            return Err("size must be positive and finite".into());
        }
        if !(self.closed.is_finite() && (0.0..=1.0).contains(&self.closed)) {
            return Err("closed must be in 0..=1".into());
        }
        if let Some(to) = self.to_room {
            if to as usize >= room_count {
                return Err(format!("to_room {to} is not a room (the world has {room_count})"));
            }
            if to as usize == owner {
                return Err("a portal cannot open into its own room".into());
            }
        }
        Ok(())
    }
}

/// One interior space as an axis-aligned box.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomBox {
    pub name: String,
    pub min: Vec3f,
    pub max: Vec3f,
    /// Wall inset of the GI clamp in metres ([`ROOM_CLAMP_MARGIN`] by
    /// default): lookups inside the room never interpolate past it.
    pub clamp_margin: f32,
    /// Where the room's reflection probe sits; `None` puts it at the
    /// centre, [`ROOM_PROBE_HEIGHT`] above the floor.
    pub probe_pos: Option<Vec3f>,
    /// Mean wall and floor absorption in [`ROOM_ABSORPTION_RANGE`] (0.06
    /// wet tile, 0.25 wood, 0.65 fabric).
    pub absorption: f32,
    /// Parallel-wall slapback gain; `None` derives it from the absorption.
    pub slapback: Option<f32>,
    /// A named acoustic preset ("hall", "room", "tunnel", ...).
    pub reverb_preset: Option<String>,
    /// Volumetric fog density inside the room, overriding the world's.
    pub fog_density: Option<f32>,
    pub portals: Vec<RoomPortal>,
}

impl Default for RoomBox {
    fn default() -> Self {
        Self::new("", Vec3f::default(), vec3f(1.0, 1.0, 1.0))
    }
}

impl RoomBox {
    pub fn new(name: impl Into<String>, min: Vec3f, max: Vec3f) -> Self {
        Self {
            name: name.into(),
            min,
            max,
            clamp_margin: ROOM_CLAMP_MARGIN,
            probe_pos: None,
            absorption: 0.25,
            slapback: None,
            reverb_preset: None,
            fog_density: None,
            portals: Vec::new(),
        }
    }

    /// Check one room of a world with `room_count` rooms, at `index`.
    pub fn validate(&self, index: usize, room_count: usize) -> Result<(), String> {
        if !(self.min.is_finite() && self.max.is_finite()) {
            return Err("bounds must be finite".into());
        }
        if !(self.min.x < self.max.x && self.min.y < self.max.y && self.min.z < self.max.z) {
            return Err("min must be below max on every axis".into());
        }
        if !(self.clamp_margin.is_finite() && self.clamp_margin >= 0.0) {
            return Err("clamp_margin must be finite and not negative".into());
        }
        let (lo, hi) = ROOM_ABSORPTION_RANGE;
        if !(self.absorption.is_finite() && (lo..=hi).contains(&self.absorption)) {
            return Err(format!("absorption must be in {lo}..={hi}"));
        }
        if let Some(p) = self.probe_pos {
            if !p.is_finite() {
                return Err("probe_pos must be finite".into());
            }
        }
        for (what, v) in [("slapback", self.slapback), ("fog_density", self.fog_density)] {
            if v.is_some_and(|v| !(v.is_finite() && v >= 0.0)) {
                return Err(format!("{what} must be finite and not negative"));
            }
        }
        for (i, portal) in self.portals.iter().enumerate() {
            portal.validate(index, room_count).map_err(|e| format!("portals[{i}]: {e}"))?;
        }
        Ok(())
    }

    pub fn contains(&self, p: Vec3f) -> bool {
        p.x >= self.min.x && p.y >= self.min.y && p.z >= self.min.z && p.x <= self.max.x && p.y <= self.max.y && p.z <= self.max.z
    }

    pub fn size(&self) -> Vec3f {
        self.max - self.min
    }

    pub fn volume(&self) -> f32 {
        let s = self.size();
        s.x.max(0.0) * s.y.max(0.0) * s.z.max(0.0)
    }

    pub fn center(&self) -> Vec3f {
        (self.min + self.max) * 0.5
    }

    /// The inner box GI lookups are clamped to: the room inset by its
    /// margin, never past its centre on a narrow axis.
    pub fn clamp_box(&self) -> (Vec3f, Vec3f) {
        let half = self.size() * 0.5;
        let m = vec3f(self.clamp_margin.min(half.x), self.clamp_margin.min(half.y), self.clamp_margin.min(half.z));
        (self.min + m, self.max - m)
    }

    /// `p` moved inside [`Self::clamp_box`]: the anti-leak clamp the settled
    /// GI's receivers apply before they interpolate.
    pub fn clamp_inside(&self, p: Vec3f) -> Vec3f {
        let (lo, hi) = self.clamp_box();
        vec3f(p.x.clamp(lo.x, hi.x), p.y.clamp(lo.y, hi.y), p.z.clamp(lo.z, hi.z))
    }

    /// Where the room's reflection probe sits: the authored point, or the
    /// centre at [`ROOM_PROBE_HEIGHT`] above the floor; inside the room
    /// either way.
    pub fn probe_anchor(&self) -> Vec3f {
        let p = self.probe_pos.unwrap_or_else(|| {
            let c = self.center();
            vec3f(c.x, self.min.y + ROOM_PROBE_HEIGHT, c.z)
        });
        vec3f(p.x.clamp(self.min.x, self.max.x), p.y.clamp(self.min.y, self.max.y), p.z.clamp(self.min.z, self.max.z))
    }
}

/// The smallest room holding `p` (a nested room wins over the hall around
/// it), or `None` outdoors.
pub fn room_at(rooms: &[RoomBox], p: Vec3f) -> Option<usize> {
    rooms
        .iter()
        .enumerate()
        .filter(|(_, r)| r.contains(p))
        .min_by(|a, b| a.1.volume().total_cmp(&b.1.volume()))
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hall() -> RoomBox {
        RoomBox::new("hall", vec3f(0.0, 0.0, 0.0), vec3f(20.0, 6.0, 10.0))
    }

    #[test]
    fn rooms_validate_bounds_absorption_and_portals() {
        let mut rooms = vec![hall(), RoomBox::new("closet", vec3f(1.0, 0.0, 1.0), vec3f(3.0, 3.0, 3.0))];
        assert!(rooms.iter().enumerate().all(|(i, r)| r.validate(i, rooms.len()).is_ok()));
        let inverted = RoomBox { max: vec3f(20.0, -1.0, 10.0), ..hall() };
        assert!(inverted.validate(0, 2).unwrap_err().contains("min must be below max"));
        let flat = RoomBox { max: vec3f(20.0, 0.0, 10.0), ..hall() };
        assert!(flat.validate(0, 2).is_err(), "an empty box is no room");
        let nan = RoomBox { min: vec3f(f32::NAN, 0.0, 0.0), ..hall() };
        assert!(nan.validate(0, 2).unwrap_err().contains("finite"));
        for (absorption, ok) in [(0.02, true), (0.98, true), (0.01, false), (0.99, false), (f32::NAN, false)] {
            assert_eq!(RoomBox { absorption, ..hall() }.validate(0, 2).is_ok(), ok, "{absorption}");
        }
        rooms[0].portals.push(RoomPortal { to_room: Some(1), ..Default::default() });
        assert!(rooms[0].validate(0, 2).is_ok());
        rooms[0].portals[0].to_room = Some(2);
        assert!(rooms[0].validate(0, 2).unwrap_err().contains("to_room 2"));
        rooms[0].portals[0].to_room = Some(0);
        assert!(rooms[0].validate(0, 2).unwrap_err().contains("own room"));
        rooms[0].portals[0] = RoomPortal { normal: vec3f(0.0, 0.0, 0.0), ..Default::default() };
        assert!(rooms[0].validate(0, 2).unwrap_err().contains("unit"));
        rooms[0].portals[0] = RoomPortal { closed: 1.5, ..Default::default() };
        assert!(rooms[0].validate(0, 2).is_err());
    }

    #[test]
    fn the_clamp_keeps_lookups_off_the_walls_and_the_probe_inside() {
        let r = hall();
        let (lo, hi) = r.clamp_box();
        assert_eq!((lo, hi), (vec3f(0.15, 0.15, 0.15), vec3f(19.85, 5.85, 9.85)));
        assert_eq!(r.clamp_inside(vec3f(-3.0, 2.0, 11.0)), vec3f(0.15, 2.0, 9.85));
        assert_eq!(r.clamp_inside(vec3f(5.0, 2.0, 5.0)), vec3f(5.0, 2.0, 5.0), "inside stays put");
        let thin = RoomBox { max: vec3f(20.0, 0.2, 10.0), ..hall() };
        let (lo, hi) = thin.clamp_box();
        assert!(lo.y <= hi.y, "a margin wider than the room meets at its centre");
        assert_eq!(r.probe_anchor(), vec3f(10.0, 1.6, 5.0));
        let low = RoomBox { max: vec3f(4.0, 1.0, 4.0), ..hall() };
        assert_eq!(low.probe_anchor().y, 1.0, "a crawlspace keeps its probe under the ceiling");
    }

    #[test]
    fn the_smallest_room_holding_a_point_wins() {
        let rooms = vec![hall(), RoomBox::new("closet", vec3f(1.0, 0.0, 1.0), vec3f(3.0, 3.0, 3.0))];
        assert_eq!(room_at(&rooms, vec3f(2.0, 1.0, 2.0)), Some(1));
        assert_eq!(room_at(&rooms, vec3f(10.0, 1.0, 5.0)), Some(0));
        assert_eq!(room_at(&rooms, vec3f(-1.0, 1.0, 5.0)), None);
    }
}
