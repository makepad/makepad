//! The control step: servos and IMU in, a policy or a held pose, limited goals out.

use crate::config::{Config, ConfigError, OnFall, Servo, ServoMap, JOINTS, POLICY_JOINTS, SERVOS, STANDING, TICK_S, TICK_US};
use crate::policy::{sin_cos_turns, MlpPolicy, PolicyError, Scratch};
use crate::safety::{length, start_goal, ticks, FallGuard, Fault, Governor, Hold, LegDrive, PickupGuard, ServoReading, UPRIGHT_Z};
use crate::wire::{Message, PolicySlotInfo, RobotState, ShortStr, SkillRequest, Telemetry, WireMode, POLICY_SLOTS};
use dxl2::imu_to_dxl::{self, RawSample};
use dxl2::{xl330, BusReader, DxlBus, DxlError, HalfDuplexSerial, SyncReadKind};
use lsm6dsv16x::math::half_to_f32;
use lsm6dsv16x::{projected_gravity, I2cRegBus, ImuError, Lsm6dsv16x, Quaternion, Sample};

// ---- IMU ----

/// The body's attitude: from its frame (x forward, y left, z up) to the world's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImuSample {
    pub rotation: Quaternion,
    /// About the body's axes.
    pub gyro_rad_s: [f32; 3],
    /// How strong an acceleration it feels: 1 g at rest, and from a source that does not tell it.
    pub feels_g: f32,
    /// When it was measured, by the clock that [`DuckController::tick`] is given.
    pub at_us: u64,
}

impl ImuSample {
    fn is_sound(&self) -> bool {
        let Quaternion { w, x, y, z } = self.rotation;
        // Also false for NaN.
        (0.98..=1.02).contains(&(w * w + x * x + y * y + z * z)) && self.gyro_rad_s.iter().chain([&self.feels_g]).all(|v| v.is_finite())
    }
}

/// States that an IMU is fixed to the duck's body, and how it is turned against it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyMount(Quaternion);

impl BodyMount {
    /// Call only after tilting the robot forward, left and in heading, torque off, and seeing each
    /// sign come out right. `to_body` turns the sensor's axes into the body's; it is a unit
    /// quaternion.
    ///
    /// The stock LSM6DSV16X is in the **head**, where this cannot hold. The stock system takes the
    /// axes of the `imu_to_dxl` board for the body's own, so there the identity should pass.
    pub fn after_tilt_check(to_body: Quaternion) -> Self {
        Self(to_body)
    }

    /// From the sensor's attitude and turning rate to the body's.
    fn sample(self, rotation: Quaternion, gyro_rad_s: [f32; 3], feels_g: f32, at_us: u64) -> ImuSample {
        ImuSample { rotation: compose(rotation, conjugate(self.0)), gyro_rad_s: rotate(self.0, gyro_rad_s), feels_g, at_us }
    }
}

fn conjugate(q: Quaternion) -> Quaternion {
    Quaternion { w: q.w, x: -q.x, y: -q.y, z: -q.z }
}

/// The rotation `b`, then `a`.
fn compose(a: Quaternion, b: Quaternion) -> Quaternion {
    Quaternion {
        w: a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
        x: a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
        y: a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
        z: a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w,
    }
}

fn rotate(q: Quaternion, [x, y, z]: [f32; 3]) -> [f32; 3] {
    let turned = compose(compose(q, Quaternion { w: 0.0, x, y, z }), conjugate(q));
    [turned.x, turned.y, turned.z]
}

/// An LSM6DSV16X on the duck's body as the source of [`ImuSample`]s.
#[derive(Clone, Copy, Debug)]
pub struct LsmBodyImu {
    chip: Lsm6dsv16x,
    mount: BodyMount,
    latest: Option<ImuSample>,
}

impl LsmBodyImu {
    pub fn new(chip: Lsm6dsv16x, mount: BodyMount) -> Self {
        Self { chip, mount, latest: None }
    }

    /// Reads what the chip has and returns the newest sample, which keeps its old time if nothing
    /// new came. Call it right before each step, and once before the first to empty the FIFO.
    pub fn poll<B: I2cRegBus>(&mut self, bus: &mut B, now_us: u64) -> Result<Option<ImuSample>, ImuError<B::Error>> {
        let mut newest = None;
        self.chip.drain_fifo(bus, &mut |sample| {
            if let Sample::GameRotation(rotation) = sample {
                newest = Some(rotation);
            }
        })?;
        if let Some(rotation) = newest {
            let gyro = self.chip.read_gyro(bus)?;
            self.latest = Some(self.mount.sample(rotation, gyro, 1.0, now_us));
        }
        Ok(self.latest)
    }
}

/// The body's own IMU, on the `imu_to_dxl` board, as the source of [`ImuSample`]s.
#[derive(Clone, Copy, Debug)]
pub struct DxlBodyImu {
    mount: BodyMount,
    /// The board's count at the last look.
    seen: Option<u16>,
    latest: Option<ImuSample>,
}

impl DxlBodyImu {
    pub fn new(mount: BodyMount) -> Self {
        Self { mount, seen: None, latest: None }
    }

    /// Reads the newest sample, which keeps its old time while the board's count stands still. Call it
    /// right before each step; `now_us` is the time before the read, so no sample passes for newer
    /// than it is. Takes about 0.5 ms at 1 Mbaud, or some 7 ms if the first reply is lost.
    pub fn poll<S: HalfDuplexSerial>(&mut self, bus: &mut BusReader<S>, now_us: u64) -> Result<Option<ImuSample>, DxlError> {
        let mut bytes = [0; RawSample::BYTES];
        let mut read = || bus.read(imu_to_dxl::ID, imu_to_dxl::SAMPLE, &mut bytes);
        // Two steps without a sample stop a duck that balances, and the line loses a reply now and then.
        match read() {
            Err(DxlError::Timeout | DxlError::CrcMismatch) => read()?,
            done => done?,
        };
        self.take(&RawSample::parse(&bytes), now_us);
        Ok(self.latest)
    }

    fn take(&mut self, raw: &RawSample, now_us: u64) {
        // The first look only tells where the count is, and so does one that finds it set back: the
        // board has restarted.
        let newer = self.seen.is_some_and(|seen| (1..=u16::MAX / 2).contains(&raw.seq.wrapping_sub(seen)));
        self.seen = Some(raw.seq);
        // A sensor that is there measures something even in free fall. The zeros of one that is not
        // would pass for a level body.
        if !newer || raw.accel == [0; 3] {
            return;
        }
        let [x, y, z] = raw.rotation.map(half_to_f32);
        if let Some(rotation) = Quaternion::from_imaginary(x, y, z) {
            self.latest = Some(self.mount.sample(rotation, raw.gyro_rad_s(), length(raw.accel_g()), now_us));
        }
    }
}

const _: () = assert!(size_of::<DxlBodyImu>() <= 72 && !core::mem::needs_drop::<DxlBodyImu>());

// ---- Policies ----

/// What a policy is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum PolicySlot {
    /// Walks as told. Without a `Stand` policy it also stands.
    Walk,
    Stand,
    /// Gets the duck up from the floor. Nothing else is taken for it.
    StandUp,
    /// Sits down, and on the next request rises again.
    SitToggle,
    GroundPick,
    KickLeft,
    KickRight,
}

impl PolicySlot {
    pub const COUNT: usize = 7;

    /// By the names of the stock robot, which has no slot for `StandUp`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Walk => "walk",
            Self::Stand => "stand",
            Self::StandUp => "stand_up",
            Self::SitToggle => "sitstand",
            Self::GroundPick => "ground_pick",
            Self::KickLeft => "kick_left",
            Self::KickRight => "kick_right",
        }
    }

    /// The share of its action that the shipped policy is run with.
    fn action_scale(self) -> f32 {
        if matches!(self, Self::Walk | Self::StandUp) { 0.9 } else { 1.0 }
    }

    /// Position P Gain.
    fn gain(self) -> u16 {
        if self == Self::Stand { POSE_GAIN } else { 200 }
    }

    /// How long a one-shot runs.
    fn duration(self) -> Option<u16> {
        match self {
            Self::GroundPick => Some(ticks(2.8)),
            Self::KickLeft | Self::KickRight => Some(ticks(0.5)),
            _ => None,
        }
    }

    fn of(skill: SkillRequest) -> Option<Self> {
        match skill {
            SkillRequest::StandUp => Some(Self::StandUp),
            SkillRequest::SitToggle => Some(Self::SitToggle),
            SkillRequest::GroundPick => Some(Self::GroundPick),
            SkillRequest::KickLeft => Some(Self::KickLeft),
            SkillRequest::KickRight => Some(Self::KickRight),
            SkillRequest::Roulade => None,
        }
    }
}

const POSE_GAIN: u16 = 160;
/// Low enough to give way to the floor.
const YIELD_GAIN: u16 = 50;
/// A seated duck that was told to: rising, then settling.
const RISE_TICKS: u16 = ticks(3.0);
const STAND_UP_TICKS: u16 = ticks(3.0);
const YIELD_STILL_TICKS: u8 = ticks(0.2) as u8;
/// What still moves then is in a hand.
const YIELD_MOST_TICKS: u16 = ticks(2.5);
/// By this step every joint must have taken the soft gain: one is for a lost reply.
const YIELD_SOFT_TICKS: u16 = GAIN_TICKS + 1;
/// The way to the standing pose before the `StandUp` policy. Every joint takes all of it, so that none drags
/// over the floor after the others have arrived.
const RAMP_TICKS: u16 = ticks(0.6);
/// The ground pick's command goes round once in this many seconds, and stops at this share of it.
const PICK_PERIOD_S: f32 = 4.0;
const PICK_END: f32 = 0.7;
/// The beak is open from the first to the second of these times into the ground pick, s: the dip. Its policy
/// does not drive the beak.
const PICK_BEAK_S: [f32; 2] = [0.3, 1.45];
/// How much of the way to a new target the smoothed one goes in a step, as in training.
const LEGS_SHARE: f32 = 0.7;
const HEAD_SHARE: f32 = 0.5;
/// How near its standing pose the duck must be to balance from it, in rad.
const NEAR_POSE_RAD: f32 = 0.25;

/// Where each part of the observation starts. Joints come in [`POLICY_JOINTS`]' order.
pub mod observation {
    use crate::JOINTS;
    /// rad/s, body frame.
    pub const GYRO: usize = 0;
    /// Down in the body frame, a unit vector.
    pub const GRAVITY: usize = 3;
    /// From the standing pose.
    pub const POSITION: usize = 6;
    pub const VELOCITY: usize = POSITION + JOINTS;
    /// The policy's last output, before scaling and smoothing.
    pub const LAST_ACTION: usize = VELOCITY + JOINTS;
    /// A speed, a posture or the sine and cosine of a phase, as the policy was trained.
    pub const COMMAND: usize = LAST_ACTION + JOINTS;
    /// Neck, pitch, yaw, roll.
    pub const HEAD: usize = COMMAND + 3;
    /// x, y, z, roll, pitch, yaw.
    pub const BODY: usize = HEAD + 4;
    pub const SIZE: usize = BODY + 6;
}
const _: () = assert!(observation::SIZE == 61);

pub type Observation = [f32; observation::SIZE];

#[derive(Clone, Copy, Debug)]
struct Loaded<'a> {
    net: &'a MlpPolicy<'a>,
    file: ShortStr<28>,
}

/// Refuses a policy of another shape, or whose file says that it was trained for another robot. A
/// file that says nothing is taken by its shape.
pub fn check_policy(net: &MlpPolicy) -> Result<(), PolicyError> {
    for (expected, got) in [(observation::SIZE, net.inputs()), (JOINTS, net.outputs())] {
        if expected != got {
            return Err(PolicyError::Shape { expected, got });
        }
    }
    let names = net.metadata("joint_names")?;
    if !names.is_empty() && !names.split(',').map(str::trim).eq(POLICY_JOINTS.iter().map(|joint| joint.name())) {
        return Err(PolicyError::Trained("joints"));
    }
    let pose = net.metadata("default_joint_pos")?;
    let near = |(said, joint): (&str, &Servo)| said.trim().parse::<f32>().is_ok_and(|rad| (rad - STANDING[*joint as usize]).abs() < 1e-3);
    if !pose.is_empty() && !(pose.split(',').count() == JOINTS && pose.split(',').zip(&POLICY_JOINTS).all(near)) {
        return Err(PolicyError::Trained("standing pose"));
    }
    let observed = net.metadata("observation_names")?;
    const OBSERVED: [&str; 8] = ["base_ang_vel", "projected_gravity", "joint_pos", "joint_vel", "actions", "command", "head_command", "body_command"];
    if !observed.is_empty() && !observed.split(',').map(str::trim).eq(OBSERVED) {
        return Err(PolicyError::Trained("observations"));
    }
    let commands = net.metadata("command_names")?;
    // A policy leaves out those that it was not trained with, from the last on.
    const COMMANDS: [&str; 3] = ["twist", "head_pose", "body_pose"];
    let mut known = COMMANDS.into_iter();
    if !commands.is_empty() && !commands.split(',').all(|name| known.next() == Some(name.trim())) {
        return Err(PolicyError::Trained("commands"));
    }
    Ok(())
}

// ---- Controller ----

/// Where the way to the standing pose leads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Hold,
    Balance,
    StandUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// No torque.
    Limp,
    /// No torque, and only an `Init` whose start succeeds ends it.
    Stopped,
    /// On the way to the standing pose.
    Homing(Next),
    Holding,
    Balancing(PolicySlot),
    /// Yields until it lies still: then the floor has it.
    Falling { steps: u16 },
}

/// Why a step ends without goals.
enum Halt {
    Fault(Fault),
    /// Somebody holds the duck. That is no fault, and no reason to get up.
    PickedUp,
}

impl From<Fault> for Halt {
    fn from(fault: Fault) -> Self {
        Self::Fault(fault)
    }
}

/// Why a command does nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not for the joints: a lamp, a sound, a picture. The caller's own to do.
    NotMotion,
    /// Only [`Message::Init`] ends a stop.
    Stopped,
    MustStand,
    /// Another skill is under way.
    Busy,
    NoPolicy,
    /// Too hot, or too weak a supply, for more than standing.
    Held(Hold),
    /// No recent IMU sample: it would get up blind.
    NoImu,
    /// Not a number.
    NotFinite,
}

/// How far goals may turn in a step.
#[derive(Clone, Copy, Debug)]
enum Pace {
    /// At this speed, rad/s, or at the joint's own if that is less.
    AtMost(f32),
    /// To where a policy wants them, or where the joints already are: [`ServoConfig::follow`].
    ///
    /// [`ServoConfig::follow`]: crate::ServoConfig::follow
    Follow,
}

/// The goals of one step.
struct Goals {
    rad: [f32; SERVOS],
    gain: u16,
    pace: Pace,
}

/// The way to the standing pose that the `StandUp` policy starts from.
#[derive(Clone, Copy, Debug)]
struct Ramp {
    /// Where the joints were found.
    from: [f32; JOINTS],
    steps: u16,
}
const _: () = assert!(size_of::<Ramp>() <= 60 && !core::mem::needs_drop::<Ramp>());

/// The read that brings everything: Present Current to Present Temperature.
const BLOCK: (u16, usize) = (xl330::PRESENT_CURRENT, (xl330::PRESENT_TEMP + 1 - xl330::PRESENT_CURRENT) as usize);
const VOLTAGE_AT: usize = (xl330::PRESENT_VOLTAGE - xl330::PRESENT_CURRENT) as usize;
const _: () = assert!(BLOCK.1 == 21 && VOLTAGE_AT == 18);
const FAST_READ_FIRMWARE: u8 = 46;
const POSITION_MODE: u8 = 3;
/// What Goal Position takes in that mode.
const GOALS: core::ops::Range<i32> = 0..xl330::STEPS_PER_TURN;
/// Servos that get their torque in one step of a start. With the telemetry they take about 12 ms of a
/// 1 Mbaud bus, so that each group follows a look at a new clock and IMU sample within its own step.
const ENGAGED_PER_TICK: usize = 5;
/// Gains written in one step. All at once would double the step's time on the bus.
const GAINS_PER_TICK: usize = 6;
const GAIN_TICKS: u16 = JOINTS.div_ceil(GAINS_PER_TICK) as u16;
/// A joint and its like on the other leg change in the same step: a leg that is stiffer than the other twists
/// the duck.
const GAIN_ORDER: [Servo; JOINTS] = [
    Servo::LeftHipYaw,
    Servo::RightHipYaw,
    Servo::LeftHipRoll,
    Servo::RightHipRoll,
    Servo::LeftHipPitch,
    Servo::RightHipPitch,
    Servo::LeftKnee,
    Servo::RightKnee,
    Servo::LeftAnkle,
    Servo::RightAnkle,
    Servo::NeckPitch,
    Servo::HeadPitch,
    Servo::HeadYaw,
    Servo::HeadRoll,
];
/// Tries in successive steps to turn off a servo that does not confirm it. Then the bus
/// falls silent once before the next try, for long enough that the servo's own watchdog trips.
const STOP_TRIES: u8 = 3;
/// After that silence the servos are read again, and those that have not confirmed the stop are asked in
/// rounds this far apart, or as soon as they are back on the bus.
const ASK_AGAIN_TICKS: u8 = ticks(0.25) as u8;
/// Servos asked in one step. The first that gives no answer ends the step's round: it cost a timeout.
const ASKED_PER_TICK: usize = 5;
/// How long a servo gets to restart before it is expected to answer. ESTIMATE.
const REBOOT_US: u64 = 400_000;
/// Bit 0 of it turns torque on at power-up.
const STARTUP_CONFIGURATION: u16 = 60;
/// The factory's mask: a servo shuts itself down for its supply, heat, a shorted winding, overload.
const SHUTDOWN_MASK: u8 = 0b11_0101;

/// The restart of servos that have shut themselves down, which only an `Init` may bring, and once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reboot {
    No,
    Allowed,
    /// These, a bit each, are restarting.
    Waiting { since_us: u64, servos: u16 },
}

pub struct DuckController<'a, S> {
    bus: DxlBus<S>,
    map: ServoMap,
    governor: Governor,
    policies: [Option<Loaded<'a>>; PolicySlot::COUNT],

    state: State,
    /// Torque is to come on, for this.
    pending: Option<Next>,
    /// The start under way: how many servos have their torque, once the fleet has passed its checks.
    engaged: Option<usize>,
    reboot: Reboot,
    /// The last one. It stays until the duck is asked to move again.
    fault: Option<Fault>,
    hold: Hold,
    /// Every servo's torque was read back as off since it was last on. Until then, without torque
    /// wanted, nothing but the stop goes out, for any packet could keep a servo's watchdog from
    /// tripping, unless `silence_over`.
    off: bool,
    /// That was read back since the last step ended, so by a command that came with the present ones.
    just_off: bool,
    /// The servos that have not confirmed the last stop, a bit each, and those of them to ask next.
    unconfirmed: u16,
    to_ask: u16,
    /// Tries of the stop under way, 0 without one, and steps until the next. No command changes them
    /// before every servo has confirmed: each packet could feed the watchdog of one that is deaf.
    stop_tries: u8,
    stop_wait: u8,
    /// The first step after the last try. The try itself may have taken long, so the silence is
    /// timed from here.
    silent_from_us: Option<u64>,
    /// The bus was silent for longer than the servos' watchdogs wait, and a servo still does not confirm
    /// the stop. A tripped watchdog stays tripped until it is written to, so more silence gains nothing:
    /// reads go on, and the stop with those servos alone. Nothing starts before all have confirmed.
    silence_over: bool,

    readings: [ServoReading; SERVOS],
    /// The last goals that the servos are known to have.
    goals: [f32; SERVOS],
    gains: [u16; SERVOS],
    /// Steps since a goal went out that is still not confirmed. The servo has it or the one before.
    unsent: [u8; SERVOS],
    /// The servos' mean supply, smoothed: for the actions' scale and the telemetry, never for safety.
    supply_v: f32,
    bus_errors: u16,
    /// Whose turn it is to have its torque read back.
    torque_turn: u8,
    /// Those to read back out of turn, a bit each, and the last one that was.
    torque_due: u16,
    torque_again: u8,
    /// How many times in a row each one's torque could not be read.
    torque_unread: [u8; SERVOS],

    imu: Option<ImuSample>,
    imu_stale: u32,
    fall: FallGuard,
    pickup: PickupGuard,
    stand_ups_left: u8,
    ramp: Ramp,

    drive: [f32; 3],
    drive_at_us: u64,
    drive_applied: [f32; 3],
    head: [f32; 4],
    head_applied: [f32; 4],
    body: [f32; 3],
    beak: f32,

    /// Steps of the running policy, and whether a seated duck was told to rise.
    steps: u16,
    rising: bool,
    last_action: [f32; JOINTS],
    /// The smoothed targets, in the policies' order.
    targets: [f32; JOINTS],

    now_us: u64,
    ticked: bool,
    loop_hz: f32,
    missed: u32,
}

fn approach<const N: usize>(values: &mut [f32; N], to: &[f32; N], most: impl Fn(usize) -> f32) {
    for (i, (value, to)) in values.iter_mut().zip(to).enumerate() {
        *value += (to - *value).clamp(-most(i), most(i));
    }
}

fn clamped<const N: usize>(values: &[f32; N], most: &[f32; N]) -> Result<[f32; N], Refusal> {
    if !values.iter().all(|v| v.is_finite()) {
        return Err(Refusal::NotFinite);
    }
    Ok(core::array::from_fn(|i| values[i].clamp(-most[i], most[i])))
}

fn standing() -> [f32; SERVOS] {
    core::array::from_fn(|i| STANDING.get(i).copied().unwrap_or(0.0))
}

impl<'a, S: HalfDuplexSerial> DuckController<'a, S> {
    /// A limp duck. The first step turns every servo's torque off, whatever ran before.
    pub fn new(mut bus: DxlBus<S>, map: ServoMap, config: Config) -> Result<Self, ConfigError> {
        bus.config.benign_errors = config.supply.benign_errors();
        Ok(Self {
            bus,
            map,
            governor: Governor::new(config)?,
            policies: [None; PolicySlot::COUNT],
            state: State::Limp,
            pending: None,
            engaged: None,
            reboot: Reboot::No,
            fault: None,
            hold: Hold::None,
            off: false,
            just_off: false,
            unconfirmed: 0,
            to_ask: 0,
            stop_tries: 0,
            stop_wait: 0,
            silent_from_us: None,
            silence_over: false,
            readings: [ServoReading::default(); SERVOS],
            goals: [0.0; SERVOS],
            gains: [0; SERVOS],
            unsent: [0; SERVOS],
            supply_v: 0.0,
            bus_errors: 0,
            torque_turn: 0,
            torque_due: 0,
            torque_again: 0,
            torque_unread: [0; SERVOS],
            imu: None,
            imu_stale: 0,
            fall: FallGuard::default(),
            pickup: PickupGuard::default(),
            stand_ups_left: 0,
            ramp: Ramp { from: [0.0; JOINTS], steps: 0 },
            drive: [0.0; 3],
            drive_at_us: 0,
            drive_applied: [0.0; 3],
            head: [0.0; 4],
            head_applied: [0.0; 4],
            body: [0.0; 3],
            beak: 0.0,
            steps: 0,
            rising: false,
            last_action: [0.0; JOINTS],
            targets: [0.0; JOINTS],
            now_us: 0,
            ticked: false,
            loop_hz: 0.0,
            missed: 0,
        })
    }

    /// Puts a policy in its slot, replacing the one there. It stays where it is: a controller with its own
    /// copy of each would be too large to be moved on a thread's stack. `file` is its name for the telemetry.
    /// On an error the slot keeps what it had.
    pub fn load(&mut self, slot: PolicySlot, file: &str, net: &'a MlpPolicy<'a>) -> Result<(), PolicyError> {
        check_policy(net)?;
        self.policies[slot as usize] = Some(Loaded { net, file: ShortStr::of(file) });
        Ok(())
    }

    pub fn fault(&self) -> Option<Fault> {
        self.fault
    }

    pub fn hold(&self) -> Hold {
        self.hold
    }

    /// Whether somebody holds the duck, and what it goes by.
    pub fn pickup(&self) -> &PickupGuard {
        &self.pickup
    }

    pub fn readings(&self) -> &[ServoReading; SERVOS] {
        &self.readings
    }

    /// The bus for a read of another device, right before a step. None while it must be silent for a stop
    /// that is not confirmed: any packet could keep a servo's watchdog from tripping.
    pub fn bus_reader(&mut self) -> Option<BusReader<'_, S>> {
        if self.needs_silence() { None } else { Some(self.bus.reader()) }
    }

    /// The servos' supply as they measure it, smoothed. It says nothing about the battery pack.
    pub fn supply_v(&self) -> f32 {
        self.supply_v
    }

    /// Every servo has confirmed that its torque is off.
    pub fn is_off(&self) -> bool {
        self.off
    }

    /// Some servo has its torque, or is to get it.
    pub fn wants_torque(&self) -> bool {
        self.powered() || self.pending.is_some()
    }

    /// Some servo has not confirmed yet that its torque is off.
    fn is_stopping(&self) -> bool {
        !self.powered() && !self.off && self.engaged.is_none()
    }

    /// Only the stop itself may go out.
    fn needs_silence(&self) -> bool {
        self.is_stopping() && !self.silence_over
    }

    /// The first servo that has not confirmed the last stop.
    fn not_off(&self) -> Option<Servo> {
        Servo::ALL.into_iter().find(|servo| self.unconfirmed >> *servo as usize & 1 != 0)
    }

    fn powered(&self) -> bool {
        !matches!(self.state, State::Limp | State::Stopped)
    }

    fn has(&self, slot: PolicySlot) -> bool {
        self.policies[slot as usize].is_some()
    }

    fn walks(&self) -> bool {
        self.drive_applied != [0.0; 3]
    }

    /// `Limp` tells an operator that nothing pushes, so it waits until every servo has confirmed it. Until
    /// then the duck is being stopped, as `limited_by` tells: it never passes for one that holds itself.
    pub fn mode(&self) -> WireMode {
        match self.state {
            State::Stopped => WireMode::EmergencyStop,
            State::Limp if self.off => WireMode::Limp,
            State::Limp if self.is_stopping() => WireMode::EmergencyStop,
            State::Limp | State::Homing(_) | State::Holding | State::Falling { .. } => WireMode::Idle,
            State::Balancing(_) if self.walks() => WireMode::Walk,
            State::Balancing(_) => WireMode::Stand,
        }
    }

    // ---- Commands ----

    /// Takes one message. A stop and a release act before this returns, everything else in the next
    /// step. Answer a refusal with [`Message::Refused`] where the protocol wants one.
    pub fn command(&mut self, now_us: u64, message: &Message) -> Result<(), Refusal> {
        match message {
            Message::EStop => {
                self.stop(Fault::EStop);
                return Ok(());
            }
            Message::Relax => {
                match self.fault {
                    // Getting up after a fall, which only `Init` may end.
                    Some(fault) if self.powered() => self.stop(fault),
                    _ => {
                        if self.state != State::Stopped {
                            self.state = State::Limp;
                        }
                        // Nothing has pushed since every servo confirmed: asking them again takes the
                        // bus for half a step.
                        if self.off { self.drop_start() } else { self.release() }
                    }
                }
                return Ok(());
            }
            Message::Head(head) => {
                self.may_pose()?;
                self.head = clamped(head, &self.governor.config.head_max)?;
                return Ok(());
            }
            Message::BodyPose(body) => {
                self.may_pose()?;
                self.body = clamped(body, &self.governor.config.body_max)?;
                return Ok(());
            }
            Message::Beak(open) => {
                self.may_pose()?;
                self.beak = if open.is_finite() { open.clamp(0.0, 1.0) } else { return Err(Refusal::NotFinite) };
                return Ok(());
            }
            // It would stiffen joints that are to yield to the floor.
            Message::Init if matches!(self.state, State::Falling { .. }) => return Err(Refusal::Busy),
            Message::Init => {
                // It only takes the pose. So no shaking floor can keep the duck from being used.
                self.set_down();
                self.forget_commands();
                if self.powered() {
                    (self.state, self.fault, self.hold) = (State::Homing(Next::Hold), None, Hold::None);
                } else {
                    // Once for each start that is asked for, and never next to a servo that has its torque.
                    if self.pending != Some(Next::Hold) && self.engaged.is_none() && self.reboot == Reboot::No {
                        self.reboot = Reboot::Allowed;
                    }
                    // A stop stays one until the start has succeeded, and keeps its pace until then.
                    self.pending = Some(Next::Hold);
                }
                return Ok(());
            }
            Message::Enable | Message::Drive(_) | Message::Skill(_) => {}
            _ => return Err(Refusal::NotMotion),
        }
        if self.state == State::Stopped {
            return Err(Refusal::Stopped);
        }
        match message {
            Message::Enable => self.enable(),
            Message::Drive(drive) => self.drive(now_us, drive),
            Message::Skill(skill) => self.skill(now_us, *skill),
            _ => Err(Refusal::NotMotion),
        }
    }

    /// Head, body and beak are told only to a duck that holds itself: noted before, a command would
    /// act by surprise once it does.
    fn may_pose(&self) -> Result<(), Refusal> {
        match self.state {
            State::Stopped => Err(Refusal::Stopped),
            State::Limp => Err(Refusal::MustStand),
            State::Falling { .. } | State::Homing(Next::StandUp) | State::Balancing(PolicySlot::StandUp) => Err(Refusal::Busy),
            State::Homing(_) | State::Holding | State::Balancing(_) => Ok(()),
        }
    }

    fn enable(&mut self) -> Result<(), Refusal> {
        if !self.has(PolicySlot::Walk) && !self.has(PolicySlot::Stand) {
            return Err(Refusal::NoPolicy);
        }
        self.leave_hand()?;
        match self.state {
            State::Limp => self.pending = Some(Next::Balance),
            State::Homing(Next::Hold) | State::Holding => self.state = State::Homing(Next::Balance),
            // Under way already.
            _ => return Ok(()),
        }
        (self.fault, self.hold) = (None, Hold::None);
        Ok(())
    }

    fn drive(&mut self, now_us: u64, drive: &[f32; 3]) -> Result<(), Refusal> {
        let drive = clamped(drive, &self.governor.config.drive_max)?;
        if drive != [0.0; 3] {
            if !matches!(self.state, State::Balancing(_)) {
                return Err(Refusal::MustStand);
            }
            if !self.has(PolicySlot::Walk) {
                return Err(Refusal::NoPolicy);
            }
        }
        (self.drive, self.drive_at_us) = (drive, now_us);
        if self.hold != Hold::PickedUp {
            self.hold = Hold::None;
        }
        Ok(())
    }

    fn skill(&mut self, now_us: u64, skill: SkillRequest) -> Result<(), Refusal> {
        let slot = PolicySlot::of(skill).filter(|slot| self.has(*slot)).ok_or(Refusal::NoPolicy)?;
        if !self.has(self.resting_slot()) {
            // Once up, nothing would keep it there.
            return Err(Refusal::NoPolicy);
        }
        let spares = self.governor.spares(&self.readings);
        match (self.state, slot) {
            (State::Balancing(PolicySlot::Walk | PolicySlot::Stand), PolicySlot::StandUp) => {}
            (State::Limp | State::Holding | State::Homing(Next::Hold), PolicySlot::StandUp) => {
                if spares != Hold::None {
                    return Err(Refusal::Held(spares));
                }
                // The last step may be long ago.
                if self.attitude_at(now_us.max(self.now_us)).is_none() {
                    return Err(Refusal::NoImu);
                }
                self.leave_hand()?;
                (self.fault, self.hold) = (None, Hold::None);
                self.stand_ups_left = self.governor.config.on_fall.attempts().saturating_sub(1);
                if self.powered() {
                    self.start_ramp();
                } else {
                    self.pending = Some(Next::StandUp);
                }
            }
            (State::Balancing(PolicySlot::SitToggle), PolicySlot::SitToggle) if !self.rising => (self.rising, self.steps) = (true, 0),
            (State::Balancing(PolicySlot::Walk | PolicySlot::Stand), _) if spares != Hold::None => return Err(Refusal::Held(spares)),
            (State::Balancing(PolicySlot::Walk | PolicySlot::Stand), _) => self.run(slot),
            (State::Balancing(_) | State::Falling { .. } | State::Homing(Next::StandUp), _) => return Err(Refusal::Busy),
            _ => return Err(Refusal::MustStand),
        }
        Ok(())
    }

    /// A duck in a hand takes its torque only once it is held still.
    fn leave_hand(&mut self) -> Result<(), Refusal> {
        if self.pickup.is_picked_up() && !self.pickup.is_steady() {
            return Err(Refusal::Held(Hold::PickedUp));
        }
        self.set_down();
        Ok(())
    }

    fn set_down(&mut self) {
        self.pickup.set_down();
        if self.hold == Hold::PickedUp {
            self.hold = Hold::None;
        }
    }

    // ---- Torque ----

    /// Stops for good, until `Init`. The first reason stays.
    fn stop(&mut self, fault: Fault) {
        if self.state != State::Stopped {
            (self.state, self.fault) = (State::Stopped, Some(fault));
        }
        self.release();
    }

    /// Drops what the operator asked for: none of it may act on the next start.
    fn forget_commands(&mut self) {
        (self.drive, self.drive_applied) = ([0.0; 3], [0.0; 3]);
        (self.head, self.head_applied, self.body, self.beak) = ([0.0; 4], [0.0; 4], [0.0; 3], 0.0);
    }

    fn drop_start(&mut self) {
        (self.pending, self.engaged, self.reboot) = (None, None, Reboot::No);
        self.forget_commands();
    }

    /// Turns every servo's torque off and has it confirmed. A stop under way goes on at its own pace,
    /// and one confirmed since the last step is not repeated: many at once cost the bus one.
    fn release(&mut self) {
        self.drop_start();
        if !self.just_off && (self.off || self.stop_tries == 0) {
            self.stop_tries = 0;
            self.turn_off();
        }
    }

    /// Some servo may push from here on, so the next stop goes out at once.
    fn may_push(&mut self) {
        (self.off, self.just_off, self.stop_tries, self.silence_over) = (false, false, 0, false);
    }

    fn turn_off(&mut self) {
        let summary = self.bus.emergency_stop(self.map.ids());
        self.off = summary.all_off();
        self.just_off = self.off;
        self.unconfirmed = 0;
        for (i, id) in self.map.ids().iter().enumerate() {
            self.unconfirmed |= u16::from(!summary.confirmed_off.contains(*id)) << i;
        }
        self.stop_tries = self.stop_tries.saturating_add(1);
        self.stop_wait = if self.stop_tries < STOP_TRIES { 1 } else { self.governor.config.bus_watchdog + 2 };
        (self.silent_from_us, self.silence_over) = (None, false);
        (self.torque_due, self.torque_unread) = (0, [0; SERVOS]);
    }

    /// The next try of a stop that is not confirmed. The silence before it is counted in steps and
    /// timed as well: steps that catch up after a long one come faster than every 20 ms.
    fn stop_again(&mut self) {
        // The earlier one, or a clock that was set back would put the next try off.
        let from = self.silent_from_us.map_or(self.now_us, |from| from.min(self.now_us));
        self.silent_from_us = Some(from);
        self.stop_wait = self.stop_wait.saturating_sub(1);
        let was_silent = self.stop_tries >= STOP_TRIES;
        let silence_us = if was_silent { (u64::from(self.governor.config.bus_watchdog) + 2) * TICK_US } else { 0 };
        if self.stop_wait > 0 || self.now_us - from < silence_us {
            return;
        }
        self.turn_off();
        if was_silent && !self.off {
            (self.silence_over, self.stop_wait, self.to_ask) = (true, ASK_AGAIN_TICKS, 0);
        }
        self.refuse_start();
    }

    /// Nothing starts with a servo that may push already, or is not there.
    fn refuse_start(&mut self) {
        if let (Some(servo), Some(_)) = (self.not_off(), self.pending) {
            self.drop_start();
            self.fault = Some(Fault::NotOff(servo));
        }
    }

    /// The stop once its silence is over: the servos that confirmed it are watched, the others asked.
    fn ask_the_rest(&mut self) {
        self.watch_limp();
        if !self.silence_over {
            // One of the others may push: all over again.
            return;
        }
        // A round of servos that are all away takes a step for each, so the next waits for its end.
        if self.to_ask == 0 {
            self.stop_wait = self.stop_wait.saturating_sub(1);
            if self.stop_wait == 0 {
                (self.stop_wait, self.to_ask) = (ASK_AGAIN_TICKS, self.unconfirmed);
            }
        }
        // Those that are back after a while do not wait for the next round.
        self.to_ask |= self.torque_due & self.unconfirmed;
        self.torque_due &= !self.unconfirmed;
        if self.to_ask == 0 {
            return;
        }
        for _ in 0..ASKED_PER_TICK {
            let i = self.to_ask.trailing_zeros() as usize;
            let Some(id) = self.map.ids().get(i) else { break };
            self.to_ask &= !(1 << i);
            match self.bus.confirm_torque_off(*id) {
                Ok(true) => self.unconfirmed &= !(1 << i),
                Ok(false) => {}
                Err(_) => break,
            }
        }
        if self.unconfirmed == 0 {
            (self.off, self.silence_over) = (true, false);
        } else if self.to_ask == 0 {
            self.refuse_start();
        }
    }

    /// Lets go of every joint in this step, and stays so until the duck is set down.
    fn go_limp_in_hand(&mut self) {
        (self.state, self.fault, self.hold) = (State::Limp, None, Hold::PickedUp);
        self.pickup.pick_up();
        self.release();
    }

    fn fail(&mut self, fault: Fault) {
        let gets_up = self.has(PolicySlot::StandUp) && self.governor.spares(&self.readings) == Hold::None;
        if let (Fault::Fell, OnFall::StandUp { attempts: attempts @ 1.. }, true) = (fault, self.governor.config.on_fall, gets_up) {
            self.fault = Some(fault);
            self.forget_commands();
            self.stand_ups_left = attempts - 1;
            self.state = State::Falling { steps: 0 };
            return;
        }
        self.stop(fault);
    }

    /// Restarts the servos that have shut themselves down, if that may be done and may help: while any
    /// servo is hot, or has too high a supply, which they share, they would only do it again. Every
    /// servo has confirmed that its torque is off, and none gets any before they are back. True while
    /// they restart.
    fn reboot_faulted(&mut self) -> Result<bool, Fault> {
        match self.reboot {
            Reboot::No => return Ok(false),
            Reboot::Waiting { since_us, servos } => {
                // The earlier one: a clock that was set back must not make the wait longer.
                let since_us = since_us.min(self.now_us);
                let waits = self.now_us - since_us < REBOOT_US;
                self.reboot = if waits { Reboot::Waiting { since_us, servos } } else { Reboot::No };
                return Ok(waits);
            }
            Reboot::Allowed => self.reboot = Reboot::No,
        }
        let mut servos = 0u16;
        for (i, _) in self.readings.iter().enumerate().filter(|(_, reading)| reading.alert && reading.silent == 0) {
            servos |= 1 << i;
        }
        if servos == 0 {
            return Ok(false);
        }
        for (servo, reading) in Servo::ALL.into_iter().zip(&self.readings).filter(|(_, reading)| reading.silent == 0) {
            if reading.temp_c >= self.governor.config.hot_c {
                return Err(Fault::TooHot(servo));
            }
            if reading.volts > self.governor.config.servo_too_high_v {
                return Err(Fault::TooHighVoltage(servo));
            }
        }
        for servo in Servo::ALL.into_iter().filter(|servo| servos >> *servo as usize & 1 != 0) {
            let mut torque = [0];
            self.bus.read(self.map.get(servo).id, xl330::TORQUE_ENABLE, &mut torque).map_err(|error| Fault::NotStarted(servo, error))?;
            if torque != [0] {
                return Err(Fault::NotOff(servo));
            }
        }
        for (i, id) in self.map.ids().iter().enumerate().filter(|(i, _)| servos >> i & 1 != 0) {
            // Its answer may be lost. Whether it worked shows once the servo is back: the checks of the start
            // refuse one that still reports an error, or has torque.
            _ = self.bus.reboot(*id);
            // Not back before it is heard again, so nothing in this step waits for it.
            self.readings[i].silent = 1;
            self.torque_due &= !(1 << i);
        }
        self.reboot = Reboot::Waiting { since_us: self.now_us, servos };
        Ok(true)
    }

    /// One step of a start: the checks, which take longer than an IMU sample stays recent, then a
    /// group of servos in each step after them. True once all have their torque. After an error some
    /// servos may push.
    fn start(&mut self, next: Next) -> Result<bool, Fault> {
        let Some(engaged) = self.engaged else {
            self.admit(next)?;
            self.engaged = Some(0);
            return Ok(false);
        };
        // A reply that is missing cost a timeout too, which may go unnoticed without a clock.
        // What a running duck rides out is no reason to load the rail with another group.
        self.governor.servos(&self.readings, true)?;
        self.governor.supply(&self.readings, true)?;
        if next == Next::StandUp {
            // Recent until this step ends, and so for the last servo of the group too.
            self.attitude_at(self.now_us.saturating_add(TICK_US)).ok_or(Fault::ImuLost)?;
            self.check_rise()?;
        }
        let end = (engaged + ENGAGED_PER_TICK).min(SERVOS);
        for servo in &Servo::ALL[engaged..end] {
            self.engage(*servo, next)?;
        }
        self.engaged = Some(end);
        if end < SERVOS {
            return Ok(false);
        }
        (self.unsent, self.torque_due, self.torque_unread) = ([0; SERVOS], 0, [0; SERVOS]);
        Ok(true)
    }

    /// Checks the whole fleet and sets it up, all with torque off. This takes some tens of
    /// milliseconds.
    fn admit(&mut self, next: Next) -> Result<(), Fault> {
        let config = self.governor.config;
        for servo in Servo::ALL {
            self.identify(servo)?;
        }
        self.bus.prepare_fleet_goal_safe(self.map.ids()).map_err(Fault::NotAdmitted)?;
        self.read_servos();
        self.governor.servos(&self.readings, true)?;
        self.governor.supply(&self.readings, true)?;
        if next == Next::StandUp {
            self.check_rise()?;
        }

        for servo in Servo::ALL {
            let id = self.map.get(servo).id;
            let gain = if servo == Servo::Beak { config.beak_gain } else { POSE_GAIN };
            // A tripped watchdog refuses goals until it is cleared. Profiles of 0 do not slow a goal.
            for (addr, data) in [
                (xl330::BUS_WATCHDOG, &[0][..]),
                (xl330::POSITION_P_GAIN, &gain.to_le_bytes()),
                (xl330::GOAL_PWM, &config.goal_pwm.to_le_bytes()),
                (xl330::PROFILE_ACCELERATION, &[0; 8]),
            ] {
                self.bus.write(id, addr, data).map_err(|error| Fault::NotStarted(servo, error))?;
            }
            self.gains[servo as usize] = gain;
            self.hold_here(servo)?;
        }
        Ok(())
    }

    /// Turns one servo's torque on, where it is.
    fn engage(&mut self, servo: Servo, next: Next) -> Result<(), Fault> {
        let failed = |error| Fault::NotStarted(servo, error);
        let id = self.map.get(servo).id;
        // A limp joint may have sunk since.
        self.hold_here(servo)?;
        self.bus.write(id, xl330::BUS_WATCHDOG, &[self.governor.config.bus_watchdog]).map_err(failed)?;
        if next == Next::StandUp {
            // Replies may have been slow since the step began.
            let now_us = self.bus.settled_at_us().map_err(failed)?;
            self.attitude_at(now_us.unwrap_or(self.now_us.saturating_add(TICK_US))).ok_or(Fault::ImuLost)?;
        }
        self.bus.set_torque(id, true).map_err(failed)?;
        let mut torque = [0];
        self.bus.read(id, xl330::TORQUE_ENABLE, &mut torque).map_err(failed)?;
        if torque == [1] { Ok(()) } else { Err(Fault::ServoDropped(servo)) }
    }

    /// Makes a servo's present position its goal, so that torque does not move it. One that no goal
    /// can name, past either end of the turn, is refused: the nearest goal would be a jump. So is one
    /// whose shaft is past it before the Homing Offset is added: with its torque the servo brings the
    /// shaft back into one turn, and its position jumps by a whole one.
    fn hold_here(&mut self, servo: Servo) -> Result<(), Fault> {
        let place = *self.map.get(servo);
        let failed = |error| Fault::NotStarted(servo, error);
        let mut position = [0; 4];
        self.bus.read(place.id, xl330::PRESENT_POSITION, &mut position).map_err(failed)?;
        let present = i32::from_le_bytes(position);
        let goal = start_goal(servo, &place, place.to_radians(present))?;
        let in_turn = GOALS.contains(&present) && GOALS.contains(&present.saturating_sub(place.homing_offset));
        let same = |steps: &i32| in_turn && (steps - present).abs() <= 1;
        let steps = place.to_steps(goal).filter(same).ok_or(Fault::OutOfRange(servo))?;
        self.bus.write(place.id, xl330::GOAL_POSITION, &steps.to_le_bytes()).map_err(failed)?;
        self.goals[servo as usize] = goal;
        Ok(())
    }

    /// Reads only: a servo that is set up otherwise than the map says is left as it is.
    fn identify(&mut self, servo: Servo) -> Result<(), Fault> {
        let place = *self.map.get(servo);
        let failed = |error| Fault::NotStarted(servo, error);
        let (model, firmware, ping_status) = self.bus.ping(place.id).map_err(failed)?;
        const FIRST: u16 = xl330::RETURN_DELAY;
        let mut stored = [0; (xl330::SHUTDOWN + 1 - FIRST) as usize];
        let read_status = self.bus.read(place.id, FIRST, &mut stored).map_err(failed)?;
        if (ping_status.alert() || read_status.alert()) && !self.bus.is_benign_alert(place.id).map_err(failed)? {
            return Err(Fault::ServoAlert(servo));
        }
        let byte = |addr: u16| stored[usize::from(addr - FIRST)];
        let word = |addr: u16| i32::from_le_bytes([byte(addr), byte(addr + 1), byte(addr + 2), byte(addr + 3)]);
        let (lowest, highest) = (word(xl330::MIN_POSITION_LIMIT), word(xl330::MAX_POSITION_LIMIT));
        let allowed = lowest..=highest;
        let reaches = |rad: f32| place.to_steps(rad).is_some_and(|steps| allowed.contains(&steps));
        let checks = [
            ("model", model == xl330::MODEL),
            ("firmware too old for Fast Sync Read", self.governor.config.read_kind == SyncReadKind::Separate || firmware >= FAST_READ_FIRMWARE),
            ("direction in Drive Mode", (byte(xl330::DRIVE_MODE) & 1 != 0) == place.drive_mode_reversed),
            ("Operating Mode", byte(xl330::OPERATING_MODE) == POSITION_MODE),
            ("Homing Offset", word(xl330::HOMING_OFFSET) == place.homing_offset),
            // The servo would refuse goals that the map allows.
            ("position limits", GOALS.contains(&lowest) && GOALS.contains(&highest) && reaches(place.min_rad) && reaches(place.max_rad)),
            ("Shutdown", !byte(xl330::SHUTDOWN) & SHUTDOWN_MASK & !self.governor.config.supply.benign_errors() == 0),
            ("torque on at power-up", byte(STARTUP_CONFIGURATION) & 1 == 0),
            // Any more, over some thirty replies, and a step does not fit its 20 ms.
            ("Return Delay Time", byte(xl330::RETURN_DELAY) == 0),
        ];
        checks.iter().find(|(_, holds)| !holds).map_or(Ok(()), |(what, _)| Err(Fault::WrongServo(servo, what)))
    }

    // ---- The step ----

    /// One control step, to be called every 20 ms. `imu` is the newest sample there is, old or not;
    /// take `now_us` after it, as one from the future is not believed.
    ///
    /// Takes about 10 ms of a 1 Mbaud bus while there is torque, if the servos' Return Delay Time is
    /// 0, and 2 ms more on a pack, where every servo is asked what its error is. The step that checks
    /// the fleet before a start, and one that stops while servos are dead, take longer: give the step
    /// after it the time that it is by then, and a new sample. A start takes four steps.
    pub fn tick(&mut self, now_us: u64, imu: Option<ImuSample>) {
        self.just_off = false;
        self.step(now_us, imu);
        // What a stop in this step confirmed is no answer to one that is yet to come.
        self.just_off = false;
    }

    fn step(&mut self, now_us: u64, imu: Option<ImuSample>) {
        self.keep_time(now_us);
        self.take_imu(imu);
        self.watch_hand();
        if self.needs_silence() {
            return self.stop_again();
        }
        self.read_servos();
        if let Some(volts) = self.mean_supply() {
            self.supply_v += (volts - self.supply_v) * if self.supply_v == 0.0 { 1.0 } else { 0.05 };
        }
        if self.powered() {
            match self.drive_servos() {
                Ok(()) => {}
                Err(Halt::Fault(fault)) => self.fail(fault),
                Err(Halt::PickedUp) => self.go_limp_in_hand(),
            }
        } else if self.is_stopping() {
            self.ask_the_rest();
        } else if let Some(next) = self.pending {
            let started = match self.reboot_faulted() {
                Ok(true) => return self.watch_limp(),
                Ok(false) => {
                    self.may_push();
                    self.start(next)
                }
                Err(fault) => Err(fault),
            };
            match started {
                Ok(false) => {}
                Ok(true) => {
                    (self.pending, self.engaged) = (None, None);
                    (self.state, self.fault, self.hold) = (State::Homing(next), None, Hold::None);
                    if next == Next::StandUp {
                        self.start_ramp();
                    }
                }
                Err(fault) => {
                    self.release();
                    self.fault = Some(fault);
                }
            }
        } else {
            self.watch_limp();
        }
    }

    /// Whose torque is read back in this step: one that was away or gave no answer, if there is any,
    /// and always the next in turn. So no servo can keep another from its turn. Left out are those that a
    /// stop still asks, and those that restart and are not back yet.
    fn torque_checks(&mut self) -> [Option<Servo>; 2] {
        let restarting = if let Reboot::Waiting { servos, .. } = self.reboot { servos } else { 0 };
        let is_left_out = |i: &usize| self.unconfirmed >> i & 1 != 0 || (restarting >> i & 1 != 0 && self.readings[*i].silent > 0);
        let (turn, last) = (usize::from(self.torque_turn), usize::from(self.torque_again));
        let mut after_last = (1..=SERVOS).map(|i| (last + i) % SERVOS);
        let again = after_last.find(|i| *i != turn && self.torque_due >> i & 1 != 0 && !is_left_out(i));
        let in_turn = Some(turn).filter(|i| !is_left_out(i));
        self.torque_turn = ((turn + 1) % SERVOS) as u8;
        self.torque_again = again.unwrap_or(last) as u8;
        [again, in_turn].map(|i| i.map(|i| Servo::ALL[i]))
    }

    /// Reads one servo's registers from Torque Enable on. False if it gave no answer, which makes it
    /// due again, and an error once it gave none for too long.
    fn read_torque(&mut self, servo: Servo, items: &mut [u8]) -> Result<bool, Fault> {
        let i = servo as usize;
        if self.bus.read(self.map.get(servo).id, xl330::TORQUE_ENABLE, items).is_ok() {
            self.torque_unread[i] = 0;
            self.torque_due &= !(1 << i);
            return Ok(true);
        }
        self.torque_unread[i] = self.torque_unread[i].saturating_add(1);
        self.torque_due |= 1 << i;
        if self.torque_unread[i] >= self.governor.config.lost_ticks { Err(Fault::ServoLost(servo)) } else { Ok(false) }
    }

    /// Reads torque back while there should be none. A servo that restarts may turn it on by itself.
    fn watch_limp(&mut self) {
        for servo in self.torque_checks().into_iter().flatten() {
            let mut torque = [0];
            match self.read_torque(servo, &mut torque) {
                Ok(true) if torque != [0] => {
                    self.may_push();
                    return self.stop(Fault::NotOff(servo));
                }
                Ok(_) => {}
                Err(_) => {
                    // What it once confirmed holds no more.
                    self.may_push();
                    return self.release();
                }
            }
        }
    }

    fn keep_time(&mut self, now_us: u64) {
        if self.ticked && now_us > self.now_us {
            let since = now_us - self.now_us;
            let late = since.saturating_add(TICK_US / 2) / TICK_US;
            self.missed = self.missed.saturating_add(late.saturating_sub(1).min(u64::from(u32::MAX)) as u32);
            let hz = 1e6 / since as f32;
            self.loop_hz += (hz - self.loop_hz) * if self.loop_hz == 0.0 { 1.0 } else { 0.05 };
        }
        (self.now_us, self.ticked) = (now_us, true);
    }

    fn take_imu(&mut self, sample: Option<ImuSample>) {
        // One from the future would stay recent for too long, and keep out those that follow.
        match sample.filter(|sample| sample.is_sound() && sample.at_us <= self.now_us) {
            Some(sample) if self.imu.is_none_or(|last| sample.at_us > last.at_us) => self.imu = Some(sample),
            _ => self.imu_stale = self.imu_stale.saturating_add(1),
        }
    }

    /// Whether it lies at rest. In a hand that ends it.
    fn watch_hand(&mut self) {
        let (config, imu) = (&self.governor.config.pickup, self.attitude().and(self.imu));
        self.pickup.watch_body(config, imu.map(|imu| [length(imu.gyro_rad_s), imu.feels_g]));
        if self.pickup.is_picked_up() && self.pickup.has_rested(config.rest_ticks) {
            self.set_down();
        }
    }

    /// The body's attitude if it is recent: gravity and turning rate.
    fn attitude(&self) -> Option<([f32; 3], [f32; 3])> {
        self.attitude_at(self.now_us)
    }

    fn attitude_at(&self, now_us: u64) -> Option<([f32; 3], [f32; 3])> {
        let imu = self.imu?;
        if now_us.checked_sub(imu.at_us)? > self.governor.config.imu_timeout_us {
            return None;
        }
        Some((projected_gravity(imu.rotation), imu.gyro_rad_s))
    }

    fn is_upright(&self) -> bool {
        self.attitude().is_some_and(|(gravity, _)| gravity[2] < UPRIGHT_Z)
    }

    fn read_servos(&mut self) {
        let Self { bus, map, readings, torque_due, .. } = self;
        for reading in readings.iter_mut() {
            reading.silent = reading.silent.saturating_add(1);
        }
        let asked = bus.sync_read(self.governor.config.read_kind, BLOCK.0, BLOCK.1, map.ids(), &mut |i, item| {
            let Ok(item) = item else { return };
            let Some(motion) = xl330::TelemetryBlock::parse(&item.data[..xl330::TelemetryBlock::SHORT.1]) else { return };
            let place = &map.servos()[i];
            if readings[i].silent > 2 {
                // It may have restarted, so its torque is looked at out of turn.
                *torque_due |= 1 << i;
            }
            readings[i] = ServoReading {
                rad: place.to_radians(motion.position),
                rad_s: place.to_rad_s(motion.velocity),
                current_ma: f32::from(motion.current_ma),
                volts: f32::from(u16::from_le_bytes([item.data[VOLTAGE_AT], item.data[VOLTAGE_AT + 1]])) / 10.0,
                temp_c: item.data[BLOCK.1 - 1],
                alert: item.status.alert(),
                unexplained: readings[i].unexplained,
                silent: 0,
            };
        });
        self.bus_errors = if asked == Ok(SERVOS) { 0 } else { self.bus_errors.saturating_add(1) };
        self.explain_alerts();
    }

    /// Asks the servos that have just reported an error which one it is, if any is benign.
    fn explain_alerts(&mut self) {
        let (mut ids, mut asked, mut count) = ([0; SERVOS], [0; SERVOS], 0);
        let benign = self.bus.config.benign_errors;
        for (i, reading) in self.readings.iter_mut().enumerate().filter(|(_, reading)| reading.silent == 0) {
            if !reading.alert {
                reading.unexplained = 0;
            } else if benign != 0 {
                (ids[count], asked[count]) = (self.map.ids()[i], i);
                count += 1;
                // Until it says so.
                (reading.alert, reading.unexplained) = (false, reading.unexplained.saturating_add(1));
            }
        }
        if count == 0 {
            return;
        }
        let Self { bus, readings, governor, .. } = self;
        // A request that is refused explains nothing.
        _ = bus.sync_read(governor.config.read_kind, xl330::HARDWARE_ERROR, 1, &ids[..count], &mut |k, item| {
            let Ok(&[errors]) = item.map(|item| item.data) else { return };
            let reading = &mut readings[asked[k]];
            (reading.alert, reading.unexplained) = (errors & !benign != 0, 0);
        });
    }

    /// The mean over the servos that have just answered.
    fn mean_supply(&self) -> Option<f32> {
        let heard = || self.readings.iter().filter(|reading| reading.silent == 0);
        let count = heard().count();
        (count > 0).then(|| heard().map(|reading| reading.volts).sum::<f32>() / count as f32)
    }

    fn drive_servos(&mut self) -> Result<(), Halt> {
        self.governor.servos(&self.readings, false)?;
        self.governor.supply(&self.readings, false)?;
        self.check_torque()?;
        let unknown = self.recover_goals();
        let mut goals = self.decide()?;
        let beak = self.map.get(Servo::Beak);
        // On the way to the pose it closes, or a beak that is always told to move would never let it arrive.
        let open = match self.state {
            State::Homing(_) => 0.0,
            State::Balancing(PolicySlot::GroundPick) => self.pick_beak().max(self.beak),
            _ => self.beak,
        };
        goals.rad[Servo::Beak as usize] = beak.min_rad + open * (beak.max_rad - beak.min_rad);
        Ok(self.send(&goals, unknown)?)
    }

    /// How far the ground pick opens the beak at this step: it closes on what it came for.
    fn pick_beak(&self) -> f32 {
        let t = f32::from(self.steps) * TICK_S;
        if (PICK_BEAK_S[0]..PICK_BEAK_S[1]).contains(&t) { 1.0 } else { 0.0 }
    }

    /// Reads torque and watchdog back. A servo that was restarted answers as if all were well, and
    /// nothing answers a Sync Write that a tripped one ignores.
    fn check_torque(&mut self) -> Result<(), Fault> {
        const WATCHDOG_AT: usize = (xl330::BUS_WATCHDOG - xl330::TORQUE_ENABLE) as usize;
        for servo in self.torque_checks().into_iter().flatten() {
            let mut items = [0; WATCHDOG_AT + 1];
            if !self.read_torque(servo, &mut items)? {
                continue;
            }
            if items[0] != 1 {
                return Err(Fault::ServoDropped(servo));
            }
            if items[WATCHDOG_AT] != self.governor.config.bus_watchdog {
                return Err(Fault::WatchdogTripped(servo));
            }
        }
        Ok(())
    }

    fn decide(&mut self) -> Result<Goals, Halt> {
        let config = self.governor.config;
        let pose = Goals { rad: standing(), gain: POSE_GAIN, pace: Pace::AtMost(config.homing_rad_s) };
        match self.state {
            State::Homing(next) => {
                if next == Next::StandUp {
                    self.check_rise()?;
                }
                let goals = if next == Next::StandUp { self.ramp()? } else { pose };
                let closed = self.map.get(Servo::Beak).min_rad;
                // An unconfirmed goal may lead away from the pose.
                let there = self.unsent == [0; SERVOS] && self.goals.iter().zip(STANDING.iter().chain(&[closed])).all(|(goal, pose)| (goal - pose).abs() < 1e-3);
                if there && (next != Next::StandUp || self.is_ready_to_rise()) {
                    self.arrive(next)?;
                }
                Ok(goals)
            }
            State::Holding => {
                approach(&mut self.head_applied, &self.head, |_| config.head_rad_s * TICK_S);
                let mut pose = pose;
                for (goal, turn) in pose.rad[Servo::NeckPitch as usize..].iter_mut().zip(&self.head_applied) {
                    *goal += turn;
                }
                Ok(Goals { pace: Pace::AtMost(config.head_rad_s), ..pose })
            }
            State::Falling { steps } => {
                self.check_rise()?;
                if let (Some(joint), YIELD_SOFT_TICKS..) = (self.lacks_gain(YIELD_GAIN), steps) {
                    return Err(Fault::StaysStiff(joint).into());
                }
                if steps >= YIELD_STILL_TICKS.into() && self.pickup.has_rested(YIELD_STILL_TICKS) {
                    self.start_ramp();
                } else if steps >= YIELD_MOST_TICKS {
                    return Err(Halt::PickedUp);
                } else {
                    self.state = State::Falling { steps: steps + 1 };
                }
                // Every joint softly where it is.
                Ok(Goals { rad: self.measured(), gain: YIELD_GAIN, pace: Pace::AtMost(f32::MAX) })
            }
            State::Balancing(slot) => self.balance(slot),
            State::Limp | State::Stopped => Ok(Goals { rad: self.goals, ..pose }),
        }
    }

    fn measured(&self) -> [f32; SERVOS] {
        self.readings.map(|reading| reading.rad)
    }

    /// To the standing pose from where the joints are now, and then the `StandUp` policy.
    fn start_ramp(&mut self) {
        self.state = State::Homing(Next::StandUp);
        self.ramp = Ramp { from: core::array::from_fn(|i| self.readings[i].rad), steps: 0 };
    }

    /// The next step of that way. Its last steps bring the policy's gain.
    fn ramp(&mut self) -> Result<Goals, Fault> {
        let steps = self.ramp.steps.saturating_add(1);
        self.ramp.steps = steps;
        // The policy never pushes off with one leg stiffer than the other, so a joint that does not take
        // its gain ends the way, after as long as one that takes no goals.
        if steps > RAMP_TICKS + u16::from(self.governor.config.lost_ticks) {
            if let Some(joint) = self.lacks_gain(PolicySlot::StandUp.gain()) {
                return Err(Fault::StaysStiff(joint));
            }
        }
        let part = (f32::from(steps) / f32::from(RAMP_TICKS)).min(1.0);
        let mut rad = standing();
        for (goal, from) in rad.iter_mut().zip(&self.ramp.from) {
            *goal = from + part * (*goal - from);
        }
        let gain = if steps > RAMP_TICKS - GAIN_TICKS { PolicySlot::StandUp.gain() } else { POSE_GAIN };
        Ok(Goals { rad, gain, pace: Pace::AtMost(f32::MAX) })
    }

    fn is_ready_to_rise(&self) -> bool {
        self.ramp.steps > RAMP_TICKS && self.lacks_gain(PolicySlot::StandUp.gain()).is_none()
    }

    /// The first joint that is not known to have this gain, in the order that they are sent.
    fn lacks_gain(&self, gain: u16) -> Option<Servo> {
        GAIN_ORDER.into_iter().find(|joint| self.gains[*joint as usize] != gain)
    }

    /// Whether the duck may get up: it takes a recent attitude, cool servos and a sound supply, from
    /// before the torque until it stands.
    fn check_rise(&mut self) -> Result<(), Fault> {
        self.attitude().ok_or(Fault::ImuLost)?;
        self.hold = self.governor.spares(&self.readings);
        if self.hold == Hold::None { Ok(()) } else { Err(Fault::StandUpFailed) }
    }

    /// In the standing pose: on to what it was taken for.
    fn arrive(&mut self, next: Next) -> Result<(), Fault> {
        self.head_applied = [0.0; 4];
        let near = self.readings[..JOINTS].iter().zip(&STANDING).all(|(reading, pose)| (reading.rad - pose).abs() < NEAR_POSE_RAD);
        match next {
            Next::Hold => self.state = State::Holding,
            Next::Balance if near && self.is_upright() => {
                self.forget();
                self.run(self.resting_slot());
            }
            Next::Balance => (self.state, self.hold) = (State::Holding, Hold::NotUpright),
            Next::StandUp => {
                self.forget();
                self.run(PolicySlot::StandUp);
            }
        }
        Ok(())
    }

    // ---- Balancing ----

    /// Forgets what ran before: the next policy starts from the standing pose.
    fn forget(&mut self) {
        (self.last_action, self.drive_applied) = ([0.0; JOINTS], [0.0; 3]);
        self.targets = POLICY_JOINTS.map(|joint| STANDING[joint as usize]);
        self.fall = FallGuard::default();
        self.pickup.forget_legs();
    }

    /// Goes on from the last policy's action and targets, as in training.
    fn run(&mut self, slot: PolicySlot) {
        (self.state, self.steps, self.rising) = (State::Balancing(slot), 0, false);
    }

    fn resting_slot(&self) -> PolicySlot {
        if self.has(PolicySlot::Stand) { PolicySlot::Stand } else { PolicySlot::Walk }
    }

    fn balance(&mut self, slot: PolicySlot) -> Result<Goals, Halt> {
        let (gravity, gyro) = self.attitude().ok_or(Fault::ImuLost)?;
        let fell = self.fall.update(gravity, gyro);
        // A lost reply tells nothing of the legs.
        if self.unsent == [0; SERVOS] && self.readings.iter().all(|reading| reading.silent == 0) {
            let legs = LegDrive { readings: &self.readings, goals: &self.goals, gains: &self.gains, supply_v: self.supply_v };
            // Before the fall guard has its say: a duck that is tilted in a hand does not fall.
            if self.pickup.watch_legs(&self.governor.config.pickup, slot, &legs, gravity, self.imu.map_or(1.0, |imu| imu.feels_g)) {
                return Err(Halt::PickedUp);
            }
        }
        if slot == PolicySlot::StandUp {
            if self.fall.armed() {
                self.fault = None;
                self.run(self.resting_slot());
            } else if self.steps >= STAND_UP_TICKS || self.pickup.waves() {
                if self.stand_ups_left == 0 {
                    return Err(Fault::StandUpFailed.into());
                }
                self.check_rise()?;
                if self.stand_ups_left != OnFall::UNTIL_UP - 1 {
                    self.stand_ups_left -= 1;
                }
                if self.pickup.waves() {
                    // On its back on the floor, or in a hand: yielding tells.
                    self.pickup.forget_legs();
                    self.state = State::Falling { steps: 0 };
                    return Ok(Goals { rad: self.measured(), gain: YIELD_GAIN, pace: Pace::AtMost(f32::MAX) });
                }
                // Again from the pose, at once: it lies already, and has nothing to yield to. What the joints
                // pushed against is let go of in this step.
                self.start_ramp();
                return Ok(Goals { rad: self.measured(), gain: POSE_GAIN, pace: Pace::Follow });
            }
        } else if fell {
            return Err(Fault::Fell.into());
        }
        let spares = self.governor.spares(&self.readings);
        if spares != Hold::None {
            self.cut_short(spares)?;
        }
        let slot = self.steer(spares);
        let observation = self.observe(slot, gravity, gyro);
        Ok(self.think(slot, &observation)?)
    }

    /// Ends a skill that takes more than the servos can spare. A seated duck rises first: no policy
    /// that stands can take over from there.
    fn cut_short(&mut self, spares: Hold) -> Result<(), Fault> {
        match self.state {
            State::Balancing(PolicySlot::StandUp) => {
                self.hold = spares;
                return Err(Fault::StandUpFailed);
            }
            State::Balancing(PolicySlot::SitToggle) if !self.rising => (self.rising, self.steps) = (true, 0),
            State::Balancing(PolicySlot::GroundPick | PolicySlot::KickLeft | PolicySlot::KickRight) => self.run(self.resting_slot()),
            _ => {}
        }
        Ok(())
    }

    /// Moves the commands on by one step and settles which policy runs.
    fn steer(&mut self, spares: Hold) -> PolicySlot {
        let config = self.governor.config;
        let State::Balancing(slot) = self.state else { return PolicySlot::Stand };
        let steerable = matches!(slot, PolicySlot::Walk | PolicySlot::Stand);
        let driven = self.drive != [0.0; 3];
        // A command from the future is as old as one from the past.
        self.hold = if driven && self.now_us.abs_diff(self.drive_at_us) > config.deadman_us {
            self.drive = [0.0; 3];
            Hold::Deadman
        } else if spares != Hold::None {
            spares
        } else if driven && !steerable {
            Hold::Skill
        } else if driven || matches!(self.hold, Hold::Hot | Hold::LowSupply) {
            Hold::None
        } else {
            self.hold
        };
        let wanted = if self.hold == Hold::None { self.drive } else { [0.0; 3] };
        if steerable {
            approach(&mut self.drive_applied, &wanted, |i| config.drive_rate[i] * TICK_S);
        } else {
            self.drive_applied = [0.0; 3];
        }
        approach(&mut self.head_applied, &self.head, |_| config.head_rad_s * TICK_S);
        if steerable {
            let wanted = if self.walks() { PolicySlot::Walk } else { self.resting_slot() };
            if wanted != slot {
                self.run(wanted);
            }
            return wanted;
        }
        slot
    }

    /// What the policy sees, in the order that it was trained with.
    fn observe(&self, slot: PolicySlot, gravity: [f32; 3], gyro: [f32; 3]) -> Observation {
        let mut out = [0.0; observation::SIZE];
        let mut put = |start: usize, values: &[f32]| out[start..start + values.len()].copy_from_slice(values);
        put(observation::GYRO, &gyro);
        put(observation::GRAVITY, &gravity);
        put(observation::POSITION, &POLICY_JOINTS.map(|joint| self.readings[joint as usize].rad - STANDING[joint as usize]));
        put(observation::VELOCITY, &POLICY_JOINTS.map(|joint| self.readings[joint as usize].rad_s));
        put(observation::LAST_ACTION, &self.last_action);
        match slot {
            PolicySlot::Walk | PolicySlot::Stand => {
                let [height, roll, pitch] = self.body;
                put(observation::COMMAND, &self.drive_applied);
                put(observation::HEAD, &self.head_applied);
                put(observation::BODY, &[0.0, 0.0, height, roll, pitch, 0.0]);
            }
            PolicySlot::SitToggle => {
                put(observation::COMMAND, &[if self.rising { 0.0 } else { 1.0 }]);
                put(observation::HEAD, &self.head_applied);
            }
            PolicySlot::GroundPick => {
                let (sine, cosine) = sin_cos_turns((f32::from(self.steps) * TICK_S / PICK_PERIOD_S).min(PICK_END));
                put(observation::COMMAND, &[sine, cosine]);
            }
            PolicySlot::StandUp | PolicySlot::KickLeft | PolicySlot::KickRight => {}
        }
        out
    }

    /// Runs the policy and turns its action into goals.
    fn think(&mut self, slot: PolicySlot, observation: &Observation) -> Result<Goals, Fault> {
        let Some(loaded) = &self.policies[slot as usize] else { return Err(Fault::Policy(PolicyError::Missing)) };
        let mut action = [0.0; JOINTS];
        loaded.net.eval(observation, &mut action, &mut Scratch::default()).map_err(Fault::Policy)?;
        // The servos push by their supply, so on a weak one the actions grow.
        let (nominal_v, [lowest_v, highest_v]) = self.governor.config.supply.action_volts();
        let scale = slot.action_scale() * nominal_v / self.supply_v.clamp(lowest_v, highest_v);
        let mut rad = standing();
        for (i, joint) in POLICY_JOINTS.into_iter().enumerate() {
            let place = self.map.get(joint);
            let share = if joint as usize >= Servo::NeckPitch as usize { HEAD_SHARE } else { LEGS_SHARE };
            let wanted = STANDING[joint as usize] + scale * action[i];
            if !wanted.is_finite() {
                return Err(Fault::Policy(PolicyError::NotFinite));
            }
            // Within the limits already here, or a wild action would hold the target for many steps.
            self.targets[i] += share * (wanted.clamp(place.min_rad, place.max_rad) - self.targets[i]);
            rad[joint as usize] = self.targets[i];
        }
        self.last_action = action;
        self.steps = self.steps.saturating_add(1);
        let over = slot.duration().is_some_and(|ticks| self.steps >= ticks) || (self.rising && self.steps >= RISE_TICKS);
        if over {
            self.run(self.resting_slot());
        }
        Ok(Goals { rad, gain: slot.gain(), pace: Pace::Follow })
    }

    // ---- Goals ----

    /// Asks the servos whose last goal is not confirmed which one they have. What went out before
    /// never goes out again: since then the duck may have been told to stop moving, or to move
    /// slower. Returns those that did not say, a bit each.
    fn recover_goals(&mut self) -> u16 {
        let (mut ids, mut asked, mut count, mut unknown) = ([0; SERVOS], [0; SERVOS], 0, 0);
        for i in (0..SERVOS).filter(|i| self.unsent[*i] > 0) {
            unknown |= 1 << i;
            if self.readings[i].silent <= 1 {
                (ids[count], asked[count]) = (self.map.ids()[i], i);
                count += 1;
            }
        }
        if count == 0 {
            return unknown;
        }
        let Self { bus, map, goals, governor, .. } = self;
        // A request that is refused tells nothing, and leaves them unknown.
        _ = bus.sync_read(governor.config.read_kind, xl330::GOAL_POSITION, 4, &ids[..count], &mut |k, item| {
            let Some(steps) = item.ok().and_then(|item| item.data.first_chunk()) else { return };
            let (i, steps) = (asked[k], i32::from_le_bytes(*steps));
            let place = &map.servos()[i];
            if place.to_steps(goals[i]) != Some(steps) {
                goals[i] = place.to_radians(steps);
            }
            unknown &= !(1 << i);
        });
        unknown
    }

    /// Limits every goal against the one that its servo has, and sends it. A servo whose goal is
    /// unknown gets none: from there the new one could be further than a step may go.
    fn send(&mut self, goals: &Goals, unknown: u16) -> Result<(), Fault> {
        let (mut to, mut ids, mut limited, mut count) = ([Servo::Beak; SERVOS], [0; SERVOS], [0.0; SERVOS], 0);
        let mut data = [0; 4 * SERVOS];
        for (i, servo) in Servo::ALL.into_iter().enumerate() {
            let place = self.map.get(servo);
            // The beak keeps its own speed whatever the joints do, once the duck has its pose.
            let pace = match self.state {
                _ if servo != Servo::Beak => goals.pace,
                State::Homing(_) => Pace::AtMost(self.governor.config.homing_rad_s),
                _ => Pace::AtMost(f32::MAX),
            };
            let next = match pace {
                Pace::AtMost(rad_s) => place.limit(goals.rad[i], self.goals[i], rad_s),
                Pace::Follow => place.follow(goals.rad[i], self.goals[i]),
            };
            let not_finite = Fault::Policy(PolicyError::NotFinite);
            let goal = next.ok_or(not_finite)?;
            let steps = place.to_steps(goal).ok_or(not_finite)?;
            // One that has been silent for longer would cost the others its timeouts.
            if unknown >> i & 1 != 0 || self.readings[i].silent > 1 {
                if self.unsent[i] > 0 {
                    self.note_sent(servo, goal, Err(DxlError::Timeout))?;
                }
                continue;
            }
            (to[count], ids[count], limited[count]) = (servo, place.id, goal);
            data[4 * count..4 * count + 4].copy_from_slice(&steps.to_le_bytes());
            count += 1;
        }
        let (to, ids, data) = (&to[..count], &ids[..count], &data[..4 * count]);
        if count > 0 {
            let taken = match self.bus.sync_write(xl330::GOAL_POSITION, 4, ids, data) {
                Ok(()) => self.read_goals_back(ids, data),
                Err(DxlError::SyncWriteForbidden) => {
                    for (k, goal) in data.chunks_exact(4).enumerate() {
                        // A fault stops the duck before any other servo is told to move.
                        let taken = self.bus.write(ids[k], xl330::GOAL_POSITION, goal).map(|_| ());
                        self.note_sent(to[k], limited[k], taken)?;
                    }
                    self.send_gains(goals.gain);
                    return Ok(());
                }
                Err(error) => [Err(error); SERVOS],
            };
            for (k, servo) in to.iter().enumerate() {
                self.note_sent(*servo, limited[k], taken[k])?;
            }
        }
        self.send_gains(goals.gain);
        Ok(())
    }

    /// Whether each servo has the goal of a Sync Write, which nothing answers.
    fn read_goals_back(&mut self, ids: &[u8], data: &[u8]) -> [Result<(), DxlError>; SERVOS] {
        let mut taken = [Err(DxlError::Timeout); SERVOS];
        let kind = self.governor.config.read_kind;
        let asked = self.bus.sync_read(kind, xl330::GOAL_POSITION, 4, ids, &mut |k, item| {
            taken[k] = item.and_then(|item| if item.data == &data[4 * k..4 * k + 4] { Ok(()) } else { Err(DxlError::UnexpectedReply) });
        });
        if let Err(error) = asked { [Err(error); SERVOS] } else { taken }
    }

    fn note_sent(&mut self, servo: Servo, goal: f32, sent: Result<(), DxlError>) -> Result<(), Fault> {
        let i = servo as usize;
        let Err(error) = sent else {
            (self.goals[i], self.unsent[i]) = (goal, 0);
            return Ok(());
        };
        self.unsent[i] = self.unsent[i].saturating_add(1);
        let for_good = matches!(error, DxlError::Device { .. } | DxlError::GoalNotPrepared);
        if for_good || self.unsent[i] >= self.governor.config.lost_ticks { Err(Fault::GoalRefused(servo, error)) } else { Ok(()) }
    }

    fn send_gains(&mut self, gain: u16) {
        for _ in 0..GAINS_PER_TICK {
            let Some(joint) = self.lacks_gain(gain) else { return };
            let i = joint as usize;
            if self.bus.write(self.map.ids()[i], xl330::POSITION_P_GAIN, &gain.to_le_bytes()).is_err() {
                // Again in the next step.
                return;
            }
            self.gains[i] = gain;
        }
    }

    // ---- Telemetry ----

    /// The duck as [`Message::State`] tells it. What the controller does not measure is zero: the
    /// caller adds the processor's, the camera's and the battery pack's numbers.
    pub fn robot_state(&self) -> RobotState {
        let attitude = self.imu.map(|imu| (imu.rotation, imu.gyro_rad_s));
        let (rotation, gyro_rad_s) = attitude.unwrap_or((Quaternion { w: 1.0, x: 0.0, y: 0.0, z: 0.0 }, [0.0; 3]));
        let joints_rad = self.readings.map(|reading| reading.rad);
        let temps_c = self.readings.map(|reading| f32::from(reading.temp_c));
        let mode = self.mode();
        let hottest = Servo::ALL.into_iter().max_by_key(|servo| self.readings[*servo as usize].temp_c).unwrap_or(Servo::Beak);
        let running = if let State::Balancing(slot) = self.state { Some(slot) } else { None };
        let policy_mode = match running {
            Some(slot) => slot.name(),
            None if mode == WireMode::Idle => "held",
            None if self.is_stopping() => "stopping",
            None => "limp",
        };
        let model = running.and_then(|slot| self.policies[slot as usize]).map(|loaded| ShortStr::of(loaded.file.as_str()));
        // A servo that may still push matters more than why it was to stop.
        let unconfirmed = self.not_off().map(Fault::NotOff);
        let fault = unconfirmed.or(self.fault);
        let mut limited_by = ShortStr::of(fault.map_or(self.hold.name(), Fault::name));
        if let Some(servo) = fault.and_then(Fault::servo) {
            limited_by.push(": ");
            limited_by.push(servo.name());
        }
        // The protocol's last slot, the roulade, is always empty here.
        const SLOTS: [PolicySlot; POLICY_SLOTS - 1] =
            [PolicySlot::Walk, PolicySlot::Stand, PolicySlot::SitToggle, PolicySlot::GroundPick, PolicySlot::KickLeft, PolicySlot::KickRight];
        let mut policy_slots = [PolicySlotInfo::default(); POLICY_SLOTS];
        for (info, slot) in policy_slots.iter_mut().zip(SLOTS) {
            let file = self.policies[slot as usize].map(|loaded| loaded.file).unwrap_or_default();
            *info = PolicySlotInfo { model: file, active: running == Some(slot) };
        }
        RobotState {
            mode,
            fallen: self.attitude().is_some_and(|(gravity, _)| gravity[2] > -0.5),
            limp: mode == WireMode::Limp,
            picked_up: self.pickup.is_picked_up(),
            has_speaker: false,
            quat_wxyz: [rotation.w, rotation.x, rotation.y, rotation.z],
            gyro_rad_s,
            position_m: [0.0; 3],
            joints_rad,
            goals_rad: if self.powered() { self.goals } else { joints_rad },
            velocities_rad_s: self.readings.map(|reading| reading.rad_s),
            currents_ma: self.readings.map(|reading| reading.current_ma),
            temps_c,
            battery_v: 0.0,
            cpu_temp_c: 0.0,
            loop_hz: self.loop_hz,
            missed_ticks: self.missed,
            telemetry: Telemetry {
                policy_mode: ShortStr::of(policy_mode),
                policy_model: model.unwrap_or_default(),
                policy_slots,
                move_requested: self.drive,
                move_applied: self.drive_applied,
                limited_by,
                safety_gain: if self.powered() { self.gains[0] } else { 0 },
                motor_max_c: temps_c[hottest as usize],
                motor_mean_c: temps_c.iter().sum::<f32>() / SERVOS as f32,
                hottest_motor: ShortStr::of(hottest.name()),
                bus_consec_err: self.bus_errors,
                imu_stale: self.imu_stale,
                ..Telemetry::default()
            },
        }
    }
}
