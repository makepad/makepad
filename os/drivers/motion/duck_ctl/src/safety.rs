//! Why the duck stops, and the watches that decide it.

use crate::config::{Config, ConfigError, PickupConfig, Servo, ServoConfig, FULL_PWM, SERVOS, TICK_S};
use crate::controller::PolicySlot;
use crate::policy::{sin_cos_turns, PolicyError};
use dxl2::{xl330, DxlError};
use lsm6dsv16x::math::sqrt_f32;

/// Why the torque is off, or was not turned on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Somebody wanted it.
    EStop,
    Fell,
    /// All attempts of the `StandUp` policy are used up.
    StandUpFailed,
    ServoLost(Servo),
    /// The servo reports a hardware error: overload, heat or a shorted winding, or its
    /// supply if that is to be within the rating.
    ServoAlert(Servo),
    /// Its torque is off although it should push: it was restarted, or lost power for a moment.
    ServoDropped(Servo),
    /// It heard nothing for too long and takes no goals.
    WatchdogTripped(Servo),
    TooHot(Servo),
    TooLowVoltage,
    TooHighVoltage(Servo),
    /// It does not take goals: it says so, or another goal is read back than was sent.
    GoalRefused(Servo, DxlError),
    /// It keeps its stiffness although the duck falls, or is about to get up by a policy that needs another.
    StaysStiff(Servo),
    ImuLost,
    Policy(PolicyError),
    /// It does not confirm that its torque is off, or its torque came on by itself.
    NotOff(Servo),
    /// It is not the servo that the map describes, so nothing was sent to it.
    WrongServo(Servo, &'static str),
    /// Its joint is outside its limits.
    OutOfRange(Servo),
    /// The fleet's goal check.
    NotAdmitted(DxlError),
    /// A step of the start-up failed at this servo.
    NotStarted(Servo, DxlError),
}

impl Fault {
    pub fn name(self) -> &'static str {
        match self {
            Self::EStop => "emergency_stop",
            Self::Fell => "fell",
            Self::StandUpFailed => "stand_up_failed",
            Self::ServoLost(_) => "servo_lost",
            Self::ServoAlert(_) => "servo_alert",
            Self::ServoDropped(_) => "servo_dropped",
            Self::WatchdogTripped(_) => "watchdog_tripped",
            Self::TooHot(_) => "too_hot",
            Self::TooLowVoltage => "too_low_voltage",
            Self::TooHighVoltage(_) => "too_high_voltage",
            Self::GoalRefused(..) => "goal_refused",
            Self::StaysStiff(_) => "stays_stiff",
            Self::ImuLost => "imu_lost",
            Self::Policy(_) => "policy_failed",
            Self::NotOff(_) => "not_off",
            Self::WrongServo(..) => "wrong_servo",
            Self::OutOfRange(_) => "out_of_range",
            Self::NotAdmitted(_) => "not_admitted",
            Self::NotStarted(..) => "not_started",
        }
    }

    pub fn servo(self) -> Option<Servo> {
        match self {
            Self::ServoLost(servo)
            | Self::ServoAlert(servo)
            | Self::ServoDropped(servo)
            | Self::WatchdogTripped(servo)
            | Self::TooHot(servo)
            | Self::TooHighVoltage(servo)
            | Self::GoalRefused(servo, _)
            | Self::StaysStiff(servo)
            | Self::NotOff(servo)
            | Self::WrongServo(servo, _)
            | Self::OutOfRange(servo)
            | Self::NotStarted(servo, _) => Some(servo),
            _ => None,
        }
    }
}

/// One servo as it last answered.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ServoReading {
    pub rad: f32,
    pub rad_s: f32,
    pub current_ma: f32,
    pub volts: f32,
    pub temp_c: u8,
    /// It reports a hardware error that is not benign.
    pub alert: bool,
    /// Steps in a row that it reported an error and did not say which.
    pub unexplained: u8,
    /// Steps since then.
    pub silent: u8,
}

/// What holds the duck back without stopping it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hold {
    #[default]
    None,
    Deadman,
    Hot,
    /// The servos' supply is weak.
    LowSupply,
    Skill,
    /// It cannot balance from where it is: `StandUp` first, or set it on its feet.
    NotUpright,
    /// It hangs limp in somebody's hand until it is set down.
    PickedUp,
}

impl Hold {
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Deadman => "deadman",
            Self::Hot => "hot",
            Self::LowSupply => "low_supply",
            Self::Skill => "skill",
            Self::NotUpright => "not_upright",
            Self::PickedUp => "picked_up",
        }
    }
}

/// The limits that every step is held to while there is torque.
#[derive(Clone, Copy, Debug)]
pub struct Governor {
    pub config: Config,
    sagging: u8,
}

impl Governor {
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        config.check()?;
        Ok(Self { config, sagging: 0 })
    }

    /// The first servo that must not push on. `starting` takes no silence at all.
    pub fn servos(&self, readings: &[ServoReading; SERVOS], starting: bool) -> Result<(), Fault> {
        let config = &self.config;
        for (servo, reading) in Servo::ALL.into_iter().zip(readings) {
            let patience = if starting { 1 } else { config.lost_ticks };
            if reading.silent >= patience {
                return Err(Fault::ServoLost(servo));
            }
            if reading.alert || reading.unexplained >= patience {
                return Err(Fault::ServoAlert(servo));
            }
            if reading.temp_c >= config.too_hot_c {
                return Err(Fault::TooHot(servo));
            }
            if reading.volts > config.servo_too_high_v {
                return Err(Fault::TooHighVoltage(servo));
            }
        }
        Ok(())
    }

    /// The supply at the weakest servo: a mean would hide it behind the others. A short sag under
    /// load is no fault, except before all of the load is on.
    pub fn supply(&mut self, readings: &[ServoReading; SERVOS], starting: bool) -> Result<(), Fault> {
        self.sagging = if lowest_v(readings) < self.config.servo_too_low_v { self.sagging.saturating_add(1) } else { 0 };
        if self.sagging >= if starting { 1 } else { self.config.sag_ticks } { Err(Fault::TooLowVoltage) } else { Ok(()) }
    }

    /// Whether the duck should only stand, by the hottest and the weakest servo.
    pub fn spares(&self, readings: &[ServoReading; SERVOS]) -> Hold {
        if readings.iter().any(|reading| reading.temp_c >= self.config.hot_c) {
            Hold::Hot
        } else if lowest_v(readings) < self.config.servo_low_v {
            Hold::LowSupply
        } else {
            Hold::None
        }
    }
}

/// The lowest supply that any servo last measured.
fn lowest_v(readings: &[ServoReading; SERVOS]) -> f32 {
    readings.iter().map(|reading| reading.volts).fold(f32::INFINITY, f32::min)
}

/// Gravity's z in the body's frame, a unit vector: -1 is level. Below this the duck is upright.
pub const UPRIGHT_Z: f32 = -0.9;
/// Past this it is down, whatever way it got there.
const DOWN_Z: f32 = -0.5;
const LOOKAHEAD_S: f32 = 0.3;
pub const fn ticks(seconds: f32) -> u16 {
    (seconds / TICK_S + 0.5) as u16
}

const FALLING_TICKS: u16 = ticks(0.06);
const DOWN_TICKS: u16 = ticks(0.2);
/// Upright for this long, the duck stands: from then on a fall is seen before it lands.
const ARM_TICKS: u16 = ticks(0.2);

/// Sees a fall coming while the duck balances.
#[derive(Clone, Copy, Debug, Default)]
pub struct FallGuard {
    upright: u16,
    falling: u16,
    down: u16,
}

impl FallGuard {
    /// Whether the duck has stood since the last reset.
    pub fn armed(&self) -> bool {
        self.upright >= ARM_TICKS
    }

    /// Takes one step's gravity and turning rate, both in the body's frame. True for a fall: one
    /// that is under way, or a duck that lies already.
    pub fn update(&mut self, gravity: [f32; 3], gyro: [f32; 3]) -> bool {
        let counted = |count: u16, holds: bool| if holds { count.saturating_add(1) } else { 0 };
        let z = gravity[2];
        // Gravity turns against the body: its rate is -(gyro x gravity).
        let rate = gyro[1] * gravity[0] - gyro[0] * gravity[1];
        let tipping = z > UPRIGHT_Z && rate > 0.0 && z + LOOKAHEAD_S * rate > DOWN_Z;
        if !self.armed() {
            self.upright = counted(self.upright, z < UPRIGHT_Z);
        }
        self.falling = counted(self.falling, self.armed() && tipping);
        self.down = counted(self.down, z > DOWN_Z);
        self.falling >= FALLING_TICKS || self.down >= DOWN_TICKS
    }
}

pub(crate) fn length(v: [f32; 3]) -> f32 {
    sqrt_f32(v.iter().map(|v| v * v).sum())
}

/// An XL330-M288 on 5 V, by its data sheet: torque at stall, N m, and speed without load, rad/s.
const STALL_NM: f32 = 0.52;
const RATED_SUPPLY_V: f32 = 5.0;
const NO_LOAD_RAD_S: f32 = 103.0 * core::f32::consts::TAU / 60.0;
/// The share of full PWM for each rad of error and unit of P gain.
const DUTY_PER_RAD: f32 = xl330::STEPS_PER_TURN as f32 / core::f32::consts::TAU / 128.0 / FULL_PWM as f32;
/// ESTIMATE. The rotor's inertia at the horn, kg m^2. Most of what swings a leg in the air goes into it.
const ROTOR_KG_M2: f32 = 1.5e-3;
/// From hip to knee and from knee to ankle with the joints at zero: forward and up, m.
const THIGH_M: [f32; 2] = [-0.0358, -0.022];
const SHANK_M: [f32; 2] = [0.0, -0.042];
/// Keeps the force finite for a straight leg, m^2. It takes from every other force too.
const DAMPING_M2: f32 = 1e-3;
const LEGS: [[Servo; 3]; 2] = [[Servo::LeftHipPitch, Servo::LeftKnee, Servo::LeftAnkle], [Servo::RightHipPitch, Servo::RightKnee, Servo::RightAnkle]];

/// The speeds of [`LEGS`], in units of [`SPEED_RAD_S`].
pub type LegSpeeds = [[i8; 3]; 2];
const SPEED_RAD_S: f32 = 0.1;

fn leg_speeds(readings: &[ServoReading; SERVOS]) -> LegSpeeds {
    LEGS.map(|leg| leg.map(|servo| (readings[servo as usize].rad_s / SPEED_RAD_S) as i8))
}

/// What moves the legs in one step, by [`Servo`].
pub struct LegDrive<'a> {
    pub readings: &'a [ServoReading; SERVOS],
    /// The goals and gains that the servos had when they were read.
    pub goals: &'a [f32; SERVOS],
    pub gains: &'a [u16; SERVOS],
    pub supply_v: f32,
}

/// What both feet press on the floor, N, by the torque of the hips, knees and ankles: about 2.8 N for a duck that stands,
/// and less than nothing where the feet hang from the legs. A single step says little while the legs move.
///
/// The torque follows from the error that a servo sees, not from its current: that is measured at the supply, has no
/// useful sign, and is no lower while the legs flail.
pub fn feet_load(drive: &LegDrive, before: &LegSpeeds, gravity: [f32; 3]) -> f32 {
    let torque = |servo: Servo, before: i8, sign: f32| {
        let (i, reading) = (servo as usize, &drive.readings[servo as usize]);
        let duty = (f32::from(drive.gains[i]) * DUTY_PER_RAD * (drive.goals[i] - reading.rad)).clamp(-1.0, 1.0);
        let motor = STALL_NM * (duty * drive.supply_v / RATED_SUPPLY_V - reading.rad_s / NO_LOAD_RAD_S);
        sign * (motor - ROTOR_KG_M2 * (reading.rad_s - f32::from(before) * SPEED_RAD_S) / TICK_S)
    };
    // About the body's y.
    let turned = |rad: f32, [x, z]: [f32; 2]| {
        let (sine, cosine) = sin_cos_turns(rad / core::f32::consts::TAU);
        [cosine * x + sine * z, cosine * z - sine * x]
    };
    let mut load = 0.0;
    for (([hip, knee, ankle], before), side) in LEGS.into_iter().zip(before).zip([1.0, -1.0]) {
        // The knee turns against the hip and the ankle, and the right leg against the left.
        let [at_hip, at_knee, at_ankle] = [torque(hip, before[0], side), torque(knee, before[1], -side), torque(ankle, before[2], side)];
        let (thigh_rad, knee_rad) = (side * drive.readings[hip as usize].rad, -side * drive.readings[knee as usize].rad);
        let (thigh, shank) = (turned(thigh_rad, THIGH_M), turned(thigh_rad + knee_rad, SHANK_M));
        // The force at the ankle that the torques along each bone hold up: two equations, by damped least squares.
        let arms = [[shank[1], -shank[0]], [thigh[1], -thigh[0]]];
        let sum = |i: usize, j: usize| arms[0][i] * arms[0][j] + arms[1][i] * arms[1][j];
        let (xx, xz, zz) = (sum(0, 0) + DAMPING_M2, sum(0, 1), sum(1, 1) + DAMPING_M2);
        let scale = 1.0 / (xx * zz - xz * xz);
        let along = [at_ankle - at_knee, at_knee - at_hip];
        let [x, z] = [0, 1].map(|axis| arms[0][axis] * along[0] + arms[1][axis] * along[1]);
        load -= ((x * zz - z * xz) * gravity[0] + (z * xx - x * xz) * gravity[2]) * scale;
    }
    load
}

/// A policy whose legs hang free swings them for so long before it is made to yield, if the duck does not stand:
/// getting up it waves them too. Then it shows whether the floor holds the duck.
const WAVING_TICKS: u8 = ticks(1.0) as u8;
/// The dip of the ground pick is as fast as a flail, but shorter.
const DIPPING_TICKS: u8 = ticks(0.3) as u8;
/// Legs that carry nothing for so long are off the floor even if they are calm, unless the duck is at rest: friction
/// can hide the load of a stand.
const HANGING_TICKS: u8 = ticks(1.5) as u8;
/// A body that is carried feels this much of its weight at least, g. One that is knocked over hops with free legs, but
/// feels less.
const CARRIED_G: f32 = 0.8;
/// How far from 1 g something at rest may feel.
const REST_G: f32 = 0.06;
/// Steps that the duck is to be still for before it takes its torque on request.
const STEADY_TICKS: u8 = ticks(0.1) as u8;
/// How fast it may turn then, rad/s, and how far from 1 g it may feel. A table that shakes, or a calm hand, does.
const STEADY_RAD_S: f32 = 1.0;
const STEADY_G: f32 = 0.2;

/// Tells a duck in a hand from one on the floor. While a policy moves the legs it looks at what they carry and how fast
/// they swing; without that, at the IMU alone.
#[derive(Clone, Copy, Debug, Default)]
pub struct PickupGuard {
    /// The legs' load and mean speed and the body's weight, averaged.
    legs: [f32; 3],
    /// In the step before.
    speeds: LegSpeeds,
    /// How many steps are in the average.
    filled: u8,
    /// Steps in a row with legs that wave, with legs that hang, at rest, and about still.
    waving: u8,
    hanging: u8,
    rest: u8,
    steady: u8,
    is_picked_up: bool,
}
const _: () = assert!(size_of::<PickupGuard>() <= 24 && !core::mem::needs_drop::<PickupGuard>());

fn counted(count: u8, holds: bool) -> u8 {
    if holds { count.saturating_add(1) } else { 0 }
}

impl PickupGuard {
    pub fn is_picked_up(&self) -> bool {
        self.is_picked_up
    }

    pub fn pick_up(&mut self) {
        *self = Self { is_picked_up: true, ..Self::default() };
    }

    pub fn set_down(&mut self) {
        self.is_picked_up = false;
    }

    /// Another policy starts from rest.
    pub fn forget_legs(&mut self) {
        (self.filled, self.waving, self.hanging) = (0, 0, 0);
    }

    /// The legs' load, N, and speed, rad/s, and the body's weight, g, averaged: for whoever tunes the thresholds.
    pub fn legs(&self) -> [f32; 3] {
        self.legs
    }

    /// Takes one step of a policy, after [`Self::watch_body`]. True if the duck is in a hand.
    pub fn watch_legs(&mut self, config: &PickupConfig, slot: PolicySlot, drive: &LegDrive, gravity: [f32; 3], feels_g: f32) -> bool {
        const LEG_JOINTS: usize = Servo::RightAnkle as usize + 1;
        let speed = drive.readings[..LEG_JOINTS].iter().map(|reading| reading.rad_s.abs()).sum::<f32>() / LEG_JOINTS as f32;
        let speeds = leg_speeds(drive.readings);
        let before = if self.filled == 0 { speeds } else { self.speeds };
        self.speeds = speeds;
        let load = feet_load(drive, &before, gravity);
        self.filled = self.filled.saturating_add(1);
        // The mean of the first steps, and then one that forgets as fast as one over so many.
        let share = (1.0 / f32::from(self.filled)).max(2.0 / (f32::from(config.ticks) + 1.0));
        // A landing makes up for no hop.
        for (mean, now) in self.legs.iter_mut().zip([load, speed, feels_g.min(1.0)]) {
            *mean = if self.filled == 1 { now } else { *mean + (now - *mean) * share };
        }
        if self.filled < config.ticks {
            return false;
        }
        let [load, speed, weight] = self.legs;
        self.waving = counted(self.waving, load < config.unloaded_n && speed > config.swinging_rad_s && weight > CARRIED_G);
        self.hanging = counted(self.hanging, load < config.unloaded_n && self.rest == 0);
        match slot {
            // Down on the floor they do the same. See `waves`.
            PolicySlot::StandUp => false,
            PolicySlot::SitToggle => self.waves(),
            PolicySlot::GroundPick => self.waving >= DIPPING_TICKS,
            _ => self.waving > 0 || self.hanging >= HANGING_TICKS,
        }
    }

    /// Whether it is time to yield and see what holds the duck.
    pub fn waves(&self) -> bool {
        self.waving >= WAVING_TICKS
    }

    /// Takes how fast the body turns in one step, rad/s, and what it feels, g. `None` is not at rest.
    pub fn watch_body(&mut self, config: &PickupConfig, motion: Option<[f32; 2]>) {
        let holds = |rad_s: f32, g: f32| motion.is_some_and(|[turns, feels]| turns < rad_s && (feels - 1.0).abs() < g);
        self.rest = counted(self.rest, holds(config.rest_rad_s, REST_G));
        self.steady = counted(self.steady, holds(STEADY_RAD_S, STEADY_G));
    }

    /// Whether something firm has held the duck for so many steps.
    pub fn has_rested(&self, ticks: u8) -> bool {
        self.rest >= ticks
    }

    /// Still enough for somebody to ask for torque.
    pub fn is_steady(&self) -> bool {
        self.steady >= STEADY_TICKS
    }
}

/// How far a joint may be found outside its limits when the torque comes on.
const START_TOLERANCE_RAD: f32 = 0.1;

/// A joint's first goal: where it is, even a little outside its limits. A nearer goal inside them
/// would be a jump; the way to the standing pose brings it back in.
pub fn start_goal(servo: Servo, place: &ServoConfig, at: f32) -> Result<f32, Fault> {
    let nearest = at.clamp(place.min_rad, place.max_rad);
    // Also false for NaN.
    if (at - nearest).abs() <= START_TOLERANCE_RAD { Ok(at) } else { Err(Fault::OutOfRange(servo)) }
}
