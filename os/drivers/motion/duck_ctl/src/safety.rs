//! Why the duck stops, and the watches that decide it.

use crate::config::{Config, ConfigError, Servo, ServoConfig, SERVOS, TICK_S};
use crate::policy::PolicyError;
use dxl2::DxlError;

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
/// Turning slower than this, in rad/s, is lying still.
const STILL_RAD_S: f32 = 1.0;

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

pub fn is_still(gyro: [f32; 3]) -> bool {
    gyro.iter().map(|v| v * v).sum::<f32>() < STILL_RAD_S * STILL_RAD_S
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
