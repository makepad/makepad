//! Core 1: one 50 Hz step after another, and every reason to stop that needs no other core.

use crate::bridge::{Command, MotionEnd, Snapshot, COMMANDS};
use crate::face_reflex::to_frame;
use ::face_reflex::{ActiveSpeakerReflex, ReflexConfig};
use duck_ctl::config::{ConfigError, STANDING};
use duck_ctl::wire::{Message, RobotState, ShortStr, WireMode, STATE_FRAME};
use duck_ctl::{Config, DuckController, DxlBodyImu, Fault, ImuSample, LsmBodyImu, Servo, ServoMap};
use dxl2::{BusPolicy, BusReader, DxlBus, HalfDuplexSerial};
use lsm6dsv16x::I2cRegBus;

/// Without a drive command for so long a walk ends, and the duck goes on standing. A configuration can
/// shorten that. A command that waited for longer is refused. Silence alone takes no torque: a duck
/// whose driver is gone stays as it is, and every other stop still works.
pub const LINK_DEADMAN_US: u64 = 250_000;
/// The SoC's temperature, in thousandths of a degree, that stops the duck, and the one below which
/// it counts as cooled.
pub const CRITICAL_MC: i32 = 115_000;
pub const COOLED_MC: i32 = 105_000;

/// What the board measures for a step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Senses {
    /// The stop button. One that cannot be read counts as pressed.
    pub button_down: bool,
    pub soc_temp_mc: Option<i32>,
}

/// The board around the servos, which core 1 owns as well.
pub trait MotionBoard {
    fn sense(&mut self, now_us: u64) -> Senses;
}

/// Where the body's attitude comes from.
pub trait BodyImu {
    /// The newest sample there is, old or not. `servo_bus` is for an IMU on that bus, and is not there
    /// while the bus must fall silent for a stop.
    fn poll<S: HalfDuplexSerial>(&mut self, servo_bus: Option<BusReader<S>>, now_us: u64) -> Option<ImuSample>;
}

/// No IMU, or none whose mounting is proven. The controller then holds poses, and refuses to balance or to
/// get up.
pub struct NoBodyImu;
impl BodyImu for NoBodyImu {
    fn poll<S: HalfDuplexSerial>(&mut self, _: Option<BusReader<S>>, _: u64) -> Option<ImuSample> {
        None
    }
}

/// The body's IMU behind the `imu_to_dxl` board. A read of its own, as the servos' Sync Read goes past
/// the board's registers.
impl BodyImu for DxlBodyImu {
    fn poll<S: HalfDuplexSerial>(&mut self, servo_bus: Option<BusReader<S>>, now_us: u64) -> Option<ImuSample> {
        DxlBodyImu::poll(self, &mut servo_bus?, now_us).ok().flatten()
    }
}

/// An LSM6DSV16X on the body, and the bus that it is on.
pub struct BodyImuOn<B> {
    pub imu: LsmBodyImu,
    pub bus: B,
}
impl<B: I2cRegBus> BodyImu for BodyImuOn<B> {
    fn poll<S: HalfDuplexSerial>(&mut self, _: Option<BusReader<S>>, now_us: u64) -> Option<ImuSample> {
        // Nothing after an error: the last sample grows too old by itself, and that stops the duck.
        self.imu.poll(&mut self.bus, now_us).ok().flatten()
    }
}

/// The controller with everything that can stop it.
///
/// Torque only ever comes on through [`DuckController`]'s start, which first reads every servo's
/// supply with torque off and refuses one outside its limits.
pub struct MotionCore<'a, S, I, B> {
    duck: DuckController<'a, S>,
    imu: I,
    board: B,
    end: MotionEnd<'a>,
    /// Stops of the other core that were carried out.
    stops: u32,
    /// All stops that were carried out, and how many there were when every servo last confirmed that
    /// its torque was off.
    stop_count: u32,
    stop_seen: u32,
    button_down: bool,
    overheated: bool,
    /// What this core stopped the duck for, until it starts again.
    cause: Option<&'static str>,
    reflex: ActiveSpeakerReflex,
    /// The duck stood or held itself after the last step, and no skill ran: only then the reflex has the head.
    is_calm: bool,
    /// The head is where the reflex, and not the driver, has turned it.
    reflex_has_head: bool,
}

impl<'a, S: HalfDuplexSerial, I: BodyImu, B: MotionBoard> MotionCore<'a, S, I, B> {
    /// Gives the board back with an error. `imu_to_dxl` shares the bus with the servos and nobody knows
    /// what it makes of a broadcast write, so there is none, whatever policy `bus` came with: every
    /// write, a stop's too, names one servo.
    pub fn new(mut bus: DxlBus<S>, map: ServoMap, config: Config, imu: I, board: B, end: MotionEnd<'a>) -> Result<Self, (ConfigError, B)> {
        bus.config.policy = BusPolicy::SharedBusConservative;
        let config = Config { deadman_us: config.deadman_us.min(LINK_DEADMAN_US), ..config };
        let duck = match DuckController::new(bus, map, config) {
            Ok(duck) => duck,
            Err(error) => return Err((error, board)),
        };
        Ok(Self { duck, imu, board, end, stops: 0, stop_count: 0, stop_seen: 0, button_down: false, overheated: false, cause: None,
            reflex: ActiveSpeakerReflex::new(ReflexConfig::default()), is_calm: false, reflex_has_head: false })
    }

    /// For [`crate::PolicyStore::install`], before the first step.
    pub fn duck(&mut self) -> &mut DuckController<'a, S> {
        &mut self.duck
    }

    /// Gives the board back, for a core that never started.
    pub fn into_board(self) -> B {
        self.board
    }

    /// One step, every 20 ms. `clock` tells the time that the other core goes by too, in us.
    pub fn tick(&mut self, clock: impl Fn() -> u64) {
        let now_us = clock();
        let senses = self.board.sense(now_us);
        self.watch(now_us, senses);
        self.take_stop(now_us);
        for _ in 0..COMMANDS {
            let Some(command) = self.end.pop() else { break };
            // It may have come after a stop that the look above was too early for.
            self.take_stop(now_us);
            // A release before it may have taken half a step.
            if !self.obey(clock(), &command) {
                self.end.refuse(command.message.kind());
            }
        }
        self.take_stop(now_us);
        self.turn_head(clock());
        let sample = self.imu.poll(self.duck.bus_reader(), clock());
        self.duck.tick(clock(), sample);
        self.report(now_us, senses.soc_temp_mc);
    }

    /// The button and the temperature. Each stops the duck once, and keeps it from starting for as
    /// long as it lasts.
    fn watch(&mut self, now_us: u64, senses: Senses) {
        let limit = if self.overheated { COOLED_MC } else { CRITICAL_MC };
        // An unknown temperature changes nothing.
        let overheated = senses.soc_temp_mc.map_or(self.overheated, |temp| temp >= limit);
        for (before, now, cause) in [(self.button_down, senses.button_down, "face_button"), (self.overheated, overheated, "soc_too_hot")] {
            if now && !before {
                self.stop(now_us);
                self.cause = Some(cause);
            }
        }
        (self.button_down, self.overheated) = (senses.button_down, overheated);
    }

    fn take_stop(&mut self, now_us: u64) {
        let stops = self.end.stops();
        if stops != self.stops {
            self.stops = stops;
            self.stop(now_us);
        }
    }

    fn stop(&mut self, now_us: u64) {
        self.stop_count = self.stop_count.wrapping_add(1);
        // A stop is never refused.
        _ = self.duck.command(now_us, &Message::EStop);
    }

    /// Whether the command was carried out.
    fn obey(&mut self, now_us: u64, command: &Command) -> bool {
        let stale = now_us.saturating_sub(command.at_us) > LINK_DEADMAN_US;
        let held = self.button_down || self.overheated;
        // A release takes torque away, so it is right at any time.
        if command.message != Message::Relax && (command.stop_seen != self.stop_count || stale || held) {
            return false;
        }
        let now_ms = to_ms(now_us);
        if command.message == Message::WakeScan {
            // It would stay without effect. While the driver has the head, the search waits.
            let can = self.is_calm && self.reflex.can_see(now_ms);
            if can {
                self.reflex.on_wake_word(now_ms);
            }
            return can;
        }
        let is_done = self.duck.command(command.at_us, &command.message).is_ok();
        match command.message {
            // Whoever drives repeats it, also to stand still. And a beak that speaks goes on looking at somebody.
            Message::Drive([0.0, 0.0, 0.0]) | Message::Beak(_) => {}
            _ if !is_done => {}
            message => {
                self.reflex.yield_to_manual(now_ms);
                // That is where the driver wants it, and it stays there.
                self.reflex_has_head &= !matches!(message, Message::Head(_));
            }
        }
        is_done
    }

    /// The reflex's step. It asks for the head as a driver would, so the controller's limits hold, and it never asks
    /// for anything else.
    fn turn_head(&mut self, now_us: u64) {
        let now_ms = to_ms(now_us);
        if let Some(seen) = self.end.take_sight() {
            self.reflex.observe(&seen);
        }
        if !self.is_calm {
            self.reflex.yield_to_manual(now_ms);
        }
        let [yaw, pitch] = [Servo::HeadYaw, Servo::HeadPitch].map(|servo| (self.duck.readings()[servo as usize], STANDING[servo as usize]));
        self.end.tell_head_speed(yaw.0.rad_s.abs().max(pitch.0.rad_s.abs()));
        let head = match self.reflex.step(now_ms, [yaw, pitch].map(|(reading, rest)| reading.rad - rest)) {
            Some(head) => head,
            // It has just let go of the head, which goes back to the middle.
            None if self.reflex_has_head => [0.0; 4],
            None => return,
        };
        let is_done = self.duck.command(now_us, &Message::Head(head)).is_ok();
        self.reflex_has_head = is_done && head != [0.0; 4];
        if !is_done {
            self.reflex.yield_to_manual(now_ms);
        }
    }

    fn report(&mut self, now_us: u64, soc_temp_mc: Option<i32>) {
        if self.duck.fault() != Some(Fault::EStop) {
            self.cause = None;
        }
        if self.duck.is_off() {
            self.stop_seen = self.stop_count;
        }
        self.end.settle(self.stops, self.duck.is_off() && !self.duck.wants_torque());
        let mut state = self.duck.robot_state();
        self.is_calm = is_calm(&state);
        // The wire has one voltage. This is the servos' supply, which they measure themselves.
        state.battery_v = self.duck.supply_v();
        state.cpu_temp_c = soc_temp_mc.map_or(0.0, |temp| temp as f32 / 1000.0);
        // That some servo does not confirm the stop matters more than what it was for.
        if let Some(cause) = self.cause.filter(|_| self.duck.is_off()) {
            state.telemetry.limited_by = ShortStr::of(cause);
        }
        let volts = self.duck.readings().map(|reading| (reading.silent == 0 && reading.volts > 0.0).then_some(reading.volts));
        let mut snapshot = Snapshot { state: [0; STATE_FRAME], reflex: to_frame(&self.reflex.status()), at_us: now_us, stop_seen: self.stop_seen, volts, soc_temp_mc };
        // Every number in it is made from registers, so it is finite and fits. If one ever is not,
        // the other core sees the state grow old, and refuses to pass commands on.
        if Message::State(state).encode_into(&mut snapshot.state).is_ok() {
            self.end.publish(&snapshot);
        }
    }
}

/// The reflex's clock. It wraps.
fn to_ms(us: u64) -> u32 {
    (us / 1000) as u32
}

/// Nothing but the walking or the standing policy drives, or none, and the duck goes nowhere. By the mode's name: the
/// wire has no slot for `StandUp`, whose mode is `Stand` too.
fn is_calm(state: &RobotState) -> bool {
    matches!(state.mode, WireMode::Idle | WireMode::Stand) && matches!(state.telemetry.policy_mode.as_str(), "held" | "stand" | "walk")
}
