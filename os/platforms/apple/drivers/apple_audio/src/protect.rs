//! Speaker protection: an internal speaker is muted unless everything needed to keep its coil
//! safe is present, valid and on time.
//!
//! | State | Output | Leaves when |
//! |---|---|---|
//! | [`State::Muted`] | hardware mute | [`Protector::start`]: board matches, every amplifier answers, the watchdog runs |
//! | [`State::Priming`] | digital silence | [`PRIMING_BLOCKS`] plausible telemetry blocks arrived from every channel |
//! | [`State::Active`] | gain set by the model | [`Protector::stop`] to `Muted`, any fault to `Latched` |
//! | [`State::Latched`] | hardware mute | [`Protector::restart`] with the [`FaultRecord`] of the cause |
//!
//! A [`Fault`] in any state latches in the same call. There is no path from `Latched` to sound
//! that skips `Muted` and `Priming`.
//!
//! Three parties share one [`Shared`]:
//! * the audio thread owns the [`Protector`]. For each block it hands in the telemetry that has
//!   arrived ([`Protector::sense`]), then the block to be played ([`Protector::play`]), which is
//!   scaled in place or silenced;
//! * a control thread owns the amplifier control bus and the [`Watchdog`]. The amplifiers may be
//!   unmuted only while its latest [`Watchdog::check`] said [`Verdict::Allow`];
//! * anyone may [`Shared::trip`] a fault (an interrupt, a device removal) or read a
//!   [`Shared::snapshot`].
//!
//! The audio thread and the watchdog each mute when the other stops. All shared values are
//! atomics: no locks, no waiting, no allocation. Cost per block: two passes over the program
//! samples and one over the telemetry samples.
//!
//! All times are nanoseconds of one monotonic clock.

mod model;
mod profile;
mod shared;
#[cfg(test)]
mod tests;

pub use profile::{BoardIdentity, ChannelCalibration, ChannelLimits, Deadlines, ProfileError, SpeakerProfile};
pub use shared::{Shared, Snapshot, Verdict, Watchdog};

use model::{Heat, Measured};

/// Consecutive plausible telemetry blocks needed before sound: one alone could be a leftover.
pub const PRIMING_BLOCKS: u32 = 2;

/// Blocks whose commanded power is remembered for comparison with their telemetry. Telemetry
/// that arrives later than this is a missed deadline.
const HISTORY: usize = 64;

/// How fast the gain may rise again, in full scale per second. It falls at once.
const RELEASE_PER_SECOND: f64 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Muted,
    Priming,
    Active,
    Latched,
}

impl State {
    const ALL: [State; 4] = [State::Muted, State::Priming, State::Active, State::Latched];

    /// Sound, or silence that keeps the amplifiers' telemetry running.
    fn is_running(self) -> bool {
        matches!(self, State::Priming | State::Active)
    }
}

/// Why the speakers are latched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The protection service ended while it was running the speakers.
    ServiceExit,
    /// The audio thread missed its deadline.
    ServiceLate,
    /// The watchdog has not checked within its deadline.
    WatchdogLost,
    /// The clock went backwards.
    ClockWentBack,
    /// The audio clock stopped.
    ClockLost,
    /// An amplifier reports a fault of its own.
    AmplifierFault,
    /// An amplifier no longer answers.
    AmplifierLost,
    /// An amplifier was reset, so its settings are gone.
    AmplifierReset,
    /// No telemetry within the deadline.
    TelemetryLate,
    /// A telemetry block was repeated, skipped or never played.
    TelemetryOutOfOrder,
    /// A telemetry block is not one sample per played frame.
    TelemetryShape,
    SenseAllZeros,
    SenseAllOnes,
    /// Every sample of a block is the same value.
    SenseFrozen,
    /// A sample is at the converter's rail or beyond the profile's plausible range.
    SenseOutOfRange,
    /// Voltage and current do not fit the coil: open, shorted, or not this speaker.
    SenseImpedance,
    /// Telemetry shows silence for a block that was played loud.
    SenseSilent,
    /// The measured power has taken the coil past its limit.
    OverTemperature,
    /// The program block is empty, not whole frames, too long, or not finite.
    BadProgram,
    /// The model produced a value that is not a number.
    ModelDiverged,
}

impl Fault {
    pub const ALL: [Fault; 20] = [
        Fault::ServiceExit,
        Fault::ServiceLate,
        Fault::WatchdogLost,
        Fault::ClockWentBack,
        Fault::ClockLost,
        Fault::AmplifierFault,
        Fault::AmplifierLost,
        Fault::AmplifierReset,
        Fault::TelemetryLate,
        Fault::TelemetryOutOfOrder,
        Fault::TelemetryShape,
        Fault::SenseAllZeros,
        Fault::SenseAllOnes,
        Fault::SenseFrozen,
        Fault::SenseOutOfRange,
        Fault::SenseImpedance,
        Fault::SenseSilent,
        Fault::OverTemperature,
        Fault::BadProgram,
        Fault::ModelDiverged,
    ];
}

/// The cause of a latch. Record it, then give it back to [`Protector::restart`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultRecord {
    cause: Fault,
    from: State,
    at_ns: u64,
    serial: u32,
}

impl FaultRecord {
    pub fn cause(&self) -> Fault {
        self.cause
    }

    /// The state the fault was found in.
    pub fn from(&self) -> State {
        self.from
    }

    pub fn at_ns(&self) -> u64 {
        self.at_ns
    }
}

/// What an amplifier said when asked before a start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmpAnswer {
    Ready,
    Faulted,
    Silent,
}

/// Why [`Protector::start`] left the speakers muted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartRefused {
    Latched(Fault),
    AlreadyRunning,
    /// The profile was measured on another board or unit.
    WrongBoard,
    Amplifier { channel: usize, answer: AmpAnswer },
    WatchdogNotRunning,
}

/// Another [`Protector`] is attached to this [`Shared`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedInUse;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartRefused {
    NotLatched,
    /// The record is not the one of the current latch.
    WrongRecord,
}

/// What to do with the block handed to [`Protector::play`]. The block already holds it.
#[derive(Clone, Copy, Debug, PartialEq)]
#[must_use]
pub enum Output {
    /// Silence, and the amplifiers belong muted in hardware.
    HardwareMute,
    /// Silence with the clocks running.
    Silence,
    /// The program, scaled by at most `gain`.
    Play { gain: f32 },
}

/// One amplifier's raw telemetry, one sample per played frame.
#[derive(Clone, Copy, Debug)]
pub struct AmpSense<'a> {
    pub volts: &'a [i16],
    pub amps: &'a [i16],
}

/// Every amplifier's telemetry for one played block.
#[derive(Clone, Copy, Debug)]
pub struct SenseBlock<'a, const N: usize> {
    /// The [`Protector::next_block`] of the block this was measured on.
    pub block: u64,
    pub amps: [AmpSense<'a>; N],
}

#[derive(Clone, Copy)]
struct PlayedBlock<const N: usize> {
    at_ns: u64,
    frames: usize,
    /// Watts commanded per channel, taking the coil at its lowest resistance.
    watts: [f64; N],
}

/// The state machine, owned by the audio thread. `N` channels, one amplifier and coil each.
pub struct Protector<'a, const N: usize> {
    shared: &'a Shared<N>,
    profile: SpeakerProfile<N>,
    state: State,
    record: Option<FaultRecord>,
    serial: u32,
    heat: [Heat; N],
    gain: f32,
    /// The latest `start` or `play`: the model is up to date to here.
    last_ns: Option<u64>,
    played: [PlayedBlock<N>; HISTORY],
    next_block: u64,
    /// The first block since the start: telemetry of older ones is a leftover.
    first_block: u64,
    next_sense: u64,
    /// When the block with the latest telemetry was played.
    sensed_ns: u64,
}

impl<'a, const N: usize> Protector<'a, N> {
    /// Muted, or latched when a fault is still pending in `shared`.
    ///
    /// The coils' history is unknown, so they are taken to be at their limit and have to cool
    /// in the model before the gain rises.
    pub fn new(shared: &'a Shared<N>, profile: SpeakerProfile<N>) -> Result<Self, SharedInUse> {
        const { assert!(N > 0, "a protector needs a channel") };
        if !shared.attach() {
            return Err(SharedInUse);
        }
        let heat = core::array::from_fn(|ch| Heat::at_limit(&profile.channels[ch]));
        let mut this = Self {
            shared,
            profile,
            state: State::Muted,
            record: None,
            serial: 0,
            heat,
            gain: 0.0,
            last_ns: None,
            played: [PlayedBlock { at_ns: 0, frames: 0, watts: [0.0; N] }; HISTORY],
            next_block: 0,
            first_block: 0,
            next_sense: 0,
            sensed_ns: 0,
        };
        this.poll_trip(0);
        this.publish(0);
        Ok(this)
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// The cause of the current latch.
    pub fn fault_record(&self) -> Option<FaultRecord> {
        self.record
    }

    /// The number of the block the next [`Protector::play`] will play.
    pub fn next_block(&self) -> u64 {
        self.next_block
    }

    /// `Muted` to `Priming`. `answers` is what each amplifier said just now.
    pub fn start(&mut self, now_ns: u64, board: BoardIdentity, answers: [AmpAnswer; N]) -> Result<(), StartRefused> {
        self.poll_trip(now_ns);
        if let Some(record) = self.record {
            return Err(StartRefused::Latched(record.cause));
        }
        if self.state.is_running() {
            return Err(StartRefused::AlreadyRunning);
        }
        if board != self.profile.board {
            return Err(StartRefused::WrongBoard);
        }
        if let Some(channel) = answers.iter().position(|a| *a != AmpAnswer::Ready) {
            return Err(StartRefused::Amplifier { channel, answer: answers[channel] });
        }
        if !self.shared.watchdog_seen(now_ns, self.profile.deadlines.service_ns) {
            return Err(StartRefused::WatchdogNotRunning);
        }
        if let Some(last_ns) = self.last_ns {
            let Some(muted_ns) = now_ns.checked_sub(last_ns) else {
                self.latch(now_ns, Fault::ClockWentBack);
                return Err(StartRefused::Latched(Fault::ClockWentBack));
            };
            // The mute may have taken this long to reach the coil.
            let cooling = seconds(muted_ns.saturating_sub(self.profile.deadlines.blind_ns()));
            for (heat, channel) in self.heat.iter_mut().zip(&self.profile.channels) {
                heat.advance(channel, 0.0, cooling);
            }
        }
        self.gain = 0.0;
        self.last_ns = Some(now_ns);
        self.sensed_ns = now_ns;
        self.first_block = self.next_block;
        self.next_sense = self.next_block;
        self.shared.beat(now_ns, now_ns);
        self.state = State::Priming;
        self.publish(now_ns);
        Ok(())
    }

    /// Ends playback in good order: running to `Muted`. A latch stays.
    pub fn stop(&mut self, now_ns: u64) {
        self.poll_trip(now_ns);
        if self.state.is_running() {
            self.add_blind_heat();
            self.gain = 0.0;
            self.state = State::Muted;
            self.publish(now_ns);
        }
    }

    /// Latches from any state. The first cause is kept.
    pub fn fault(&mut self, now_ns: u64, fault: Fault) {
        self.latch(now_ns, fault);
    }

    /// `Latched` to `Muted`, once the cause has been recorded.
    pub fn restart(&mut self, now_ns: u64, recorded: FaultRecord) -> Result<(), RestartRefused> {
        let Some(record) = self.record else {
            return Err(RestartRefused::NotLatched);
        };
        if recorded != record {
            return Err(RestartRefused::WrongRecord);
        }
        self.shared.clear_trip();
        self.record = None;
        self.state = State::Muted;
        self.publish(now_ns);
        Ok(())
    }

    /// Takes the telemetry of an earlier block. Ignored while nothing runs.
    pub fn sense(&mut self, now_ns: u64, sense: &SenseBlock<N>) {
        self.poll_trip(now_ns);
        if !self.state.is_running() || sense.block < self.first_block {
            return;
        }
        if let Err(fault) = self.take_sense(sense) {
            self.latch(now_ns, fault);
        }
    }

    fn take_sense(&mut self, sense: &SenseBlock<N>) -> Result<(), Fault> {
        if sense.block != self.next_sense || sense.block >= self.next_block {
            return Err(Fault::TelemetryOutOfOrder);
        }
        if self.next_block - sense.block > HISTORY as u64 {
            return Err(Fault::TelemetryLate);
        }
        let played = self.played[history_slot(sense.block)];
        let block_seconds = self.block_seconds(played.frames);
        for (ch, channel) in self.profile.channels.iter().enumerate() {
            let measured = Measured::new(channel, &sense.amps[ch], played.frames)?;
            measured.check(channel, played.watts[ch])?;
            self.heat[ch].add_excess(channel, measured.watts - played.watts[ch], block_seconds)?;
        }
        self.next_sense += 1;
        self.sensed_ns = played.at_ns;
        Ok(())
    }

    /// Decides on the interleaved block about to be played and scales or silences it in place.
    pub fn play(&mut self, now_ns: u64, program: &mut [f32]) -> Output {
        self.poll_trip(now_ns);
        if self.state.is_running() {
            match self.play_running(now_ns, program) {
                Ok(output) => return output,
                Err(fault) => self.latch(now_ns, fault),
            }
        }
        program.fill(0.0);
        Output::HardwareMute
    }

    fn play_running(&mut self, now_ns: u64, program: &mut [f32]) -> Result<Output, Fault> {
        let deadlines = self.profile.deadlines;
        let Some(since_last) = now_ns.checked_sub(self.last_ns.unwrap_or(now_ns)) else {
            return Err(Fault::ClockWentBack);
        };
        if since_last > deadlines.service_ns {
            return Err(Fault::ServiceLate);
        }
        if !self.shared.watchdog_seen(now_ns, deadlines.service_ns) {
            return Err(Fault::WatchdogLost);
        }
        if now_ns - self.sensed_ns > deadlines.telemetry_ns {
            return Err(Fault::TelemetryLate);
        }
        let frames = program.len() / N;
        let block_seconds = self.block_seconds(frames);
        if frames == 0 || program.len() % N != 0 || block_seconds > seconds(deadlines.service_ns) {
            return Err(Fault::BadProgram);
        }

        if self.state == State::Priming && self.next_sense - self.first_block >= PRIMING_BLOCKS as u64 {
            self.state = State::Active;
        }
        let mut watts = [0.0; N];
        let output = if self.state == State::Active {
            self.scale(program, block_seconds, &mut watts)?;
            Output::Play { gain: self.gain }
        } else {
            program.fill(0.0);
            Output::Silence
        };
        for (ch, channel) in self.profile.channels.iter().enumerate() {
            self.heat[ch].advance(channel, watts[ch], block_seconds);
        }

        self.played[history_slot(self.next_block)] = PlayedBlock { at_ns: now_ns, frames, watts };
        self.next_block += 1;
        self.last_ns = Some(now_ns);
        self.shared.beat(now_ns, self.sensed_ns);
        self.publish(now_ns);
        Ok(output)
    }

    /// Applies the largest gain that keeps every coil within its limits through this block, and
    /// reports the power that gain commands. One gain for all channels keeps the stereo image.
    fn scale(&mut self, program: &mut [f32], block_seconds: f64, watts: &mut [f64; N]) -> Result<(), Fault> {
        let mut ceiling = 1.0f64;
        for (ch, channel) in self.profile.channels.iter().enumerate() {
            let (mut peak, mut sum) = (0.0f32, 0.0f64);
            for frame in program.chunks_exact(N) {
                let sample = frame[ch];
                if !sample.is_finite() {
                    return Err(Fault::BadProgram);
                }
                peak = peak.max(sample.abs());
                sum += sample as f64 * sample as f64;
            }
            let full_gain_watts = channel.full_scale_watts() * sum / (program.len() / N) as f64;
            watts[ch] = full_gain_watts;
            let thermal = self.heat[ch].thermal_gain(channel, full_gain_watts, block_seconds);
            for gain in [channel.excursion_gain(peak as f64), thermal] {
                // Checked one by one: `min` would drop a value that is not a number.
                if !(0.0..=1.0).contains(&gain) {
                    return Err(Fault::ModelDiverged);
                }
                ceiling = ceiling.min(gain);
            }
        }
        let end = (self.gain as f64 + RELEASE_PER_SECOND * block_seconds).min(ceiling) as f32;
        let start = self.gain.min(end);
        let step = (end - start) / (program.len() / N) as f32;
        for (n, frame) in program.chunks_exact_mut(N).enumerate() {
            let gain = (start + step * (n + 1) as f32).min(end);
            for sample in frame {
                *sample = (*sample * gain).clamp(-1.0, 1.0);
            }
        }
        self.gain = end;
        for watts in watts {
            *watts *= end as f64 * end as f64;
        }
        Ok(())
    }

    fn block_seconds(&self, frames: usize) -> f64 {
        frames as f64 / self.profile.sample_rate as f64
    }

    /// Follows a fault tripped by another thread.
    fn poll_trip(&mut self, now_ns: u64) {
        if self.state != State::Latched {
            if let Some(fault) = self.shared.tripped() {
                self.latch(now_ns, fault);
            }
        }
    }

    fn latch(&mut self, now_ns: u64, fault: Fault) {
        if self.state == State::Latched {
            return;
        }
        // Another thread may have tripped first; its cause then stands.
        let cause = self.shared.trip(fault);
        if self.state.is_running() {
            self.add_blind_heat();
        }
        self.serial = self.serial.wrapping_add(1);
        self.record = Some(FaultRecord { cause, from: self.state, at_ns: now_ns, serial: self.serial });
        self.gain = 0.0;
        self.state = State::Latched;
        self.publish(now_ns);
    }

    /// Accounts for what the coils may have taken before the mute reached them.
    fn add_blind_heat(&mut self) {
        for (heat, channel) in self.heat.iter_mut().zip(&self.profile.channels) {
            heat.add_blind(channel);
        }
    }

    fn publish(&self, now_ns: u64) {
        self.shared.publish(&Snapshot {
            state: self.state,
            cause: self.record.map(|r| r.cause),
            gain: self.gain,
            blocks: self.next_block,
            at_ns: now_ns,
            coil_celsius: core::array::from_fn(|ch| self.heat[ch].coil_celsius(&self.profile.channels[ch]) as f32),
        });
    }
}

impl<const N: usize> Drop for Protector<'_, N> {
    /// A service that ends while running latches: the next one has to record that.
    fn drop(&mut self) {
        if self.state.is_running() {
            self.latch(self.last_ns.unwrap_or(0), Fault::ServiceExit);
        }
        self.shared.detach();
    }
}

fn history_slot(block: u64) -> usize {
    (block % HISTORY as u64) as usize
}

fn seconds(ns: u64) -> f64 {
    ns as f64 * 1e-9
}
