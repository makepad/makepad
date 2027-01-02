//! This MicroDuck as its motion core needs it: the fifteen servos, the body's IMU, the supply and the stock
//! policies. Hardware contract: rk3566.microduck-face-board-v1 "Servo bus".
//!
//! The IDs, Drive Modes, Homing Offsets and position limits were read from the servos. The controller reads
//! them again before every start, and turns no torque on if one differs.
#![forbid(unsafe_code)]

use duck_ctl::{config::{ConfigError, FULL_PWM, TICK_US}, AboveRating, BodyMount, Config, DxlBodyImu, OnFall, PolicySlot, Servo, ServoConfig, ServoMap, Supply};
use dxl2::{xl330::CENTRE, BusConfig, SyncReadKind};
use lsm6dsv16x::Quaternion;

/// How long a stop may take until every servo has confirmed it. With servos that answer it takes one step.
pub const STOP_NS: u64 = 500_000_000;
const STOP_LOOK_NS: u64 = 5_000_000;

fn place(servo: Servo) -> ServoConfig {
    use Servo::*;
    let (id, homing_offset, [min_rad, max_rad]) = match servo {
        LeftHipYaw => (20, 0, [-2.0, 2.0]),
        LeftHipRoll => (21, 0, [-2.0, 2.0]),
        LeftHipPitch => (22, 0, [-2.0, 2.0]),
        LeftKnee => (23, -512, [-2.0, 2.0]),
        LeftAnkle => (24, 0, [-2.0, 2.0]),
        RightHipYaw => (10, 0, [-2.0, 2.0]),
        RightHipRoll => (11, 0, [-2.0, 2.0]),
        RightHipPitch => (12, 0, [-2.0, 2.0]),
        RightKnee => (13, -512, [-2.0, 2.0]),
        RightAnkle => (14, 0, [-2.0, 2.0]),
        NeckPitch => (30, 0, [-2.5, 2.5]),
        HeadPitch => (31, 0, [-2.5, 2.5]),
        HeadYaw => (32, 0, [-2.5, 2.5]),
        HeadRoll => (33, 0, [-2.5, 2.5]),
        Beak => (34, 0, [0.0, 0.6]),
    };
    ServoConfig { id, reversed: false, drive_mode_reversed: false, homing_offset, zero_steps: CENTRE, min_rad, max_rad, max_rad_s: 10.0 }
}

pub fn servo_map() -> Result<ServoMap, ConfigError> { ServoMap::new(Servo::ALL.map(place)) }

/// The servos hang on the two-cell pack itself: they measured 7.4 to 8.2 V. They get all of it, as the stock
/// system gives them: its policies are trained for 7.4 V at full PWM, and with less the legs stall in a lift.
pub fn config() -> Config {
    Config {
        read_kind: SyncReadKind::Separate,
        imu_timeout_us: 4 * TICK_US,
        supply: Supply::Pack2S(AboveRating::accepted_by_operator()),
        servo_low_v: 6.6,
        servo_too_low_v: 6.2,
        sag_ticks: 25,
        servo_too_high_v: 8.4,
        goal_pwm: FULL_PWM,
        // Up to a minute of pushing. Heat, a weak supply and every stop end it sooner.
        on_fall: OnFall::StandUp { attempts: 12 },
        ..Config::default()
    }
}

/// The port does not hear what it sends.
pub fn bus() -> BusConfig { BusConfig { strip_tx_echo: false, reply_timeout_us: 3_000, ..BusConfig::default() } }

/// The IMU's axes are the body's: with the identity its samples give the gravity that the stock system reports.
pub fn body_imu() -> DxlBodyImu { DxlBodyImu::new(BodyMount::after_tilt_check(Quaternion { w: 1.0, x: 0.0, y: 0.0, z: 0.0 })) }

/// A policy of the stock system, in slot B, which is only read.
pub struct PolicyFile {
    pub path: &'static str,
    pub slots: &'static [PolicySlot],
    /// Without it there is no motion at all.
    pub is_required: bool,
}

impl PolicyFile {
    pub fn name(&self) -> &'static str { self.path.rsplit('/').next().unwrap_or(self.path) }
}

const fn skill(path: &'static str, slots: &'static [PolicySlot]) -> PolicyFile { PolicyFile { path, slots, is_required: false } }

pub const POLICIES: [PolicyFile; 5] = [
    PolicyFile { path: super::policy_check::PATH, slots: &[PolicySlot::Walk, PolicySlot::StandUp], is_required: true },
    skill("/opt/robot/policies/current/alpha_sitstand.onnx", &[PolicySlot::SitToggle]),
    skill("/opt/robot/policies/current/alpha_ground_pick.onnx", &[PolicySlot::GroundPick]),
    skill("/opt/robot/policies/current/ball_kick_left.onnx", &[PolicySlot::KickLeft]),
    skill("/opt/robot/policies/current/ball_kick_right.onnx", &[PolicySlot::KickRight]),
];

/// Waits for up to [`STOP_NS`] after a stop until nothing pushes. False if some servo has not confirmed it by
/// then. The motion core goes on trying, and a servo that hears nothing stops by its own watchdog.
pub fn wait_until_off(is_off: impl Fn() -> bool, now_ns: impl Fn() -> u64, mut sleep: impl FnMut(u64)) -> bool {
    let start = now_ns();
    loop {
        if is_off() { return true; }
        if now_ns().saturating_sub(start) >= STOP_NS { return false; }
        sleep(STOP_LOOK_NS);
    }
}
