//! Duplex audio on the RK3566 MicroDuck: the PDM head microphone, the I2S1 speaker path and a
//! register guard for the RK809 codec.
//!
//! Written from the specification `rk3566.rk3566-audio` (`os/docs/hw/rk3566/`). The speaker has played
//! on the robot, fed by polling. What a wrong guess could damage is a refusal here:
//!
//! - The codec shares its I2C address with the regulators of the CPU and the DRAM. All its writes go
//!   through [`Rk809CodecGuard`], which knows only the codec's registers and stops at any other.
//! - The amplifier's active level belongs to the board. [`Amplifier::enable`] and [`Rk809CodecGuard::unmute`]
//!   need an [`AmpPolarity`] that somebody measured. [`FACE_BOARD_V1_AMP`] names none, so playing
//!   takes an explicit [`SpeakerOutput::with_verified_polarity`].
//! - No route plays unless it is asked for. [`CodecRoutingProfile::Silent`] is the default.
//!
//! [`SpeakerOutput`] owns the speaker's parts and keeps their order. By hand it is:
//!
//! 1. [`Amplifier::new`], first of all: the pad is an output at its off level from here on.
//! 2. [`clock::enable_i2s1`], [`I2sController::start`]: the codec needs its master clock.
//! 3. [`Rk809CodecGuard::identify`], then [`Rk809CodecGuard::apply`]: ends muted.
//! 4. [`Rk809CodecGuard::unmute`], [`Amplifier::enable`], then [`SpeakerPath::set_muted`] with `false`.
//! 5. [`clock::enable_pdm`] and [`PdmController::start`] for the microphone, at any time.
//!
//! An interrupt can feed the FIFO instead, with [`I2sController::service_irq`], while a thread does these steps.
//! [`SpeakerPath::hold`] then keeps the speech until the output is open. [`PdmController::service_irq`] is the
//! microphone's.
//!
//! To stop: mute the path, wait until it is silent, then amplifier, codec and controller.
//!
//! DOD budget:
//! - Layout: flat rings of one `u32` per sample, the sample and its gap mark, and one `u32` per
//!   stereo frame, the FIFOs' own format.
//! - Alloc/lock: none. The crate does not link `alloc`; threads and interrupts meet in atomics only.
//! - Reuse: one ring type for both directions, one gain ramp for mute, underrun and start.
//! - Forbid: floats, unbounded waits, per-sample register reads, replay of old samples.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod board;
pub mod clock;
pub mod codec;
pub mod dsp;
pub mod duplex;
pub mod i2s;
pub mod output;
pub mod pdm;
mod regs;
pub mod ring;
pub mod speaker;
#[cfg(test)]
mod tests;
pub mod tone;

pub use board::{AmpPad, AmpPolarity, AmpState, Amplifier, FACE_BOARD_V1_AMP};
pub use codec::{CodecRoutingProfile, DacGain, HeadphoneBoost, Rk809CodecGuard};
pub use duplex::{AudioDuplexFramer, SpeakerPush};
pub use i2s::I2sController;
pub use output::SpeakerOutput;
pub use pdm::{CaptureRate, MicStats, MonoMix, PdmConfig, PdmController};
pub use ring::{Consumer, PcmRing, Producer};
pub use speaker::{SourceRate, SpeakerPath};
pub use tone::Tone;

/// The rate of both PCM streams on the link, and in the rings unless a [`SourceRate`] says otherwise.
pub const LINK_RATE_HZ: u32 = 16_000;
/// 20 ms at [`LINK_RATE_HZ`].
pub const FRAME_SAMPLES: usize = 320;

/// 32-bit register access at physical addresses, and the platform's delay.
pub trait MmioSpace {
    fn read32(&self, addr: u64) -> u32;
    fn write32(&self, addr: u64, value: u32);
    /// Busy-waits `us` microseconds.
    fn delay_us(&self, us: u64);
}

impl<M: MmioSpace + ?Sized> MmioSpace for &M {
    fn read32(&self, addr: u64) -> u32 {
        (**self).read32(addr)
    }
    fn write32(&self, addr: u64, value: u32) {
        (**self).write32(addr, value)
    }
    fn delay_us(&self, us: u64) {
        (**self).delay_us(us)
    }
}

/// Register access to the devices of one I2C bus.
pub trait I2cBus {
    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> Result<(), I2cError>;
    /// Sends `reg`, then a repeated start, then reads `buf`.
    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> Result<(), I2cError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum I2cError {
    Nak,
    Timeout,
    Bus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioError {
    /// Not a writable codec register: a regulator, the RTC, the gauge, or a codec address that the
    /// datasheet does not define. Nothing was sent.
    ForbiddenPmicRegister(u8),
    /// The value would raise the output above the gain cap. Nothing was sent.
    GainAboveCap { reg: u8, value: u8 },
    /// The value sets reserved, read-only or internal bits, or is no defined code. Nothing was sent.
    ForbiddenCodecValue { reg: u8, value: u8 },
    /// Would touch the output's level or power while the codec is not known to be muted, or end the
    /// mute other than by [`Rk809CodecGuard::unmute`]. Nothing was sent.
    UnsafeCodecSequence { reg: u8, value: u8 },
    /// [`Rk809CodecGuard::identify`] has not succeeded on this bus.
    NotIdentified,
    /// The device at the codec's address is not an RK809. Nothing was written.
    WrongChip { name: u8, version: u8 },
    /// The route has no output to unmute.
    SilentRoute,
    CodecReadback { reg: u8, expected: u8, found: u8 },
    I2c(I2cError),
    /// A controller's version register does not fit the specification. Nothing was written.
    WrongController { address: u64, version: u32 },
    /// A controller did not finish clearing its logic.
    ClearTimeout,
    /// No divider pair gives this rate exactly.
    ClockRatio { source_hz: u32, target_hz: u32 },
    /// The amplifier cannot be turned on, nor the codec unmuted.
    AmpPolarityUnknown,
    /// The speaker path is not silent yet: stopping its clocks now would click.
    StillAudible,
    /// The queue did not play out in time, or what was in the FIFO then did not leave it: the
    /// transmitter takes no frames, or the producer keeps writing.
    DrainTimeout,
    /// The transmitter sent less than half of its frames for 5 ms while the speaker started.
    TransmitterStalled,
    /// A controller's interrupt came again and again, and no service of its FIFO quieted it.
    InterruptStuck,
    /// A frame that is not one of [`AudioDuplexFramer`]'s.
    BadFrame,
}
