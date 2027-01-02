//! Which servo is which, how far and how fast each may turn, and when the duck must stop.

use dxl2::{packet, xl330, IdSet, SyncReadKind};

/// Legs, neck and head: what a policy moves.
pub const JOINTS: usize = 14;
/// The joints, then the beak.
pub const SERVOS: usize = 15;
/// Seconds and microseconds in one control step.
pub const TICK_S: f32 = 0.02;
pub const TICK_US: u64 = 20_000;

/// The servos in the order of `DuckLinkV2` and of every array of fifteen here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Servo {
    LeftHipYaw,
    LeftHipRoll,
    LeftHipPitch,
    LeftKnee,
    LeftAnkle,
    RightHipYaw,
    RightHipRoll,
    RightHipPitch,
    RightKnee,
    RightAnkle,
    NeckPitch,
    HeadPitch,
    HeadYaw,
    HeadRoll,
    Beak,
}

impl Servo {
    pub const ALL: [Self; SERVOS] = [
        Self::LeftHipYaw,
        Self::LeftHipRoll,
        Self::LeftHipPitch,
        Self::LeftKnee,
        Self::LeftAnkle,
        Self::RightHipYaw,
        Self::RightHipRoll,
        Self::RightHipPitch,
        Self::RightKnee,
        Self::RightAnkle,
        Self::NeckPitch,
        Self::HeadPitch,
        Self::HeadYaw,
        Self::HeadRoll,
        Self::Beak,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::LeftHipYaw => "left_hip_yaw",
            Self::LeftHipRoll => "left_hip_roll",
            Self::LeftHipPitch => "left_hip_pitch",
            Self::LeftKnee => "left_knee",
            Self::LeftAnkle => "left_ankle",
            Self::RightHipYaw => "right_hip_yaw",
            Self::RightHipRoll => "right_hip_roll",
            Self::RightHipPitch => "right_hip_pitch",
            Self::RightKnee => "right_knee",
            Self::RightAnkle => "right_ankle",
            Self::NeckPitch => "neck_pitch",
            Self::HeadPitch => "head_pitch",
            Self::HeadYaw => "head_yaw",
            Self::HeadRoll => "head_roll",
            Self::Beak => "mouth",
        }
    }
}

/// The policies' joints in their own order: the neck and the head come between the legs.
pub const POLICY_JOINTS: [Servo; JOINTS] = [
    Servo::LeftHipYaw,
    Servo::LeftHipRoll,
    Servo::LeftHipPitch,
    Servo::LeftKnee,
    Servo::LeftAnkle,
    Servo::NeckPitch,
    Servo::HeadPitch,
    Servo::HeadYaw,
    Servo::HeadRoll,
    Servo::RightHipYaw,
    Servo::RightHipRoll,
    Servo::RightHipPitch,
    Servo::RightKnee,
    Servo::RightAnkle,
];

/// The standing pose that actions and joint positions are relative to, in [`Servo::ALL`]'s order.
/// The robot's right leg turns against its left.
pub const STANDING: [f32; JOINTS] = [0.0, -0.087, -0.458, -0.005, 0.453, 0.0, 0.087, 0.458, 0.005, -0.453, 0.349, 0.349, 0.0, 0.0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// Not a device ID, or used twice.
    Id(u8),
    /// Limits out of order, not finite, beyond the servo's turn, or without the standing pose.
    Limits(Servo),
    /// A threshold or a rate that makes no sense.
    Safety(&'static str),
}

/// One servo as it is built into the robot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ServoConfig {
    pub id: u8,
    /// The joint's angle runs against the servo's.
    pub reversed: bool,
    /// Drive Mode bit 0 as it must read. Another value turns the joint the other way.
    pub drive_mode_reversed: bool,
    /// Homing Offset as it must read, in steps. Another value moves the joint's zero.
    pub homing_offset: i32,
    /// Present Position with the joint at zero.
    pub zero_steps: i32,
    /// For the beak: closed, and wide open.
    pub min_rad: f32,
    pub max_rad: f32,
    /// On the way to a pose, holding one and yielding. A policy is held to [`FOLLOW_RAD_S`] instead.
    pub max_rad_s: f32,
}
const _: () = assert!(size_of::<ServoConfig>() <= 28 && !core::mem::needs_drop::<ServoConfig>());

/// The most that a policy may turn a goal. No XL330-M288 turns half as fast, so what the policy asks for goes through:
/// a lower limit would lag behind the action that it was trained to believe it took.
pub const FOLLOW_RAD_S: f32 = 40.0;

impl ServoConfig {
    fn sign(&self) -> f32 {
        if self.reversed { -1.0 } else { 1.0 }
    }

    /// The goal register for `rad`. `None` if that is no number.
    pub fn to_steps(&self, rad: f32) -> Option<i32> {
        let shift = self.zero_steps - xl330::CENTRE;
        xl330::radians_to_steps(self.sign() * rad, -shift, xl330::STEPS_PER_TURN - 1 - shift).map(|steps| steps + shift)
    }

    pub fn to_radians(&self, steps: i32) -> f32 {
        self.sign() * xl330::steps_to_radians(steps.saturating_sub(self.zero_steps - xl330::CENTRE))
    }

    /// From Present Velocity.
    pub fn to_rad_s(&self, velocity: i32) -> f32 {
        const RAD_S_PER_UNIT: f32 = 0.229 * core::f32::consts::TAU / 60.0;
        self.sign() * velocity as f32 * RAD_S_PER_UNIT
    }

    /// The goal nearest to `want` that the joint may be sent after `from`. One that starts outside
    /// its limits comes back in at the same speed. `None` if a number or a limit makes no sense:
    /// that must never become a goal.
    pub fn limit(&self, want: f32, from: f32, max_rad_s: f32) -> Option<f32> {
        let finite = [want, from, max_rad_s, self.min_rad, self.max_rad, self.max_rad_s].iter().all(|v| v.is_finite());
        if !(finite && self.min_rad <= self.max_rad && self.max_rad_s > 0.0 && max_rad_s >= 0.0) {
            return None;
        }
        let step = self.max_rad_s.min(max_rad_s) * TICK_S;
        let want = want.clamp(self.min_rad, self.max_rad);
        Some((from + (want - from).clamp(-step, step)).clamp(self.min_rad.min(from), self.max_rad.max(from)))
    }

    /// The same for a goal that is followed at [`FOLLOW_RAD_S`], whatever the joint's own speed.
    pub fn follow(&self, want: f32, from: f32) -> Option<f32> {
        Self { max_rad_s: FOLLOW_RAD_S, ..*self }.limit(want, from, FOLLOW_RAD_S)
    }
}

/// Every servo of the robot, checked.
///
/// There is no default, on purpose: the map belongs to one robot, and its board has it. Find the IDs of
/// another by moving each joint by hand with torque off: no check here can see two legs, or a leg and the
/// neck, swapped.
#[derive(Clone, Copy, Debug)]
pub struct ServoMap {
    servos: [ServoConfig; SERVOS],
    ids: [u8; SERVOS],
}

impl ServoMap {
    /// Takes the servos in [`Servo::ALL`]'s order.
    pub fn new(servos: [ServoConfig; SERVOS]) -> Result<Self, ConfigError> {
        let mut seen = IdSet::default();
        for (servo, config) in Servo::ALL.into_iter().zip(&servos) {
            if packet::check_device_id(config.id).is_err() || !seen.insert(config.id) {
                return Err(ConfigError::Id(config.id));
            }
            let rests_at = STANDING.get(servo as usize).copied().unwrap_or(config.min_rad);
            let ordered = config.min_rad < config.max_rad && (config.min_rad..=config.max_rad).contains(&rests_at);
            // A limit past the end of the turn comes back from the steps as another angle.
            let turn = 0..xl330::STEPS_PER_TURN;
            let reached = turn.contains(&config.zero_steps)
                && [config.min_rad, config.max_rad].into_iter().all(|rad| {
                    config.to_steps(rad).is_some_and(|steps| (config.to_radians(steps) - rad).abs() < 0.002)
                });
            if !ordered || !reached || !(config.max_rad_s > 0.0 && config.max_rad_s.is_finite()) {
                return Err(ConfigError::Limits(servo));
            }
        }
        Ok(Self { ids: servos.map(|servo| servo.id), servos })
    }

    pub fn ids(&self) -> &[u8; SERVOS] {
        &self.ids
    }

    pub fn servos(&self) -> &[ServoConfig; SERVOS] {
        &self.servos
    }

    pub fn get(&self, servo: Servo) -> &ServoConfig {
        &self.servos[servo as usize]
    }
}

/// The input voltage that an XL330 is rated for. 5.0 V is recommended.
pub const RATED_V: [f32; 2] = [3.7, 6.0];

/// A full two-cell pack.
pub const PACK_2S_V: f32 = 8.4;
/// All of a servo's Goal PWM.
pub const FULL_PWM: u16 = 885;

/// States that somebody measured the servos' supply, found an unregulated two-cell pack, and accepts
/// that the servos run above their rating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AboveRating(());

impl AboveRating {
    /// Call only for a robot whose servos were read, torque off, at that voltage. At [`FULL_PWM`] the
    /// motors get all of it too. What guards them then is their heat ([`Config::hot_c`] and
    /// [`Config::too_hot_c`]), the limits of the supply, and their own shutdown.
    pub fn accepted_by_operator() -> Self {
        Self(())
    }
}

/// What feeds the servos.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Supply {
    /// A rail within [`RATED_V`].
    #[default]
    Rated,
    /// The pack itself, up to [`PACK_2S_V`].
    Pack2S(AboveRating),
}

impl Supply {
    /// The hardware errors that stop nothing. A servo's own voltage limit is 7.0 V at most, so on a
    /// pack it always reports its supply. [`Config::servo_too_high_v`] and
    /// [`Config::servo_too_low_v`] watch that instead.
    pub(crate) fn benign_errors(self) -> u8 {
        if self == Self::Rated { 0 } else { xl330::SUPPLY_ERROR }
    }

    /// The voltage that actions are scaled for, and the lowest and highest measured one that is
    /// believed. For a pack they are the stock robot's.
    pub(crate) fn action_volts(self) -> (f32, [f32; 2]) {
        if self == Self::Rated { (5.0, [4.2, RATED_V[1]]) } else { (7.4, [6.0, PACK_2S_V]) }
    }
}

/// What the duck does once it is seen to fall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnFall {
    /// Torque off, until `Init`.
    Limp,
    /// Yields softly until it lies still, takes the standing pose and runs the `StandUp` policy. The
    /// pose and the policy come again until it is up, at most this many times for one fall, or for one
    /// request to stand up. [`Self::UNTIL_UP`] has no end but success, a stop, heat, a weak supply or a fault.
    StandUp { attempts: u8 },
}

impl OnFall {
    pub const UNTIL_UP: u8 = u8::MAX;

    pub(crate) fn attempts(self) -> u8 {
        if let Self::StandUp { attempts } = self { attempts } else { 0 }
    }
}

/// Thresholds and rates. The defaults are the stock robot's, where its settings tell them. Those
/// marked ESTIMATE are ours: measure them.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub read_kind: SyncReadKind,
    /// Walking stops when no drive command came for this long.
    pub deadman_us: u64,
    /// Balancing on an older IMU sample stops the duck. Two steps' time or more: to get up, one must
    /// stay recent for the whole step that turns torque on.
    pub imu_timeout_us: u64,
    /// Steps in a row that a servo may be silent, or refuse to take a goal.
    pub lost_ticks: u8,
    /// Bus Watchdog, in 20 ms, half a second at most. The servos stop by themselves if this loop
    /// dies. While a stop is unconfirmed the bus is left silent for longer than this between tries.
    pub bus_watchdog: u8,
    /// ESTIMATE. No walking and no skills from here on, and a stop from there. A servo shuts itself
    /// down at 70 C.
    pub hot_c: u8,
    pub too_hot_c: u8,
    pub supply: Supply,
    /// The servos' own supply as they measure it at their input, Present Input Voltage, and not the
    /// battery pack: for XL330s on a regulated 5.0 V rail. All lie within what `supply` allows. ESTIMATE:
    /// once any one servo is below the first the duck only stands, below the second or above the
    /// last it stops.
    pub servo_low_v: f32,
    pub servo_too_low_v: f32,
    /// How many steps the weakest servo's supply may sag below `servo_too_low_v`.
    pub sag_ticks: u8,
    pub servo_too_high_v: f32,
    pub on_fall: OnFall,
    /// Goal PWM of every servo, in 0.113 %. Lower it for a first run.
    pub goal_pwm: u16,
    pub beak_gain: u16,
    /// The way to the standing pose, rad/s. To get up, the joints take it all together in a fixed time.
    pub homing_rad_s: f32,
    /// ESTIMATE. Most forward, left (m/s) and turning left (rad/s), either way, and most change a second.
    pub drive_max: [f32; 3],
    pub drive_rate: [f32; 3],
    /// ESTIMATE. Neck, pitch, yaw, roll, from the standing pose, and most change a second of each.
    pub head_max: [f32; 4],
    pub head_rad_s: f32,
    /// ESTIMATE. Height (m), roll, pitch.
    pub body_max: [f32; 3],
    pub pickup: PickupConfig,
}

/// When the duck counts as picked up, and when as set down again. ESTIMATE, all of it: from a simulated duck
/// that walks, kicks, falls and is lifted under the stock policies. There its feet carry 2.8 N by
/// [`feet_load`](crate::safety::feet_load)'s measure, and -1 N in the air.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PickupConfig {
    /// Legs that carry less than this, N, and swing faster than that, rad/s in the mean of their joints, hang from
    /// something else. Each alone is normal: a splayed stand hides its load, and a fast walk swings.
    pub unloaded_n: f32,
    pub swinging_rad_s: f32,
    /// Over about how many steps they are averaged.
    pub ticks: u8,
    /// Something at rest turns slower than this, rad/s. A hand does not hold that still.
    pub rest_rad_s: f32,
    /// After so many steps at rest the duck counts as set down.
    pub rest_ticks: u8,
}
const _: () = assert!(size_of::<PickupConfig>() <= 16 && !core::mem::needs_drop::<PickupConfig>());

impl Default for PickupConfig {
    fn default() -> Self {
        Self { unloaded_n: 0.3, swinging_rad_s: 0.8, ticks: 14, rest_rad_s: 0.08, rest_ticks: 35 }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            read_kind: SyncReadKind::Separate,
            deadman_us: 500_000,
            imu_timeout_us: 2 * TICK_US,
            lost_ticks: 5,
            bus_watchdog: 5,
            hot_c: 60,
            too_hot_c: 68,
            supply: Supply::Rated,
            servo_low_v: 4.5,
            servo_too_low_v: 4.2,
            sag_ticks: 25,
            servo_too_high_v: RATED_V[1],
            on_fall: OnFall::Limp,
            goal_pwm: FULL_PWM,
            beak_gain: 200,
            homing_rad_s: 1.2,
            drive_max: [0.5, 0.3, 1.5],
            drive_rate: [1.5, 1.0, 5.0],
            head_max: [0.5, 0.5, 0.9, 0.5],
            head_rad_s: 2.5,
            body_max: [0.03, 0.17, 0.17],
            pickup: PickupConfig::default(),
        }
    }
}

impl Config {
    pub(crate) fn check(&self) -> Result<(), ConfigError> {
        let highest_v = if self.supply == Supply::Rated { RATED_V[1] } else { PACK_2S_V };
        let positive = |values: &[f32]| values.iter().all(|v| v.is_finite() && *v > 0.0);
        let rules = [
            // Above two steps' time, so that one late step does not trip the servos.
            ("bus_watchdog", (3..=25).contains(&self.bus_watchdog)),
            ("lost_ticks", (1..=25).contains(&self.lost_ticks)),
            ("imu_timeout_us", (2 * TICK_US..=10 * TICK_US).contains(&self.imu_timeout_us)),
            ("deadman_us", (TICK_US..=2_000_000).contains(&self.deadman_us)),
            ("temperature", self.hot_c <= self.too_hot_c && self.too_hot_c <= 70),
            (
                "servo voltage",
                RATED_V[0] <= self.servo_too_low_v
                    && self.servo_too_low_v <= self.servo_low_v
                    && self.servo_low_v < self.servo_too_high_v
                    && self.servo_too_high_v <= highest_v,
            ),
            ("sag_ticks", (1..=100).contains(&self.sag_ticks)),
            ("goal_pwm", (1..=FULL_PWM).contains(&self.goal_pwm)),
            ("homing_rad_s", positive(&[self.homing_rad_s])),
            ("drive", positive(&self.drive_max) && positive(&self.drive_rate)),
            ("head", positive(&self.head_max) && positive(&[self.head_rad_s])),
            ("body", positive(&self.body_max)),
            (
                "pickup",
                self.pickup.unloaded_n.is_finite()
                    && positive(&[self.pickup.swinging_rad_s, self.pickup.rest_rad_s])
                    && (1..=100).contains(&self.pickup.ticks)
                    && self.pickup.rest_ticks > 0,
            ),
        ];
        rules.iter().find(|(_, holds)| !holds).map_or(Ok(()), |(what, _)| Err(ConfigError::Safety(what)))
    }
}
