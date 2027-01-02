//! Depth frames: 64 distances in millimetres with the sensor's own judgement of each.

use core::num::NonZeroU16;

/// Zones in a row, and rows.
pub const SIDE: usize = 8;
pub const ZONES: usize = SIDE * SIDE;

const DIST_LEN: usize = 2 * ZONES;
/// Status of a zone in which nothing was seen.
pub const STATUS_NO_TARGET: u8 = 255;

/// Tangents of 2.8125, 8.4375, 14.0625 and 19.6875 degrees: the middles of the four zones from the
/// axis to the edge, if 45 degrees are shared equally by 8 zones.
const TAN: [f32; SIDE / 2] = [0.049_126_85, 0.148_335_99, 0.250_486_96, 0.357_805_72];

/// What a result looks like on the wire. All of it is [UNKNOWN], so the caller must say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameLayout {
    /// Offset of the 64 distances, 16 bits each.
    pub dist_offset: usize,
    /// Offset of the 64 status codes, 8 bits each.
    pub status_offset: usize,
    /// Steps of a raw distance in a millimetre.
    pub units_per_mm: NonZeroU16,
    pub word: WordFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordFormat {
    U16Le,
    U16Be,
    I16Le,
    I16Be,
}

impl WordFormat {
    /// `None` below zero.
    fn decode(self, bytes: [u8; 2]) -> Option<u16> {
        match self {
            Self::U16Le => Some(u16::from_le_bytes(bytes)),
            Self::U16Be => Some(u16::from_be_bytes(bytes)),
            Self::I16Le => i16::from_le_bytes(bytes).try_into().ok(),
            Self::I16Be => i16::from_be_bytes(bytes).try_into().ok(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// An offset is so large that the arrays have no end.
    OffsetOverflow,
    ArraysOverlap,
    /// The result is shorter than its layout. The frame was not changed.
    TooShort,
}

#[derive(Clone, Copy, Debug)]
pub struct FrameParser {
    layout: FrameLayout,
}

impl FrameParser {
    pub const fn new(layout: FrameLayout) -> Result<Self, FrameError> {
        let (Some(dist_end), Some(status_end)) =
            (layout.dist_offset.checked_add(DIST_LEN), layout.status_offset.checked_add(ZONES))
        else {
            return Err(FrameError::OffsetOverflow);
        };
        if layout.dist_offset < status_end && layout.status_offset < dist_end {
            return Err(FrameError::ArraysOverlap);
        }
        Ok(Self { layout })
    }

    /// Converts a raw result to millimetres, rounded to the nearest. `timestamp_us` is the host's:
    /// best the time of the interrupt.
    ///
    /// A distance below zero means nothing, so its zone becomes 0 mm with `STATUS_NO_TARGET`.
    pub fn parse_into(&self, raw: &[u8], timestamp_us: u64, frame: &mut TofFrame) -> Result<(), FrameError> {
        let FrameLayout { dist_offset, status_offset, units_per_mm, word } = self.layout;
        let (Some(dist), Some(status)) =
            (raw.get(dist_offset..dist_offset + DIST_LEN), raw.get(status_offset..status_offset + ZONES))
        else {
            return Err(FrameError::TooShort);
        };
        let units = u32::from(units_per_mm.get());
        for (zone, (bytes, &code)) in dist.chunks_exact(2).zip(status).enumerate() {
            let (mm, code) = match word.decode([bytes[0], bytes[1]]) {
                // At most the raw value, so it fits.
                Some(value) => (((u32::from(value) + units / 2) / units) as u16, code),
                None => (0, STATUS_NO_TARGET),
            };
            frame.dist_mm[zone] = mm;
            frame.status[zone] = code;
        }
        frame.timestamp_us = timestamp_us;
        Ok(())
    }
}

/// How far a zone's distance can be trusted. Ordered, `Invalid` lowest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ZoneValidity {
    /// No distance.
    Invalid,
    /// Below 50 %. Good enough to stop at an obstacle, where a false alarm costs little.
    Low,
    /// 50 %. The least a map should use.
    Half,
    Full,
}

impl ZoneValidity {
    pub const fn from_status(status: u8) -> Self {
        match status {
            5 => Self::Full,
            6 | 9 => Self::Half,
            4 | 10 | 12 | 13 => Self::Low,
            _ => Self::Invalid,
        }
    }
}

/// What a distance is measured along. [UNKNOWN] for the robot's firmware: a flat wall at a known
/// distance settles it. In a corner zone the two differ by 12 %.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeAxis {
    /// The line from the sensor through the middle of the zone.
    Ray,
    /// The sensor's axis, straight ahead.
    Forward,
}

/// Zones count along a row first. [PROVISIONAL] Seen from behind the sensor and looking out, zone 0
/// is the top left one and a row runs to the right. How the sensor sits in the head is [UNKNOWN].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct TofFrame {
    pub dist_mm: [u16; ZONES],
    /// As the sensor gave it. See `ZoneValidity`.
    pub status: [u8; ZONES],
    pub timestamp_us: u64,
}

const _: () = assert!(!core::mem::needs_drop::<TofFrame>() && core::mem::size_of::<TofFrame>() == 200);

impl TofFrame {
    pub const EMPTY: Self = Self { dist_mm: [0; ZONES], status: [STATUS_NO_TARGET; ZONES], timestamp_us: 0 };

    /// The distance in `zone`. `None` if it has none, or one trusted less than `floor`.
    pub fn distance_mm(&self, zone: usize, floor: ZoneValidity) -> Option<u16> {
        let validity = ZoneValidity::from_status(*self.status.get(zone)?);
        (validity != ZoneValidity::Invalid && validity >= floor).then(|| self.dist_mm[zone])
    }

    /// The nearest distance of all zones.
    pub fn min_valid_mm(&self, floor: ZoneValidity) -> Option<u16> {
        (0..ZONES).filter_map(|zone| self.distance_mm(zone, floor)).min()
    }

    /// The median of the middle 4x4 zones, without those that have no distance. Of an even number
    /// it is the nearer of the two in the middle, so it is always a distance that was measured.
    pub fn center_4x4_median_mm(&self, floor: ZoneValidity) -> Option<u16> {
        let mut found = [0; 16];
        let mut count = 0;
        for row in 2..6 {
            for column in 2..6 {
                if let Some(mm) = self.distance_mm(row * SIDE + column, floor) {
                    found[count] = mm;
                    count += 1;
                }
            }
        }
        let found = &mut found[..count];
        found.sort_unstable();
        found.get(count.checked_sub(1)? / 2).copied()
    }

    /// The point in the middle of `zone`, in metres from the sensor: x right, y down, z ahead, with
    /// the orientation above [PROVISIONAL]. `None` if the zone has no distance.
    ///
    /// Each zone is taken to cover 5.625 degrees both ways [PROVISIONAL].
    pub fn point_m(&self, zone: usize, axis: RangeAxis) -> Option<[f32; 3]> {
        let metres = f32::from(self.distance_mm(zone, ZoneValidity::Low)?) / 1000.0;
        let (right, x) = off_axis(zone % SIDE);
        let (down, y) = off_axis(zone / SIDE);
        let ahead = match axis {
            RangeAxis::Forward => metres,
            RangeAxis::Ray => metres * RAY_TO_FORWARD[y][x],
        };
        Some([ahead * right, ahead * down, ahead])
    }
}

/// The signed tangent of a column or row, and its index in `TAN`.
fn off_axis(index: usize) -> (f32, usize) {
    const HALF: usize = SIDE / 2;
    if index < HALF {
        (-TAN[HALF - 1 - index], HALF - 1 - index)
    } else {
        (TAN[index - HALF], index - HALF)
    }
}

/// The part of a distance along the ray that points ahead: 1 / sqrt(1 + tan(x)^2 + tan(y)^2).
const RAY_TO_FORWARD: [[f32; SIDE / 2]; SIDE / 2] = {
    let mut table = [[0.0; SIDE / 2]; SIDE / 2];
    let mut y = 0;
    while y < SIDE / 2 {
        let mut x = 0;
        while x < SIDE / 2 {
            let square = 1.0 + TAN[x] as f64 * TAN[x] as f64 + TAN[y] as f64 * TAN[y] as f64;
            // Newton's method from 1. The root is at most 1.13, so four steps pass f32 precision.
            let mut root = 1.0;
            let mut step = 0;
            while step < 4 {
                root = 0.5 * (root + square / root);
                step += 1;
            }
            table[y][x] = (1.0 / root) as f32;
            x += 1;
        }
        y += 1;
    }
    table
};
