//! The speaker here is invented, with short time constants so that heating shows in seconds.

extern crate std;

use std::vec::Vec;

use super::model::Heat;
use super::*;

const FRAMES: usize = 64;
const RATE: u32 = 48_000;
const BLOCK_NS: u64 = 1_333_334;
const BOARD: BoardIdentity = BoardIdentity { board: 7, unit: 42 };
const READY: [AmpAnswer; 2] = [AmpAnswer::Ready; 2];

const LIMITS: ChannelLimits = ChannelLimits {
    full_scale_volts: 10.0,
    ambient_celsius: 40.0,
    coil_limit_celsius: 100.0,
    coil_kelvin_per_watt: 10.0,
    coil_seconds: 0.5,
    magnet_kelvin_per_watt: 5.0,
    magnet_seconds: 5.0,
    excursion_mm_per_volt: 0.02,
    excursion_limit_mm: 0.5,
    impedance_min_ohm: 3.0,
    impedance_max_ohm: 40.0,
    volts_max: 14.0,
    amps_max: 4.0,
    signal_floor_volts: 0.05,
};
const UNIT: ChannelCalibration = ChannelCalibration { coil_ohm: 4.0, volts_per_lsb: 0.0005, amps_per_lsb: 0.000125 };
const DEADLINES: Deadlines = Deadlines { telemetry_ns: 10_000_000, service_ns: 5_000_000, mute_latency_ns: 1_000_000 };

fn profile_with(limits: ChannelLimits, unit: ChannelCalibration) -> Result<SpeakerProfile<2>, ProfileError> {
    SpeakerProfile::new(BOARD, RATE, DEADLINES, [LIMITS, limits], [UNIT, unit])
}

fn profile() -> SpeakerProfile<2> {
    profile_with(LIMITS, UNIT).unwrap()
}

/// A square wave at `volts`, as the converters would read it into a coil of 4 ohm.
struct Sense {
    volts: [i16; FRAMES],
    amps: [i16; FRAMES],
}

impl Sense {
    fn at(volts: f64) -> Self {
        let wave = |lsb: f64| core::array::from_fn(|n| if n % 2 == 0 { lsb as i16 } else { -lsb as i16 });
        Self { volts: wave((volts / 0.0005).max(2.0)), amps: wave((volts / 4.0 / 0.000125).max(2.0)) }
    }

    fn amp(&self) -> AmpSense<'_> {
        AmpSense { volts: &self.volts, amps: &self.amps }
    }
}

struct Rig<'a> {
    protector: Protector<'a, 2>,
    watchdog: Watchdog<'a, 2>,
    now: u64,
    /// Volts of the last block played.
    volts: f64,
}

impl<'a> Rig<'a> {
    fn new(shared: &'a Shared<2>) -> Self {
        let watchdog = shared.watchdog(&profile());
        Self { protector: Protector::new(shared, profile()).unwrap(), watchdog, now: 1_000_000_000, volts: 0.0 }
    }

    /// Muted for a minute, so the coils are cold, then the asked state.
    fn in_state(shared: &'a Shared<2>, state: State) -> Self {
        let mut rig = Self::new(shared);
        rig.start();
        rig.protector.stop(rig.now);
        rig.now += 60_000_000_000;
        match state {
            State::Muted => {}
            State::Priming => rig.start(),
            State::Active => {
                rig.start();
                while rig.protector.state() != State::Active {
                    let _ = rig.block(0.5);
                }
            }
            State::Latched => rig.protector.fault(rig.now, Fault::ClockLost),
        }
        assert_eq!(rig.protector.state(), state);
        rig
    }

    fn start(&mut self) {
        let _ = self.watchdog.check(self.now);
        self.protector.start(self.now, BOARD, READY).unwrap();
        self.volts = 0.0;
    }

    fn sense_both(&mut self, amp: AmpSense) {
        let block = self.protector.next_block().wrapping_sub(1);
        self.protector.sense(self.now, &SenseBlock { block, amps: [Sense::at(self.volts).amp(), amp] });
    }

    /// Plays a square wave of `level`.
    fn play(&mut self, level: f32) -> Output {
        let mut program = [0.0; 2 * FRAMES];
        for (n, frame) in program.chunks_exact_mut(2).enumerate() {
            frame.fill(if n % 2 == 0 { level } else { -level });
        }
        let output = self.protector.play(self.now, &mut program);
        let peak = program.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
        self.volts = peak as f64 * LIMITS.full_scale_volts;
        match output {
            Output::Play { gain } => assert!(peak <= level * gain),
            Output::Silence | Output::HardwareMute => assert_eq!(peak, 0.0),
        }
        output
    }

    /// One healthy audio period: watchdog, telemetry of the last block, next block.
    fn block(&mut self, level: f32) -> Output {
        self.now += BLOCK_NS;
        let _ = self.watchdog.check(self.now);
        if self.protector.next_block() > self.protector.first_block {
            self.sense_both(Sense::at(self.volts).amp());
        }
        self.play(level)
    }

    /// Both threads mute, and only a restart with the record leads out, to `Muted`.
    fn assert_latched(&mut self, cause: Fault) {
        assert_eq!(self.play(0.5), Output::HardwareMute);
        assert_eq!(self.protector.state(), State::Latched);
        assert_eq!(self.watchdog.check(self.now), Verdict::Mute);
        let record = self.protector.fault_record().unwrap();
        assert_eq!(record.cause(), cause);
        assert_eq!(self.protector.start(self.now, BOARD, READY), Err(StartRefused::Latched(cause)));
        self.protector.stop(self.now);
        assert_eq!(self.protector.state(), State::Latched);

        let wrong = FaultRecord { serial: record.serial + 1, ..record };
        assert_eq!(self.protector.restart(self.now, wrong), Err(RestartRefused::WrongRecord));
        self.protector.restart(self.now, record).unwrap();
        assert_eq!(self.protector.state(), State::Muted);
        assert_eq!(self.play(0.5), Output::HardwareMute);
        assert_eq!(self.watchdog.check(self.now), Verdict::Mute);
    }
}

#[test]
fn starts_muted_and_primes_before_sound() {
    let shared = Shared::new();
    let mut rig = Rig::new(&shared);
    assert_eq!(rig.protector.state(), State::Muted);
    assert_eq!(rig.play(1.0), Output::HardwareMute);
    assert_eq!(rig.watchdog.check(rig.now), Verdict::Mute);
    rig.start();
    assert_eq!(rig.watchdog.check(rig.now), Verdict::Allow);
    for _ in 0..PRIMING_BLOCKS {
        assert_eq!(rig.block(0.5), Output::Silence);
    }
    assert!(matches!(rig.block(0.5), Output::Play { .. }));
    assert_eq!(rig.protector.state(), State::Active);
    rig.protector.stop(rig.now);
    assert_eq!(rig.protector.state(), State::Muted);
    assert_eq!(rig.play(0.5), Output::HardwareMute);
    assert_eq!(rig.watchdog.check(rig.now), Verdict::Mute);
}

#[test]
fn start_needs_the_board_every_amplifier_and_the_watchdog() {
    let shared = Shared::new();
    let mut rig = Rig::new(&shared);
    let other = BoardIdentity { unit: 43, ..BOARD };
    assert_eq!(rig.protector.start(rig.now, BOARD, READY), Err(StartRefused::WatchdogNotRunning));
    let _ = rig.watchdog.check(rig.now);
    assert_eq!(rig.protector.start(rig.now, other, READY), Err(StartRefused::WrongBoard));
    for answer in [AmpAnswer::Faulted, AmpAnswer::Silent] {
        assert_eq!(
            rig.protector.start(rig.now, BOARD, [AmpAnswer::Ready, answer]),
            Err(StartRefused::Amplifier { channel: 1, answer })
        );
    }
    assert_eq!(rig.protector.state(), State::Muted);
    rig.start();
    assert_eq!(rig.protector.start(rig.now, BOARD, READY), Err(StartRefused::AlreadyRunning));
}

#[test]
fn every_fault_from_every_state_latches_mute() {
    for (index, fault) in Fault::ALL.into_iter().enumerate() {
        assert_eq!(fault as usize, index, "Fault::ALL is in declaration order");
        for from in State::ALL {
            for is_other_thread in [false, true] {
                let shared = Shared::new();
                let mut rig = Rig::in_state(&shared, from);
                if is_other_thread {
                    shared.trip(fault);
                    assert_eq!(rig.watchdog.check(rig.now), Verdict::Mute);
                } else {
                    rig.protector.fault(rig.now, fault);
                    assert_eq!(rig.protector.state(), State::Latched);
                }
                // A latch keeps its first cause.
                let cause = if from == State::Latched { Fault::ClockLost } else { fault };
                rig.assert_latched(cause);
            }
        }
    }
}

#[test]
fn bad_telemetry_latches_from_priming_and_active() {
    let good = Sense::at(2.0);
    let raw = |volts: i16, amps: i16| Sense { volts: [volts; FRAMES], amps: [amps; FRAMES] };
    let mut railed = Sense::at(2.0);
    railed.volts[9] = i16::MIN;
    let mut beyond = Sense::at(2.0);
    beyond.amps[9] = 32_001; // 4.0001 A
    let half_dead = Sense { amps: [0; FRAMES], ..Sense::at(2.0) };
    let shorted = Sense { volts: Sense::at(1.0).volts, ..Sense::at(2.0) };
    let open = Sense { amps: Sense::at(0.0).amps, ..Sense::at(2.0) };
    let cases = [
        (raw(0, 0), Fault::SenseAllZeros),
        (raw(-1, -1), Fault::SenseAllOnes),
        (raw(100, 100), Fault::SenseFrozen),
        (raw(i16::MAX, i16::MAX), Fault::SenseOutOfRange),
        (raw(i16::MIN, i16::MIN), Fault::SenseOutOfRange),
        (railed, Fault::SenseOutOfRange),
        (beyond, Fault::SenseOutOfRange),
        (half_dead, Fault::SenseAllZeros),
        (shorted, Fault::SenseImpedance),
        (open, Fault::SenseImpedance),
    ];
    for from in [State::Priming, State::Active] {
        for (sense, fault) in &cases {
            let shared = Shared::new();
            let mut rig = Rig::in_state(&shared, from);
            if from == State::Priming {
                let _ = rig.play(0.5);
            }
            rig.sense_both(sense.amp());
            assert_eq!(rig.protector.state(), State::Latched, "{fault:?}");
            rig.assert_latched(*fault);
        }
        for cut in [AmpSense { volts: &good.volts[1..], ..good.amp() }, AmpSense { volts: &[], amps: &[] }] {
            let shared = Shared::new();
            let mut rig = Rig::in_state(&shared, from);
            if from == State::Priming {
                let _ = rig.play(0.5);
            }
            rig.sense_both(cut);
            rig.assert_latched(Fault::TelemetryShape);
        }
    }
}

#[test]
fn telemetry_must_be_new_and_in_order() {
    // Repeated, skipped, and of a block that has not been played.
    for offset in [0, 2, 3] {
        let shared = Shared::new();
        let mut rig = Rig::in_state(&shared, State::Active);
        let last = rig.protector.next_sense - 1;
        for _ in 0..2 {
            let _ = rig.play(0.1);
        }
        let sense = Sense::at(0.0);
        rig.protector.sense(rig.now, &SenseBlock { block: last + offset, amps: [sense.amp(); 2] });
        rig.assert_latched(Fault::TelemetryOutOfOrder);
    }
    // What is left over from before a stop neither latches nor counts.
    let shared = Shared::new();
    let mut rig = Rig::in_state(&shared, State::Active);
    let leftover = rig.protector.next_block() - 1;
    rig.protector.stop(rig.now);
    rig.start();
    let sense = Sense::at(0.0);
    rig.protector.sense(rig.now, &SenseBlock { block: leftover, amps: [sense.amp(); 2] });
    assert_eq!(rig.protector.state(), State::Priming);
    assert_eq!(rig.protector.next_sense, rig.protector.first_block);
}

#[test]
fn silent_telemetry_of_a_loud_block_latches() {
    let shared = Shared::new();
    let mut rig = Rig::in_state(&shared, State::Active);
    for _ in 0..50 {
        let _ = rig.block(0.5);
    }
    assert!(rig.volts > 1.0);
    rig.sense_both(Sense::at(0.0).amp());
    rig.assert_latched(Fault::SenseSilent);
}

#[test]
fn a_missed_deadline_latches_on_both_threads() {
    for from in [State::Priming, State::Active] {
        // The audio thread dies: the watchdog mutes at the deadline, not before.
        let shared = Shared::new();
        let mut rig = Rig::in_state(&shared, from);
        assert_eq!(rig.watchdog.check(rig.now + DEADLINES.service_ns), Verdict::Allow);
        assert_eq!(rig.watchdog.check(rig.now + DEADLINES.service_ns + 1), Verdict::Mute);
        assert_eq!(shared.tripped(), Some(Fault::ServiceLate));
        rig.assert_latched(Fault::ServiceLate);

        // The audio thread itself is late, with the watchdog alive.
        let shared = Shared::new();
        let mut rig = Rig::in_state(&shared, from);
        assert_eq!(rig.watchdog.check(rig.now + DEADLINES.service_ns), Verdict::Allow);
        rig.now += DEADLINES.service_ns + 1;
        rig.assert_latched(Fault::ServiceLate);

        // The watchdog dies.
        let shared = Shared::new();
        let mut rig = Rig::in_state(&shared, from);
        while rig.protector.state() == from {
            rig.now += BLOCK_NS;
            let _ = rig.play(0.0);
        }
        rig.assert_latched(Fault::WatchdogLost);

        // Telemetry stops: either thread finds it.
        for is_watchdog_first in [false, true] {
            let shared = Shared::new();
            let mut rig = Rig::in_state(&shared, from);
            let sensed_ns = rig.protector.sensed_ns;
            loop {
                rig.now += BLOCK_NS;
                let is_late = rig.now - sensed_ns > DEADLINES.telemetry_ns;
                if is_watchdog_first || !is_late {
                    assert_eq!(rig.watchdog.check(rig.now) == Verdict::Mute, is_late);
                }
                assert_eq!(rig.play(0.1) == Output::HardwareMute, is_late);
                if is_late {
                    break;
                }
            }
            rig.assert_latched(Fault::TelemetryLate);
        }

        // Time runs backwards.
        let shared = Shared::new();
        let mut rig = Rig::in_state(&shared, from);
        rig.now -= 1;
        let _ = rig.play(0.1);
        assert_eq!(rig.protector.fault_record().unwrap().cause(), Fault::ClockWentBack);
    }
}

#[test]
fn a_bad_program_latches() {
    for mut program in [Vec::new(), std::vec![0.1; 2 * FRAMES + 1], std::vec![0.1; 2 * 4_800], std::vec![f32::NAN; 2 * FRAMES]] {
        let shared = Shared::new();
        let mut rig = Rig::in_state(&shared, State::Active);
        assert_eq!(rig.protector.play(rig.now, &mut program), Output::HardwareMute);
        assert!(program.iter().all(|s| *s == 0.0));
        rig.assert_latched(Fault::BadProgram);
    }
}

#[test]
fn a_service_that_ends_leaves_a_latch_for_the_next() {
    let shared = Shared::new();
    let rig = Rig::in_state(&shared, State::Active);
    assert!(matches!(Protector::new(&shared, profile()), Err(SharedInUse)));
    let now = rig.now;
    drop(rig);
    assert_eq!(shared.watchdog(&profile()).check(now), Verdict::Mute);
    assert_eq!(shared.snapshot().unwrap().cause, Some(Fault::ServiceExit));
    let mut next = Rig::new(&shared);
    assert_eq!(next.protector.state(), State::Latched);
    next.assert_latched(Fault::ServiceExit);

    // One that was stopped first leaves nothing.
    drop(next);
    assert_eq!(shared.tripped(), None);
}

/// `probe` resolves only while the type lacks `Default`: with it, both impls would fit.
trait LacksDefault<Marker> {
    fn probe() {}
}
impl<T> LacksDefault<()> for T {}
impl<T: Default> LacksDefault<u8> for T {}

#[test]
fn missing_calibration_cannot_be_expressed() {
    <SpeakerProfile<2> as LacksDefault<_>>::probe();
    <ChannelLimits as LacksDefault<_>>::probe();
    <ChannelCalibration as LacksDefault<_>>::probe();
    <Deadlines as LacksDefault<_>>::probe();
    <BoardIdentity as LacksDefault<_>>::probe();
}

#[test]
fn invalid_calibration_gives_no_profile() {
    let limit_fields: [(&str, fn(&mut ChannelLimits) -> &mut f64); 14] = [
        ("full_scale_volts", |l| &mut l.full_scale_volts),
        ("ambient_celsius", |l| &mut l.ambient_celsius),
        ("coil_limit_celsius", |l| &mut l.coil_limit_celsius),
        ("coil_kelvin_per_watt", |l| &mut l.coil_kelvin_per_watt),
        ("coil_seconds", |l| &mut l.coil_seconds),
        ("magnet_kelvin_per_watt", |l| &mut l.magnet_kelvin_per_watt),
        ("magnet_seconds", |l| &mut l.magnet_seconds),
        ("excursion_mm_per_volt", |l| &mut l.excursion_mm_per_volt),
        ("excursion_limit_mm", |l| &mut l.excursion_limit_mm),
        ("impedance_min_ohm", |l| &mut l.impedance_min_ohm),
        ("impedance_max_ohm", |l| &mut l.impedance_max_ohm),
        ("volts_max", |l| &mut l.volts_max),
        ("amps_max", |l| &mut l.amps_max),
        ("signal_floor_volts", |l| &mut l.signal_floor_volts),
    ];
    let unit_fields: [(&str, fn(&mut ChannelCalibration) -> &mut f64); 3] = [
        ("coil_ohm", |u| &mut u.coil_ohm),
        ("volts_per_lsb", |u| &mut u.volts_per_lsb),
        ("amps_per_lsb", |u| &mut u.amps_per_lsb),
    ];
    for bad in [0.0, -0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for (field, get) in limit_fields {
            let mut limits = LIMITS;
            *get(&mut limits) = bad;
            assert_eq!(profile_with(limits, UNIT).unwrap_err(), ProfileError::BadValue { channel: 1, field });
        }
        for (field, get) in unit_fields {
            let mut unit = UNIT;
            *get(&mut unit) = bad;
            assert_eq!(profile_with(LIMITS, unit).unwrap_err(), ProfileError::BadValue { channel: 1, field });
        }
    }
    for (limits, unit) in [
        (ChannelLimits { coil_limit_celsius: 40.0, ..LIMITS }, UNIT),
        (ChannelLimits { volts_max: 9.0, ..LIMITS }, UNIT),
        (ChannelLimits { amps_max: 2.0, ..LIMITS }, UNIT),
        (ChannelLimits { signal_floor_volts: 10.0, ..LIMITS }, UNIT),
        (LIMITS, ChannelCalibration { coil_ohm: 2.0, ..UNIT }),
        (LIMITS, ChannelCalibration { volts_per_lsb: 0.0001, ..UNIT }),
        (LIMITS, ChannelCalibration { amps_per_lsb: 0.0001, ..UNIT }),
    ] {
        assert!(matches!(profile_with(limits, unit), Err(ProfileError::Contradiction { channel: 1, .. })));
    }
    // 25 W into 21 K/J reaches the 60 K of room in 0.12 s.
    for (deadlines, sample_rate, error) in [
        (Deadlines { telemetry_ns: 0, ..DEADLINES }, RATE, ProfileError::ZeroDeadline),
        (Deadlines { service_ns: 0, ..DEADLINES }, RATE, ProfileError::ZeroDeadline),
        (Deadlines { mute_latency_ns: 0, ..DEADLINES }, RATE, ProfileError::ZeroDeadline),
        (Deadlines { mute_latency_ns: 120_000_000, ..DEADLINES }, RATE, ProfileError::DeadlinesTooLong { channel: 0 }),
        (Deadlines { telemetry_ns: u64::MAX, ..DEADLINES }, RATE, ProfileError::DeadlinesTooLong { channel: 0 }),
        (DEADLINES, 0, ProfileError::ZeroSampleRate),
    ] {
        let result = SpeakerProfile::new(BOARD, sample_rate, deadlines, [LIMITS; 2], [UNIT; 2]);
        assert_eq!(result.unwrap_err(), error);
    }
}

#[test]
fn full_scale_stays_below_the_coil_limit() {
    let shared = Shared::new();
    let mut rig = Rig::in_state(&shared, State::Active);
    // The same speaker, solved exactly.
    let (mut coil, mut magnet, mut hottest) = (0.0f64, 0.0f64, 0.0f64);
    let dt = FRAMES as f64 / RATE as f64;
    let (keep_coil, keep_magnet) = ((-dt / 0.5).exp(), (-dt / 5.0).exp());
    let mut gain = 0.0;
    for _ in 0..15_000 {
        let Output::Play { gain: next } = rig.block(1.0) else { panic!("{:?}", rig.protector.fault_record()) };
        gain = next;
        let watts = rig.volts * rig.volts / 4.0;
        coil = coil * keep_coil + watts * 10.0 * (1.0 - keep_coil);
        magnet = magnet * keep_magnet + watts * 5.0 * (1.0 - keep_magnet);
        hottest = hottest.max(coil + magnet);
    }
    assert!(hottest < 60.0, "{hottest}");
    // The limiter uses the room there is instead of giving up.
    assert!(coil + magnet > 45.0, "{}", coil + magnet);
    assert!(gain > 0.3 && gain < 0.5, "{gain}");
}

#[test]
fn an_unknown_past_counts_as_hot_and_mute_cools() {
    let shared = Shared::new();
    let mut rig = Rig::new(&shared);
    assert_eq!(shared.snapshot().unwrap().coil_celsius, [100.0; 2]);
    rig.start();
    for _ in 0..PRIMING_BLOCKS {
        assert_eq!(rig.block(1.0), Output::Silence);
    }
    assert_eq!(rig.block(1.0), Output::Play { gain: 0.0 });
    rig.protector.stop(rig.now);
    rig.now += 60_000_000_000;
    rig.start();
    let celsius = shared.snapshot().unwrap().coil_celsius[0];
    assert!(celsius > 40.0 && celsius < 46.0, "{celsius}");
}

#[test]
fn power_beyond_the_command_heats_the_model_and_latches() {
    let shared = Shared::new();
    let mut rig = Rig::in_state(&shared, State::Active);
    // The amplifier plays full scale while the program is silent.
    let mut blocks = 0;
    while rig.protector.state() == State::Active {
        rig.volts = 10.0;
        let _ = rig.block(0.0);
        blocks += 1;
        assert!(blocks < 200);
    }
    assert!(blocks > 50, "{blocks}");
    rig.assert_latched(Fault::OverTemperature);
}

#[test]
fn excursion_limits_the_peak() {
    let limits = ChannelLimits { excursion_mm_per_volt: 0.1, ..LIMITS };
    let channel = profile_with(limits, UNIT).unwrap().channels[1];
    // 0.5 mm at 0.1 mm/V is 5 V, half of full scale.
    assert_eq!(channel.excursion_gain(0.5), 1.0);
    assert_eq!(channel.excursion_gain(1.0), 0.5);
    assert_eq!(channel.excursion_gain(2.0), 0.25);

    let shared = Shared::new();
    let mut rig = Rig::in_state(&shared, State::Active);
    rig.protector.profile.channels[1] = channel;
    let gains: Vec<_> = (0..120).map(|_| rig.block(1.0)).collect();
    assert_eq!(gains[119], Output::Play { gain: 0.5 });
    assert!(gains.iter().all(|output| matches!(output, Output::Play { gain } if *gain <= 0.5)));
}

#[test]
fn thermal_gain_ends_at_the_reserve() {
    let channel = profile().channels[0];
    for magnet_share in [0.0f64, 0.3, 0.7] {
        let mut heat = Heat::at_limit(&channel);
        heat.advance(&channel, 0.0, 5.0 / magnet_share.max(0.01) - 5.0);
        let (watts, seconds) = (1000.0, 0.01);
        let gain = heat.thermal_gain(&channel, watts, seconds);
        assert!(gain > 0.0 && gain < 1.0);
        heat.advance(&channel, watts * gain * gain, seconds);
        let left = channel.limit_rise - channel.blind_rise - (heat.coil_celsius(&channel) - 40.0);
        assert!(left.abs() < 1e-9, "{left}");
    }
}

#[test]
fn snapshots_are_consistent_while_written() {
    let shared = Shared::<2>::new();
    let snapshot = |n: u64| Snapshot {
        state: State::ALL[n as usize % 4],
        cause: Fault::ALL.get(n as usize % 21).copied(),
        gain: n as f32,
        blocks: n,
        at_ns: n,
        coil_celsius: [n as f32; 2],
    };
    shared.publish(&snapshot(0));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for n in 1..=20_000 {
                shared.publish(&snapshot(n));
            }
        });
        let mut latest = 0;
        while latest < 20_000 {
            if let Some(seen) = shared.snapshot() {
                assert_eq!(seen, snapshot(seen.blocks));
                assert!(seen.blocks >= latest);
                latest = seen.blocks;
            }
        }
    });
}
