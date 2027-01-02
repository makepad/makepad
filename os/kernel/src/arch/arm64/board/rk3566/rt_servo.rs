//! The MicroDuck's servo loop, 50 Hz on a core of its own: rk3566.microduck-face-board-v1 "Servo
//! bus" and rk3566.microduck-peripherals "Safe start and stop".
//!
//! It starts with torque off and turns it on only when told to, one servo per tick, with every
//! servo's goal where the servo already is. The first reason to stop turns torque off at once and
//! stays until the other core clears it. During a boot trial nothing is sent at all.
//!
//! `imu_to_dxl` shares the bus and its registers are unknown, so every write names one servo. The
//! bus driver has no broadcast Write, Reboot or Factory Reset to send.
//!
//! DOD budget:
//! - Layout: fixed arrays for `MAX_JOINTS` servos; both mailboxes carry flat words.
//! - Alloc/lock: none in a tick. The mailboxes are wait-free.
//! - Reuse: `dxl2` for every packet, `Debounce` for the button.
//! - Forbid: queues of commands, waits without a bound, catching up on missed ticks.
#![forbid(unsafe_code)]

use super::{face_button::{Debounce, Press}, head_bus::ImuSample, mailbox::{Mailbox, Publisher, Subscriber}, thermal_fan};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use dxl2::{xl330, BusConfig, DxlBus, DxlError, HalfDuplexSerial, Status, SyncReadKind};

pub const PERIOD_NS: u64 = 20_000_000;
/// Torque stays on for so long without a new command.
pub const DEADMAN_NS: u64 = 250_000_000;
/// So many ticks in a row with a fault on the servo bus stop the robot. The stock system loses
/// single replies and goes on.
pub const BUS_FAULT_TICKS: u32 = 5;
/// The servo's own stop after 100 ms without a packet, in its units of 20 ms.
const SERVO_WATCHDOG: u8 = 5;
/// After so many tries in a row, a servo that does not confirm torque off is asked once a second.
const OFF_TRIES: u32 = 5;
const OFF_RETRY_TICKS: u32 = 50;
/// All of a servo's PWM.
const MAX_PWM: u16 = 885;
/// The errors that must turn a servo's motor off, its default: supply voltage, overheating,
/// electrical shock and overload.
const SHUTDOWN: u8 = 0x35;

pub const MAX_JOINTS: usize = 16;

/// One servo and the range its goals are kept in, in steps of 4096 per turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Joint {
    pub id: u8,
    pub min: i32,
    pub max: i32,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    joints: [Joint; MAX_JOINTS],
    ids: [u8; MAX_JOINTS],
    count: usize,
    pub bus: BusConfig,
    /// `Fast` needs firmware 46 or later in every servo.
    pub read: SyncReadKind,
    /// The highest PWM a servo may use, 1 to 885 for all of it. About a fifth at first.
    pub goal_pwm: u16,
    /// The Return Delay Time every servo must have, in 2 us. With the default of 250 a tick does
    /// not fit its period.
    pub return_delay: u8,
}

impl Config {
    /// The servos of the robot. No ID is assumed: a wrong one could be `imu_to_dxl`'s. `None` for
    /// no servo, too many, an ID twice, one that is no device's, or a range outside one turn.
    pub fn new(joints: &[Joint]) -> Option<Self> {
        let mut config = Self { joints: [Joint::default(); MAX_JOINTS], ids: [0; MAX_JOINTS], count: joints.len(),
            bus: BusConfig::default(), read: SyncReadKind::Separate, goal_pwm: 200, return_delay: 0 };
        if joints.is_empty() || joints.len() > MAX_JOINTS { return None; }
        for (i, joint) in joints.iter().enumerate() {
            let range = 0..xl330::STEPS_PER_TURN;
            if joint.id > dxl2::MAX_ID || joints[..i].iter().any(|j| j.id == joint.id) { return None; }
            if joint.min > joint.max || !range.contains(&joint.min) || !range.contains(&joint.max) { return None; }
            (config.joints[i], config.ids[i]) = (*joint, joint.id);
        }
        Some(config)
    }
}

/// What core 0 wants, sent again well within `DEADMAN_NS` while torque is on.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RtCommand {
    /// Forward and sideways in m/s, turn in rad/s.
    pub motion: [f32; 3],
    pub skill: u16,
    pub torque: bool,
    pub estop: bool,
    /// The `RtTelemetry::stop_gen` this command answers. It clears that stop, and no later one, if
    /// it wants neither torque nor a stop, torque is confirmed off and the reason is gone.
    pub clear_stop: u32,
    pub camera_light: bool,
    /// When it was sent. `CommandSender` fills it in.
    pub published_ns: u64,
}

const COMMAND_WORDS: usize = 7;

impl RtCommand {
    pub fn to_words(&self) -> [u32; COMMAND_WORDS] {
        let [x, y, turn] = self.motion.map(f32::to_bits);
        let flags = u32::from(self.torque) | u32::from(self.estop) << 1 | u32::from(self.camera_light) << 2;
        [flags | u32::from(self.skill) << 16, x, y, turn, self.published_ns as u32, (self.published_ns >> 32) as u32, self.clear_stop]
    }

    pub fn from_words([flags, x, y, turn, sent, sent_high, clear_stop]: [u32; COMMAND_WORDS]) -> Self {
        Self { motion: [x, y, turn].map(f32::from_bits), skill: (flags >> 16) as u16, torque: flags & 1 != 0, estop: flags & 2 != 0,
            clear_stop, camera_light: flags & 4 != 0,
            published_ns: u64::from(sent) | u64::from(sent_high) << 32 }
    }
}

/// The way for commands. Only the newest one waits here, but a stop is also counted, so that no
/// later command can hide it.
#[derive(Default)]
pub struct CommandLine {
    newest: Mailbox<COMMAND_WORDS>,
    estops: AtomicU32,
}

pub struct CommandSender<'a> {
    newest: Publisher<'a, COMMAND_WORDS>,
    estops: &'a AtomicU32,
}

pub struct CommandReceiver<'a> {
    newest: Subscriber<'a, COMMAND_WORDS>,
    estops: &'a AtomicU32,
    seen: u32,
}

/// What came since the last tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Received {
    pub command: Option<RtCommand>,
    /// A stop was commanded, whatever `command` says.
    pub estop: bool,
}

impl CommandLine {
    /// Its two ends, the only ones.
    pub fn split(&mut self) -> (CommandSender<'_>, CommandReceiver<'_>) {
        let seen = *self.estops.get_mut();
        let ((tx, rx), estops) = (self.newest.split(), &self.estops);
        (CommandSender { newest: tx, estops }, CommandReceiver { newest: rx, estops, seen })
    }
}

impl CommandSender<'_> {
    /// Replaces a command that was not taken yet, but never a stop.
    pub fn send(&mut self, command: &RtCommand, now_ns: u64) {
        // Counted first: whoever takes this command or a later one sees the count.
        if command.estop { self.estops.fetch_add(1, Ordering::Release); }
        self.newest.publish(&RtCommand { published_ns: now_ns, ..*command }.to_words());
    }
}

impl CommandReceiver<'_> {
    pub fn take(&mut self) -> Received {
        let command = self.newest.take().map(RtCommand::from_words);
        let estops = self.estops.load(Ordering::Acquire);
        Received { command, estop: core::mem::replace(&mut self.seen, estops) != estops }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    #[default]
    Disarmed = 0,
    /// Servos are checked, then turned on one by one.
    Arming = 1,
    Armed = 2,
}

/// The first reason of a stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StopReason {
    Commanded = 1,
    Button = 2,
    Overheated = 3,
    /// No command came for `DEADMAN_NS`.
    Deadman = 4,
    BusFaults = 5,
    /// A servo was not as it must be before its torque goes on.
    ArmingFailed = 6,
    /// A servo reports a hardware error, for which it may have turned itself off.
    ServoError = 7,
}

impl StopReason {
    fn from_word(word: u32) -> Option<Self> {
        [Self::Commanded, Self::Button, Self::Overheated, Self::Deadman, Self::BusFaults, Self::ArmingFailed, Self::ServoError]
            .into_iter().find(|&r| r as u32 == word & 0xff)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServoState {
    pub position: i32,
    /// In °C, read in turn, one servo per tick.
    pub temp_c: u8,
    /// Hardware Error Status, read along with it.
    pub hardware_error: u8,
    /// Transfers that failed since the start.
    pub faults: u16,
}

/// What the loop knows, sent every tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RtTelemetry {
    pub ticks: u32,
    /// How late the last tick began, and the latest of all.
    pub jitter_us: u32,
    pub max_jitter_us: u32,
    /// Deadlines that passed while the tick before still ran.
    pub overruns: u32,
    pub state: State,
    pub stop: Option<StopReason>,
    /// Counts the stops, also those that come while one is latched. 0 before the first.
    pub stop_gen: u32,
    /// Every servo's torque was read back as off, and arming has not begun since.
    pub torque_off: bool,
    pub button_pressed: bool,
    pub short_presses: u16,
    pub long_presses: u16,
    pub soc_temp_mc: Option<i32>,
    pub head_imu: Option<ImuSample>,
    pub servo_count: u8,
    pub servos: [ServoState; MAX_JOINTS],
}

const IMU_AT: usize = 8;
const SERVOS_AT: usize = IMU_AT + 7;
pub const TELEMETRY_WORDS: usize = SERVOS_AT + 2 * MAX_JOINTS;

impl RtTelemetry {
    pub fn to_words(&self) -> [u32; TELEMETRY_WORDS] {
        let mut words = [0; TELEMETRY_WORDS];
        let flag = |on, bit: u32| u32::from(on) << bit;
        words[..IMU_AT].copy_from_slice(&[self.ticks, self.jitter_us, self.max_jitter_us, self.overruns,
            self.state as u32 | self.stop.map_or(0, |r| r as u32) << 8 | u32::from(self.servo_count) << 16 | flag(self.torque_off, 24)
                | flag(self.button_pressed, 25) | flag(self.soc_temp_mc.is_some(), 26) | flag(self.head_imu.is_some(), 27),
            u32::from(self.short_presses) | u32::from(self.long_presses) << 16, self.soc_temp_mc.unwrap_or(0) as u32, self.stop_gen]);
        let imu = self.head_imu.unwrap_or_default();
        for (word, value) in words[IMU_AT..SERVOS_AT].iter_mut().zip(imu.rotation.iter().chain(&imu.gyro)) { *word = value.to_bits(); }
        for (pair, s) in words[SERVOS_AT..].chunks_exact_mut(2).zip(&self.servos) {
            pair.copy_from_slice(&[s.position as u32, u32::from(s.temp_c) | u32::from(s.hardware_error) << 8 | u32::from(s.faults) << 16]);
        }
        words
    }

    pub fn from_words(words: &[u32; TELEMETRY_WORDS]) -> Self {
        let (flags, real) = (words[4], |i: usize| f32::from_bits(words[IMU_AT + i]));
        let imu = ImuSample { rotation: core::array::from_fn(real), gyro: core::array::from_fn(|i| real(4 + i)) };
        Self {
            ticks: words[0], jitter_us: words[1], max_jitter_us: words[2], overruns: words[3],
            state: match flags & 0xff { 1 => State::Arming, 2 => State::Armed, _ => State::Disarmed },
            stop: StopReason::from_word(flags >> 8),
            stop_gen: words[7],
            torque_off: flags >> 24 & 1 != 0,
            button_pressed: flags >> 25 & 1 != 0,
            short_presses: words[5] as u16,
            long_presses: (words[5] >> 16) as u16,
            soc_temp_mc: (flags >> 26 & 1 != 0).then_some(words[6] as i32),
            head_imu: (flags >> 27 & 1 != 0).then_some(imu),
            servo_count: (flags >> 16) as u8,
            servos: core::array::from_fn(|i| {
                let (position, rest) = (words[SERVOS_AT + 2 * i] as i32, words[SERVOS_AT + 2 * i + 1]);
                ServoState { position, temp_c: rest as u8, hardware_error: (rest >> 8) as u8, faults: (rest >> 16) as u16 }
            }),
        }
    }
}

/// Ticks on a fixed grid. One that comes late moves no later one, and missed ones are dropped: the
/// next is always still to come. The clock may wrap.
#[derive(Clone, Copy, Debug)]
pub struct Cadence {
    /// When the next tick is due.
    pub next_ns: u64,
    pub jitter_us: u32,
    pub max_jitter_us: u32,
    pub overruns: u32,
}

impl Cadence {
    pub fn new(now_ns: u64) -> Self { Self { next_ns: now_ns.wrapping_add(PERIOD_NS), jitter_us: 0, max_jitter_us: 0, overruns: 0 } }

    /// How long the next tick has been due, `None` before that.
    fn late(&self, now_ns: u64) -> Option<u64> { u64::try_from(now_ns.wrapping_sub(self.next_ns) as i64).ok() }

    pub fn is_due(&self, now_ns: u64) -> bool { self.late(now_ns).is_some() }

    pub fn begin(&mut self, now_ns: u64) {
        let late = self.late(now_ns).unwrap_or(0);
        self.jitter_us = u32::try_from(late / 1000).unwrap_or(u32::MAX);
        self.max_jitter_us = self.max_jitter_us.max(self.jitter_us);
        let dropped = late / PERIOD_NS;
        self.advance(dropped + 1);
        self.count(dropped);
    }

    /// Drops the deadlines that passed while the tick ran, so that none is made up for.
    pub fn end(&mut self, now_ns: u64) {
        let Some(late) = self.late(now_ns) else { return };
        let missed = late / PERIOD_NS + 1;
        self.advance(missed);
        self.count(missed);
    }

    /// `periods` come from `late`, so their length fits.
    fn advance(&mut self, periods: u64) { self.next_ns = self.next_ns.wrapping_add(periods * PERIOD_NS); }

    fn count(&mut self, missed: u64) { self.overruns = self.overruns.saturating_add(u32::try_from(missed).unwrap_or(u32::MAX)); }
}

/// The loop's sign of life, which the watchdog's feeder checks once the loop has begun.
pub struct Heartbeat {
    rt_heartbeat_seq: AtomicU32,
    /// 0 before the loop begins.
    rt_last_tick_ns: AtomicU64,
}

impl Heartbeat {
    /// Longer than any tick: stopping servos that do not answer takes the longest, about 0.6 s.
    pub const STALE_NS: u64 = 1_000_000_000;

    pub const fn new() -> Self { Self { rt_heartbeat_seq: AtomicU32::new(0), rt_last_tick_ns: AtomicU64::new(0) } }

    pub fn beat(&self, now_ns: u64) {
        self.rt_last_tick_ns.store(now_ns.max(1), Ordering::Release);
        self.rt_heartbeat_seq.fetch_add(1, Ordering::Relaxed);
    }

    pub fn seq(&self) -> u32 { self.rt_heartbeat_seq.load(Ordering::Relaxed) }

    /// The loop never began after all.
    pub fn cancel(&self) { self.rt_last_tick_ns.store(0, Ordering::Release); }

    /// Whether the watchdog may be fed: the loop runs, or was never begun.
    pub fn may_feed(&self, now_ns: u64) -> bool {
        match self.rt_last_tick_ns.load(Ordering::Acquire) {
            0 => true,
            last => now_ns.saturating_sub(last) < Self::STALE_NS,
        }
    }
}

impl Default for Heartbeat {
    fn default() -> Self { Self::new() }
}

/// What the board measures for a tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Senses {
    /// The button's contact, not debounced.
    pub button_down: bool,
    pub soc_temp_mc: Option<i32>,
    pub head_imu: Option<ImuSample>,
}

/// The rest of the board, which the loop's core owns as well.
pub trait BoardIo {
    fn sense(&mut self, now_ns: u64) -> Senses;
    fn set_camera_light(&mut self, on: bool);
}

/// Decides the goals while torque is on.
pub trait Motion {
    /// `goals` holds those of the last tick, at first where each servo stood when its torque went
    /// on. Every goal is then kept within its joint's range.
    fn step(&mut self, command: &RtCommand, seen: &RtTelemetry, goals: &mut [i32]);
}

/// Stays where it was turned on.
pub struct HoldPose;
impl Motion for HoldPose {
    fn step(&mut self, _: &RtCommand, _: &RtTelemetry, _: &mut [i32]) {}
}

pub struct RtServo<S, P> {
    bus: DxlBus<S>,
    config: Config,
    motion: P,
    on_trial: bool,
    command: RtCommand,
    /// It was too hot and has not been seen to cool down.
    overheated: bool,
    button: Debounce,
    seen: RtTelemetry,
    goals: [i32; MAX_JOINTS],
    /// Arming: one step per servo for its checks, then one each for its torque.
    step: usize,
    fault_ticks: u32,
    off_tries: u32,
    /// Whose temperature is read next.
    health: usize,
}

/// Why a servo that did not do as told while arming stops the robot.
fn refusal(error: DxlError) -> StopReason {
    if error.has_hardware_alert() { StopReason::ServoError } else { StopReason::ArmingFailed }
}

/// A reply that lets arming go on: no error and no alert.
fn healthy(reply: Result<Status, DxlError>) -> Result<(), StopReason> {
    if reply.map_err(refusal)?.alert() { Err(StopReason::ServoError) } else { Ok(()) }
}

/// What a round of reads brought.
struct Round {
    /// How many positions came.
    heard: usize,
    /// Nothing failed.
    good: bool,
    /// A servo reports a hardware error.
    alert: bool,
}

impl<S: HalfDuplexSerial, P: Motion> RtServo<S, P> {
    /// Torque off until a command asks for it. With `on_trial` the bus stays silent for good.
    pub fn new(serial: S, config: Config, motion: P, on_trial: bool) -> Self {
        Self { bus: DxlBus::new(serial, config.bus), config, motion, on_trial, command: RtCommand::default(), overheated: false,
            button: Debounce::default(), seen: RtTelemetry { servo_count: config.count as u8, ..Default::default() },
            goals: [0; MAX_JOINTS], step: 0, fault_ticks: 0, off_tries: 0, health: 0 }
    }

    pub fn telemetry(&self) -> &RtTelemetry { &self.seen }

    /// One tick, with what came since the last.
    pub fn tick(&mut self, now_ns: u64, received: Received, senses: Senses) {
        self.seen.ticks = self.seen.ticks.wrapping_add(1);
        let button_before = self.seen.button_pressed;
        let overheated_before = self.overheated;
        self.seen.soc_temp_mc = senses.soc_temp_mc;
        self.seen.head_imu = senses.head_imu;
        self.overheated = thermal_fan::is_overheated(self.overheated, senses.soc_temp_mc);
        match self.button.sample(senses.button_down, now_ns) {
            Some(Press::Short) => self.seen.short_presses = self.seen.short_presses.wrapping_add(1),
            Some(Press::Long) => self.seen.long_presses = self.seen.long_presses.wrapping_add(1),
            Some(Press::Down | Press::Escape) | None => {}
        }
        self.seen.button_pressed = self.button.is_pressed();
        // Before a new command hides that it came too late.
        let was_live = self.is_live(now_ns);
        if let Some(command) = received.command { self.accept(command, received.estop, now_ns); }
        let live = self.is_live(now_ns);
        if self.seen.stop.is_none() {
            let commanded = received.estop.then_some(StopReason::Commanded);
            let deadman = (!(was_live && live) && self.seen.state != State::Disarmed).then_some(StopReason::Deadman);
            if let Some(reason) = self.lasting_reason().or(commanded).or(deadman) { return self.stop(reason); }
        } else if received.estop || (self.seen.button_pressed && !button_before) || (self.overheated && !overheated_before) {
            // Who clears the latched stop has not seen this one yet.
            self.count_stop();
        }
        if self.on_trial { return; }
        let wanted = live && self.command.torque && self.seen.stop.is_none();
        match self.seen.state {
            State::Disarmed if !self.seen.torque_off => self.torque_off(),
            State::Disarmed if wanted => {
                (self.seen.state, self.step, self.fault_ticks) = (State::Arming, 0, 0);
                self.seen.torque_off = false;
            }
            State::Disarmed => { self.read_servos(); }
            _ if !wanted => self.disarm(),
            State::Arming => self.arm(),
            State::Armed => self.run(),
        }
    }

    /// A reason to stop that holds right now, whatever the servos do.
    fn lasting_reason(&self) -> Option<StopReason> {
        if self.button.is_pressed() { return Some(StopReason::Button); }
        if self.overheated { return Some(StopReason::Overheated); }
        self.command.estop.then_some(StopReason::Commanded)
    }

    /// The last command is recent enough for torque to stay on.
    /// `accept` lets no time to come in, so the difference is its age even where the clock wraps.
    fn is_live(&self, now_ns: u64) -> bool { now_ns.wrapping_sub(self.command.published_ns) < DEADMAN_NS }

    /// `estop`: a stop came along, which this command cannot clear.
    fn accept(&mut self, mut command: RtCommand, estop: bool, now_ns: u64) {
        if !command.motion.iter().all(|v| v.is_finite()) { command.motion = [0.0; 3]; }
        // It may have been sent after this tick began.
        if (now_ns.wrapping_sub(command.published_ns) as i64) < 0 { command.published_ns = now_ns; }
        self.command = command;
        let clear = command.clear_stop == self.seen.stop_gen;
        if clear && !estop && !command.torque && self.seen.torque_off && self.lasting_reason().is_none() { self.seen.stop = None; }
    }

    /// Latches `reason` and turns torque off before anything else happens.
    fn stop(&mut self, reason: StopReason) {
        self.seen.stop.get_or_insert(reason);
        self.count_stop();
        self.disarm();
    }

    /// Never back to 0, which a command that clears nothing carries.
    fn count_stop(&mut self) { self.seen.stop_gen = self.seen.stop_gen.wrapping_add(1).max(1); }

    fn disarm(&mut self) {
        self.seen.state = State::Disarmed;
        self.seen.torque_off = false;
        self.off_tries = 0;
        self.torque_off();
    }

    /// Turns every servo off, each by its own ID, until all have confirmed it.
    fn torque_off(&mut self) {
        if self.on_trial { return; }
        let due = self.off_tries < OFF_TRIES || self.off_tries % OFF_RETRY_TICKS == 0;
        self.off_tries = self.off_tries.wrapping_add(1);
        if due { self.seen.torque_off = self.bus.emergency_stop(&self.config.ids[..self.config.count]).all_off(); }
    }

    fn arm(&mut self) {
        let (n, count) = (self.step, self.config.count);
        // The packets also keep the watchdogs of the servos that are already on from running out.
        let round = self.read_servos();
        if round.alert { return self.stop(StopReason::ServoError); }
        if !(1..=MAX_PWM).contains(&self.config.goal_pwm) { return self.stop(StopReason::ArmingFailed); }
        // Every servo's health is read once during the checks, so all are known before the first torque.
        if !round.good { return self.stop(StopReason::ArmingFailed); }
        let done = if n < count { self.check(n) } else { self.turn_on(n - count) };
        if let Err(reason) = done {
            self.fault(n % count);
            return self.stop(reason);
        }
        self.step += 1;
        if self.step == 2 * count { self.seen.state = State::Armed; }
    }

    /// Servo `i` is an XL330 in a position mode whose torque no goal can turn on. It takes every
    /// goal in its joint's range, answers in time and turns itself off for every error it should.
    /// No servo gets a goal before all have passed, so none can answer to another's ID. What
    /// differs is not corrected here: these settings are in the servo's EEPROM.
    fn check(&mut self, i: usize) -> Result<(), StopReason> {
        const _: () = assert!(xl330::OPERATING_MODE == xl330::RETURN_DELAY + 2 && xl330::MIN_POSITION_LIMIT == xl330::MAX_POSITION_LIMIT + 4);
        let Joint { id, min, max } = self.config.joints[i];
        let (model, _, status) = self.bus.ping(id).map_err(refusal)?;
        healthy(Ok(status))?;
        if model != xl330::MODEL { return Err(StopReason::ArmingFailed); }
        let (mut modes, mut limits, mut shutdown) = ([0; 3], [0; 8], [0]);
        healthy(self.bus.read(id, xl330::RETURN_DELAY, &mut modes))?;
        healthy(self.bus.read(id, xl330::MAX_POSITION_LIMIT, &mut limits))?;
        healthy(self.bus.read(id, xl330::SHUTDOWN, &mut shutdown))?;
        let [return_delay, _, mode] = modes;
        let limits = u64::from_le_bytes(limits);
        let (highest, lowest) = (limits as i32, (limits >> 32) as i32);
        // Position, and position with a current limit.
        let fits = matches!(mode, 3 | 5) && return_delay == self.config.return_delay
            && 0 <= lowest && lowest <= min && max <= highest && highest < xl330::STEPS_PER_TURN && shutdown[0] & SHUTDOWN == SHUTDOWN;
        if !fits { return Err(StopReason::ArmingFailed); }
        self.bus.prepare_goal_safe(id).map_err(refusal)
    }

    /// Turns servo `i` on where it stands. Nothing more is sent after a reply with an alert.
    fn turn_on(&mut self, i: usize) -> Result<(), StopReason> {
        let joint = self.config.joints[i];
        // Clears a watchdog that has tripped: it would refuse the goal.
        healthy(self.bus.write(joint.id, xl330::BUS_WATCHDOG, &[0]))?;
        let mut position = [0; 4];
        healthy(self.bus.read(joint.id, xl330::PRESENT_POSITION, &mut position))?;
        let goal = i32::from_le_bytes(position);
        // Keeping the goal in range would make it jump.
        if !(joint.min..=joint.max).contains(&goal) { return Err(StopReason::ArmingFailed); }
        healthy(self.bus.write(joint.id, xl330::GOAL_PWM, &self.config.goal_pwm.to_le_bytes()))?;
        healthy(self.bus.write(joint.id, xl330::GOAL_POSITION, &position))?;
        healthy(self.bus.write(joint.id, xl330::BUS_WATCHDOG, &[SERVO_WATCHDOG]))?;
        healthy(self.bus.set_torque(joint.id, true))?;
        let mut torque = [0];
        healthy(self.bus.read(joint.id, xl330::TORQUE_ENABLE, &mut torque))?;
        self.goals[i] = goal;
        if torque == [1] { Ok(()) } else { Err(StopReason::ArmingFailed) }
    }

    fn run(&mut self) {
        let count = self.config.count;
        let round = self.read_servos();
        if round.alert { return self.stop(StopReason::ServoError); }
        // One more fault stops the robot, and then no goal is sent after it.
        let last = self.fault_ticks + 1 >= BUS_FAULT_TICKS;
        let mut good = round.good;
        if !good && last { return self.stop(StopReason::BusFaults); }
        // On a dead line every write would wait for a reply in vain.
        if round.heard > 0 {
            self.motion.step(&self.command, &self.seen, &mut self.goals[..count]);
            for i in 0..count {
                let joint = self.config.joints[i];
                self.goals[i] = self.goals[i].clamp(joint.min, joint.max);
                match self.bus.write(joint.id, xl330::GOAL_POSITION, &self.goals[i].to_le_bytes()).map(Status::alert) {
                    Ok(false) => {}
                    Ok(true) => return self.stop(StopReason::ServoError),
                    Err(error) => {
                        self.fault(i);
                        if error.has_hardware_alert() { return self.stop(StopReason::ServoError); }
                        if last { return self.stop(StopReason::BusFaults); }
                        good = false;
                    }
                }
            }
        }
        self.fault_ticks = if good { 0 } else { self.fault_ticks + 1 };
    }

    /// Reads every position and one servo's health.
    fn read_servos(&mut self) -> Round {
        let mut alert = false;
        let ids = &self.config.ids[..self.config.count];
        let servos = &mut self.seen.servos;
        let heard = self.bus.sync_read(self.config.read, xl330::PRESENT_POSITION, 4, ids, &mut |i, item| {
            alert |= item.map_or_else(DxlError::has_hardware_alert, |item| item.status.alert());
            match item.ok().and_then(|item| item.data.try_into().ok()) {
                Some(bytes) => servos[i].position = i32::from_le_bytes(bytes),
                None => servos[i].faults = servos[i].faults.saturating_add(1),
            }
        }).unwrap_or(0);
        if heard == 0 { return Round { heard, good: false, alert }; }
        let i = self.health;
        self.health = (i + 1) % self.config.count;
        let (id, mut temp, mut error) = (self.config.ids[i], [0], [0]);
        let temp_read = self.bus.read(id, xl330::PRESENT_TEMP, &mut temp);
        let read = temp_read.and_then(|_| self.bus.read(id, xl330::HARDWARE_ERROR, &mut error));
        // The first alert counts even if the second read fails.
        alert |= error != [0] || [temp_read, read].iter().any(|r| r.map_or_else(DxlError::has_hardware_alert, Status::alert));
        match read {
            Ok(_) => (self.seen.servos[i].temp_c, self.seen.servos[i].hardware_error) = (temp[0], error[0]),
            Err(_) => self.fault(i),
        }
        Round { heard, good: heard == self.config.count && read.is_ok(), alert }
    }

    fn fault(&mut self, i: usize) { self.seen.servos[i].faults = self.seen.servos[i].faults.saturating_add(1); }
}

/// The servos, the board around them and the two mailboxes, driven by one clock.
pub struct RtLoop<'a, S, P, B> {
    pub cadence: Cadence,
    pub servo: RtServo<S, P>,
    pub board: B,
    pub commands: CommandReceiver<'a>,
    pub telemetry: Publisher<'a, TELEMETRY_WORDS>,
}

impl<S: HalfDuplexSerial, P: Motion, B: BoardIo> RtLoop<'_, S, P, B> {
    /// The tick due at `cadence.next_ns`. `clock` tells the time.
    pub fn tick(&mut self, heartbeat: &Heartbeat, clock: impl Fn() -> u64) {
        let now = clock();
        self.cadence.begin(now);
        heartbeat.beat(now);
        let received = self.commands.take();
        let senses = self.board.sense(now);
        self.servo.tick(now, received, senses);
        self.board.set_camera_light(self.servo.command.camera_light);
        self.cadence.end(clock());
        let seen = &mut self.servo.seen;
        (seen.jitter_us, seen.max_jitter_us, seen.overruns) = (self.cadence.jitter_us, self.cadence.max_jitter_us, self.cadence.overruns);
        self.telemetry.publish(&self.servo.telemetry().to_words());
    }
}
