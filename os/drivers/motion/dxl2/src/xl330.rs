//! XL330-M288-T control table: addresses, units and the telemetry block.

pub const MODEL: u16 = 1200;

// EEPROM: writable only while torque is off, and worn by writes.
pub const MODEL_NUMBER: u16 = 0;
pub const FIRMWARE: u16 = 6;
pub const ID: u16 = 7;
pub const BAUD_RATE: u16 = 8;
/// In units of 2 us.
pub const RETURN_DELAY: u16 = 9;
pub const DRIVE_MODE: u16 = 10;
pub const OPERATING_MODE: u16 = 11;
/// The servo also obeys instructions to this ID, without a reply. Off above 252.
pub const SECONDARY_ID: u16 = 12;
pub const PROTOCOL_TYPE: u16 = 13;
pub const HOMING_OFFSET: u16 = 20;
pub const MOVING_THRESHOLD: u16 = 24;
pub const TEMPERATURE_LIMIT: u16 = 31;
pub const MAX_VOLTAGE_LIMIT: u16 = 32;
pub const MIN_VOLTAGE_LIMIT: u16 = 34;
pub const PWM_LIMIT: u16 = 36;
pub const CURRENT_LIMIT: u16 = 38;
pub const VELOCITY_LIMIT: u16 = 44;
pub const MAX_POSITION_LIMIT: u16 = 48;
pub const MIN_POSITION_LIMIT: u16 = 52;
pub const SHUTDOWN: u16 = 63;

// RAM.
pub const TORQUE_ENABLE: u16 = 64;
pub const LED: u16 = 65;
pub const STATUS_RETURN_LEVEL: u16 = 68;
pub const HARDWARE_ERROR: u16 = 70;
/// Its bit for a supply outside the servo's own voltage limits. [`SHUTDOWN`] has the same bits.
pub const SUPPLY_ERROR: u8 = 0b00_0001;
pub const VELOCITY_I_GAIN: u16 = 76;
pub const VELOCITY_P_GAIN: u16 = 78;
pub const POSITION_D_GAIN: u16 = 80;
pub const POSITION_I_GAIN: u16 = 82;
pub const POSITION_P_GAIN: u16 = 84;
/// In units of 20 ms. 0 is off, -1 reads as tripped.
pub const BUS_WATCHDOG: u16 = 98;
pub const GOAL_PWM: u16 = 100;
pub const GOAL_CURRENT: u16 = 102;
pub const GOAL_VELOCITY: u16 = 104;
pub const PROFILE_ACCELERATION: u16 = 108;
pub const PROFILE_VELOCITY: u16 = 112;
pub const GOAL_POSITION: u16 = 116;
pub const REALTIME_TICK: u16 = 120;
pub const MOVING: u16 = 122;
pub const MOVING_STATUS: u16 = 123;
pub const PRESENT_PWM: u16 = 124;
pub const PRESENT_CURRENT: u16 = 126;
pub const PRESENT_VELOCITY: u16 = 128;
pub const PRESENT_POSITION: u16 = 132;
pub const VELOCITY_TRAJECTORY: u16 = 136;
pub const POSITION_TRAJECTORY: u16 = 140;
pub const PRESENT_VOLTAGE: u16 = 144;
pub const PRESENT_TEMP: u16 = 146;
/// Indirect addresses and data start here. A write to them can land on any item, so it needs a
/// goal check before it and undoes that check. Stream goals to their own addresses.
pub const INDIRECT: u16 = 168;

/// Drive Mode bit 3: a goal write turns torque on.
pub const DRIVE_MODE_TORQUE_ON_BY_GOAL: u8 = 0x08;

/// Whether a write touches the items from `first` up to and including the byte at `last`.
fn overlaps(addr: u16, len: usize, first: u16, last: u16) -> bool {
    len > 0 && addr <= last && usize::from(addr) + len > usize::from(first)
}

/// Whether a write can reach a goal, directly or through the indirect table.
pub(crate) fn may_write_goal(addr: u16, len: usize) -> bool {
    overlaps(addr, len, GOAL_PWM, PROFILE_ACCELERATION - 1)
        || overlaps(addr, len, GOAL_POSITION, REALTIME_TICK - 1)
        || overlaps(addr, len, INDIRECT, u16::MAX)
}

/// Whether a write can undo an earlier Drive Mode check: it changes the mode, or which servo
/// answers to an ID.
pub(crate) fn may_change_identity(addr: u16, len: usize) -> bool {
    overlaps(addr, len, ID, BAUD_RATE - 1)
        || overlaps(addr, len, DRIVE_MODE, OPERATING_MODE - 1)
        || overlaps(addr, len, SECONDARY_ID, PROTOCOL_TYPE - 1)
        || overlaps(addr, len, INDIRECT, u16::MAX)
}

pub const STEPS_PER_TURN: i32 = 4096;
pub const CENTRE: i32 = 2048;
const STEPS_PER_RADIAN: f64 = STEPS_PER_TURN as f64 / core::f64::consts::TAU;

/// The step nearest to `rad`, clamped to the joint's own limits. `None` for an angle that is not
/// finite or for limits out of order: neither may become a goal.
pub fn radians_to_steps(rad: f32, min: i32, max: i32) -> Option<i32> {
    if !rad.is_finite() || min > max {
        return None;
    }
    let steps = f64::from(rad) * STEPS_PER_RADIAN;
    let rounded = (if steps < 0.0 { steps - 0.5 } else { steps + 0.5 }) as i32;
    Some(rounded.saturating_add(CENTRE).clamp(min, max))
}

pub fn steps_to_radians(steps: i32) -> f32 {
    ((f64::from(steps) - f64::from(CENTRE)) / STEPS_PER_RADIAN) as f32
}

/// The contiguous measurements that end at Present Position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TelemetryBlock {
    /// In units of 0.113 %. Only in the 12-byte block.
    pub pwm: Option<i16>,
    /// Measured at the supply input: a coarse load signal, not torque.
    pub current_ma: i16,
    /// In units of 0.229 rpm.
    pub velocity: i32,
    pub position: i32,
}

const _: () = assert!(core::mem::size_of::<TelemetryBlock>() <= 16 && !core::mem::needs_drop::<TelemetryBlock>());

impl TelemetryBlock {
    /// Addresses 126 to 135.
    pub const SHORT: (u16, usize) = (PRESENT_CURRENT, 10);
    /// Addresses 124 to 135.
    pub const LONG: (u16, usize) = (PRESENT_PWM, 12);

    /// Parses the data of a `SHORT` or `LONG` read, told apart by size.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let (pwm, rest) = match data {
            [low, high, rest @ ..] if data.len() == Self::LONG.1 => (Some(i16::from_le_bytes([*low, *high])), rest),
            _ => (None, data),
        };
        let &[c0, c1, v0, v1, v2, v3, p0, p1, p2, p3] = rest else { return None };
        Some(Self {
            pwm,
            current_ma: i16::from_le_bytes([c0, c1]),
            velocity: i32::from_le_bytes([v0, v1, v2, v3]),
            position: i32::from_le_bytes([p0, p1, p2, p3]),
        })
    }
}
