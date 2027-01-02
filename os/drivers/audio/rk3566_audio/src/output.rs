//! The whole speaker: amplifier, codec and transmitter, switched in the order that does not pop.
//!
//! The amplifier is on only while the codec has settled and the transmitter runs. So it goes on last
//! and off first, also around an underrun, and everything that could click happens in front of a
//! closed amplifier.

use crate::clock::enable_i2s1;
use crate::i2s::{FIFO_FRAMES, SAMPLE_RATE_HZ};
use crate::{
    AmpPolarity, AmpState, Amplifier, AudioError, CodecRoutingProfile, DacGain, HeadphoneBoost, I2cBus, I2sController, MmioSpace, Rk809CodecGuard, SpeakerPath, FACE_BOARD_V1_AMP,
};

/// Between two looks at the FIFO while this module waits: 12 of its 32 frames.
const FEED_US: u64 = 250;
/// A full FIFO takes 0.67 ms to play. The rest is for the delay inside the DAC.
const FIFO_US: u64 = 2_000;
const _: () = assert!(frames(FIFO_US) > 2 * FIFO_FRAMES as usize);

// Generous margins, not datasheet figures: nobody has measured these on the board.
/// For the headphone stage's output to come to rest, before the amplifier listens to it.
const CODEC_SETTLE_US: u64 = 50_000;
/// From the amplifier's start to the first sound.
const AMP_ON_US: u64 = 50_000;
/// From the amplifier's stop to the codec's mute.
const AMP_OFF_US: u64 = 10_000;

/// How often [`SpeakerOutput::settle`] asks whether the transmitter keeps up.
const PROGRESS_US: u64 = 5_000;
const _: () = assert!(CODEC_SETTLE_US % PROGRESS_US == 0 && AMP_ON_US % PROGRESS_US == 0);

/// The silence after an underrun: the amplifier is off for the first part and wakes in the second.
const RECOVERY_FRAMES: usize = frames(AMP_OFF_US + AMP_ON_US);

const fn frames(us: u64) -> usize {
    (us * SAMPLE_RATE_HZ as u64 / 1_000_000) as usize
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Codec muted and powered down, transmitter stopped.
    Off,
    /// The transmitter runs.
    On,
    /// The amplifier is off, but the codec or the transmitter would not stop: [`SpeakerOutput::stop`]
    /// tries again.
    Stopping,
}

/// Owns the speaker's hardware. The samples stay with the caller's [`SpeakerPath`].
///
/// [`Self::start`], [`Self::drain`] and [`Self::stop`] busy-wait and feed the FIFO meanwhile, all for
/// a bounded time. In between, call [`Self::service`] at least every 0.6 ms.
pub struct SpeakerOutput<M: MmioSpace + Copy, B: I2cBus> {
    io: M,
    amplifier: Amplifier<M>,
    codec: Rk809CodecGuard<B>,
    i2s: I2sController<M>,
    state: State,
    /// Of [`RECOVERY_FRAMES`], those still to send before the path plays again.
    recovery: usize,
}

impl<M: MmioSpace + Copy, B: I2cBus> SpeakerOutput<M, B> {
    /// For [`FACE_BOARD_V1_AMP`]. While that is unknown, [`Self::start`] refuses. Turns the amplifier
    /// off, and touches nothing else. `bus` is I2C0.
    pub fn new(io: M, bus: B) -> Self {
        Self::with_verified_polarity(io, bus, FACE_BOARD_V1_AMP)
    }

    /// [`Self::new`] for an amplifier whose active level was measured, or for the trial that measures it.
    pub fn with_verified_polarity(io: M, bus: B, polarity: AmpPolarity) -> Self {
        Self {
            io,
            amplifier: Amplifier::new(io, polarity),
            codec: Rk809CodecGuard::new(bus),
            i2s: I2sController::new(io),
            state: State::Off,
            recovery: 0,
        }
    }

    /// Sets everything up from the GPLL's rate on, and unmutes `path`. Takes about 0.1 s. If a step
    /// fails, the speaker goes off again as [`Self::stop`] does it, without the fade.
    pub fn start<const N: usize>(&mut self, gpll_hz: u32, gain: DacGain, path: &mut SpeakerPath<'_, N>) -> Result<(), AudioError> {
        self.stop(path)?;
        enable_i2s1(&self.io, gpll_hz)?;
        self.i2s.start()?;
        self.state = State::On;
        let result = self.power_up(gain, path);
        match result {
            Ok(()) => path.set_muted(false),
            // The first error is the one that says what went wrong.
            Err(_) => _ = self.power_down(path),
        }
        result
    }

    /// Tops up the FIFO. Returns the frames written, and does nothing unless the speaker is on.
    ///
    /// If the FIFO ran dry, the amplifier goes off before the transmitter starts again. It comes back
    /// after 10 ms of silence, and `path` goes on 50 ms later where it stopped. On an error the
    /// amplifier stays off, and the next call tries again.
    pub fn service<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>) -> Result<usize, AudioError> {
        if self.state == State::On { self.top_up(path) } else { Ok(0) }
    }

    /// Returns once all that is queued now has left the FIFO. The speaker stays on. If it is off,
    /// queued samples cannot play, which is a [`AudioError::DrainTimeout`] at once. So is a failed
    /// [`Self::stop`], until a later one succeeds: what it cut off never played.
    pub fn drain<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>) -> Result<(), AudioError> {
        match self.state {
            State::On => self.feed_until(path, |path| path.is_finished()),
            State::Off if path.is_finished() => Ok(()),
            State::Off | State::Stopping => Err(AudioError::DrainTimeout),
        }
    }

    /// Fades out within 5.3 ms, then amplifier, codec and transmitter go off, in this order. Queued
    /// samples are dropped: [`Self::drain`] first to hear them. Every step is tried even if one before
    /// it fails, and the first error is returned. If the codec or the transmitter did not stop, the
    /// next call tries them again. Does nothing if the speaker is off.
    pub fn stop<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>) -> Result<(), AudioError> {
        path.set_muted(true);
        // A recovery must not open the amplifier any more.
        self.recovery = 0;
        let faded = match self.state {
            State::Off => return Ok(()),
            State::On => self.feed_until(path, |path| path.is_silent()),
            State::Stopping => Ok(()),
        };
        faded.and(self.power_down(path))
    }

    /// Sets the level of the amplifier's pad while the transmitter and the codec go on: for the trial that
    /// measures which level is which. Call it while the path is silent. Does nothing unless the speaker is
    /// on and its polarity [`AmpPolarity::UnderTest`].
    pub fn set_amplifier_level(&mut self, high: bool) {
        if self.state != State::On { return; }
        // A recovery must not turn it around again.
        self.recovery = 0;
        self.amplifier.set_level(high);
    }

    /// Ends the trial with what it measured. The pad goes to its off level at once, so this comes before
    /// [`Self::stop`], which powers the codec down. Without a result, [`Self::stop`] leaves the pad as it
    /// is, and only the codec's mute goes ahead of the power-down.
    pub fn settle_polarity(&mut self, polarity: AmpPolarity) {
        self.recovery = 0;
        self.amplifier.settle_polarity(polarity);
    }

    pub fn amplifier_state(&self) -> AmpState {
        self.amplifier.state()
    }

    /// [`I2sController::underruns`]. The codec's setup counts some: the FIFO runs dry behind a closed
    /// amplifier while the I2C bus is busy.
    pub fn underruns(&self) -> u32 {
        self.i2s.underruns()
    }

    fn power_up<const N: usize>(&mut self, gain: DacGain, path: &mut SpeakerPath<'_, N>) -> Result<(), AudioError> {
        self.codec.identify()?;
        self.codec.apply(CodecRoutingProfile::Headphone(HeadphoneBoost::Db0))?;
        self.codec.unmute(gain, &self.amplifier)?;
        self.settle(path, CODEC_SETTLE_US)?;
        self.amplifier.enable()?;
        self.settle(path, AMP_ON_US)
    }

    fn power_down<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>) -> Result<(), AudioError> {
        self.recovery = 0;
        self.amplifier.disable();
        // On a retry the amplifier has been off since the first try, and the transmitter is not fed.
        let settled = if self.state == State::On { self.feed(path, AMP_OFF_US).map(drop) } else { Ok(()) };
        let muted = match self.codec.apply(CodecRoutingProfile::Silent) {
            // The start ended before its first write to the codec: nothing to undo.
            Err(AudioError::NotIdentified) => Ok(()),
            result => result,
        };
        let halted = self.i2s.halt();
        path.cut();
        let off = muted.and(halted);
        self.state = if off.is_ok() { State::Off } else { State::Stopping };
        settled.and(off)
    }

    fn top_up<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>) -> Result<usize, AudioError> {
        if self.i2s.underran() {
            if self.amplifier.state() == AmpState::On || self.recovery != 0 {
                self.recovery = RECOVERY_FRAMES;
            }
            self.amplifier.disable();
            path.cut();
            self.i2s.restart()?;
        }
        if self.recovery == 0 {
            return Ok(self.i2s.fill(path));
        }
        let sent = self.i2s.fill_silence();
        self.recovery = self.recovery.saturating_sub(sent);
        if self.recovery <= frames(AMP_ON_US) && self.amplifier.state() == AmpState::Off {
            self.amplifier.enable()?;
        }
        Ok(sent)
    }

    /// Waits for `us`, and keeps the FIFO from running dry. Returns the frames that left it. After an
    /// error it still waits to the end, because the delay is also for the analog parts.
    fn feed<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>, us: u64) -> Result<usize, AudioError> {
        let mut sent = self.top_up(path);
        for _ in 0..us.div_ceil(FEED_US) {
            self.io.delay_us(FEED_US);
            sent = sent.and_then(|sent| Ok(sent + self.top_up(path)?));
        }
        sent
    }

    /// [`Self::feed`] that fails once the transmitter does not keep up for [`PROGRESS_US`], so one that
    /// stalls late does not pass for what it sent before. Half the rate allows for a late start and a
    /// few underruns.
    fn settle<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>, us: u64) -> Result<(), AudioError> {
        for _ in 0..us / PROGRESS_US {
            if self.feed(path, PROGRESS_US)? < frames(PROGRESS_US) / 2 {
                return Err(AudioError::TransmitterStalled);
            }
        }
        Ok(())
    }

    /// Feeds until `done`, and until the FIFO has played what it held then. Waits at most twice as
    /// long as all that `path` holds now takes, with one recovery.
    fn feed_until<const N: usize>(
        &mut self,
        path: &mut SpeakerPath<'_, N>,
        done: impl Fn(&SpeakerPath<'_, N>) -> bool,
    ) -> Result<(), AudioError> {
        let limit = 2 * (path.frames_left() + RECOVERY_FRAMES + FIFO_FRAMES as usize);
        for _ in 0..limit.div_ceil(frames(FEED_US)) {
            if done(path) {
                // The FIFO was full after its last top-up, so the last sound has left it with this many.
                let sent = self.feed(path, FIFO_US)?;
                return if sent >= FIFO_FRAMES as usize { Ok(()) } else { Err(AudioError::DrainTimeout) };
            }
            self.feed(path, FEED_US)?;
        }
        Err(AudioError::DrainTimeout)
    }
}
