//! The PDM microphone: two channels on data line 1, drained from the FIFO into a 16 kHz mono ring.

use crate::clock::exact_fraction;
use crate::dsp::{average, Decimator3};
use crate::regs::*;
use crate::ring::Producer;
use crate::{AudioError, MmioSpace};

/// Stereo frames in the FIFO: 2.7 ms at 48 kHz, 8 ms at 16 kHz.
pub const FIFO_FRAMES: u32 = 128;

/// What the filters behind the CIC decimate by, from the one rate that was measured.
const FIXED_RATIO: u32 = 16;
/// So many interrupts in a row that found next to nothing, and the line counts as stuck.
const IDLE_INTERRUPTS: u8 = 16;

const CLEAR_POLLS: u32 = 100;
const CLEAR_POLL_US: u64 = 10;

/// The rate of the hardware filter. The ring gets 16 kHz either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureRate {
    /// Decimated by [`Decimator3`].
    Hz48000,
    /// Used as it comes: a third of the FIFO traffic, a slower microphone clock.
    Hz16000,
}

/// The microphone's clock for a [`CaptureRate`] and the fields that go with it.
struct Filter {
    clock_hz: u32,
    rate_code: u32,
    /// The CIC filter decimates by 16 >> this.
    cic_code: u32,
}

impl Filter {
    const fn rate_hz(&self) -> u32 {
        self.clock_hz / ((16 >> self.cic_code) * FIXED_RATIO)
    }
}

impl CaptureRate {
    const fn filter(self) -> Filter {
        match self {
            Self::Hz48000 => Filter { clock_hz: 3_072_000, rate_code: 3, cic_code: 2 },
            Self::Hz16000 => Filter { clock_hz: 2_048_000, rate_code: 1, cic_code: 1 },
        }
    }
}
const _: () = assert!(CaptureRate::Hz48000.filter().rate_hz() == 48_000 && CaptureRate::Hz16000.filter().rate_hz() == 16_000);

#[derive(Clone, Copy, Debug)]
struct Channel {
    min: i16,
    max: i16,
    nonzero: u32,
    /// Of the absolute values.
    sum: u64,
    /// Of the squares.
    energy: u64,
}

impl Channel {
    const EMPTY: Self = Self { min: i16::MAX, max: i16::MIN, nonzero: 0, sum: 0, energy: 0 };

    fn add(&mut self, sample: i16) {
        (self.min, self.max) = (self.min.min(sample), self.max.max(sample));
        self.nonzero += u32::from(sample != 0);
        self.sum += u64::from(sample.unsigned_abs());
        self.energy += u64::from(sample.unsigned_abs()).pow(2);
    }
}

/// What the two channels carried, ahead of the [`MonoMix`]: tells whether one or two microphones are
/// fitted. Good for a day of frames.
#[derive(Clone, Copy, Debug)]
pub struct MicStats {
    frames: u32,
    left: Channel,
    right: Channel,
    /// Of the absolute differences. An open channel may only repeat the other one.
    difference: u64,
}

const _: () = assert!(core::mem::size_of::<MicStats>() <= 64 && !core::mem::needs_drop::<MicStats>());

impl MicStats {
    pub const fn new() -> Self {
        Self { frames: 0, left: Channel::EMPTY, right: Channel::EMPTY, difference: 0 }
    }

    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// The mean square of both channels' samples: the loudness, 0 without frames.
    pub fn mean_square(&self) -> u64 {
        let samples = 2 * u64::from(self.frames);
        (self.left.energy + self.right.energy).checked_div(samples).unwrap_or(0)
    }

    /// The largest absolute sample of either channel.
    pub fn peak(&self) -> u16 {
        if self.frames == 0 { return 0; }
        [self.left, self.right].into_iter().map(|c| c.min.unsigned_abs().max(c.max.unsigned_abs())).max().unwrap_or(0)
    }

    fn add(&mut self, [left, right]: [i16; 2]) {
        self.frames += 1;
        self.left.add(left);
        self.right.add(right);
        self.difference += u64::from(left.abs_diff(right));
    }
}

impl Default for MicStats {
    fn default() -> Self {
        Self::new()
    }
}

/// Averages are of absolute values.
impl core::fmt::Display for MicStats {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Some(frames) = core::num::NonZeroU64::new(self.frames.into()) else { return f.write_str("L=[] R=[]") };
        for (name, c) in [("L", &self.left), ("R", &self.right)] {
            write!(f, "{name}=[{}..{}, nz={}, avg={}] ", c.min, c.max, c.nonzero, c.sum / frames)?;
        }
        write!(f, "L-R=[avg={}]", self.difference / frames)
    }
}

/// How two channels become one. An average loses 6 dB if only one microphone is fitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonoMix {
    Average,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdmConfig {
    /// As [`crate::clock::enable_pdm`] returned it.
    pub mclk_hz: u32,
    pub rate: CaptureRate,
    pub mix: MonoMix,
    /// Frames in the FIFO that raise the interrupt, 1 to [`FIFO_FRAMES`].
    pub interrupt_frames: u8,
}

pub struct PdmController<M: MmioSpace> {
    io: M,
    config: PdmConfig,
    decimator: Decimator3,
    overruns: u32,
    /// Interrupts since the last one that found what it came for.
    idle_interrupts: u8,
}

impl<M: MmioSpace> PdmController<M> {
    /// [`crate::clock::enable_pdm`] must have run.
    pub fn new(io: M, config: PdmConfig) -> Self {
        Self { io, config, decimator: Decimator3::new(), overruns: 0, idle_interrupts: 0 }
    }

    pub fn start(&mut self) -> Result<(), AudioError> {
        let version = self.io.read32(PDM_VERSION);
        if version != PDM_VERSION_VALUE {
            return Err(AudioError::WrongController { address: PDM, version });
        }
        let Filter { clock_hz, rate_code, cic_code } = self.config.rate.filter();
        let (numerator, denominator) = exact_fraction(self.config.mclk_hz, clock_hz)?;

        // Most fields accept a write only while the receiver is stopped.
        self.io.write32(PDM_SYSCONFIG, 0);
        self.io.write32(PDM_CTRL0, CTRL0_PATH0_16 | rate_code << CTRL0_RATE_SHIFT);
        self.io.write32(PDM_CTRL1, u32::from(numerator) << 16 | u32::from(denominator));
        self.io.write32(PDM_CLK_CTRL, CLK_CTRL_INPUT_MAP | CLK_CTRL_CLOCK_ON | cic_code);
        self.io.write32(PDM_HPF_CTRL, HPF_60HZ);
        self.io.write32(PDM_DMA_CTRL, DMA_OFF);
        self.io.write32(PDM_FIFO_CTRL, (self.interrupt_frames() - 1) << FIFO_THRESHOLD_SHIFT);
        self.clear()?;
        self.decimator = Decimator3::new();
        self.idle_interrupts = 0;
        self.io.write32(PDM_INT_CLR, INT_OVERFLOW);
        self.io.write32(PDM_INT_EN, INT_THRESHOLD | INT_OVERFLOW);
        self.io.write32(PDM_SYSCONFIG, SYSCONFIG_START);
        Ok(())
    }

    fn interrupt_frames(&self) -> u32 {
        u32::from(self.config.interrupt_frames).clamp(1, FIFO_FRAMES)
    }

    /// Moves what the FIFO holds into `out` as 16 kHz mono, and returns the frames taken from the
    /// FIFO. Bounded by the FIFO's size. Call it from the block's interrupt, or more often than
    /// [`FIFO_FRAMES`] fill.
    pub fn service<const N: usize>(&mut self, out: &mut Producer<'_, N>) -> usize {
        self.drain(out, |_| {})
    }

    /// [`Self::service`], with both channels of every frame added to `stats`.
    pub fn service_measured<const N: usize>(&mut self, out: &mut Producer<'_, N>, stats: &mut MicStats) -> usize {
        self.drain(out, |channels| stats.add(channels))
    }

    /// Adds what the FIFO holds to `stats` and drops it: [`Self::service_measured`] without a listener.
    pub fn measure(&mut self, stats: &mut MicStats) -> usize {
        let frames = self.take_frames(|_, channels| stats.add(channels));
        self.take_overflow();
        frames
    }

    /// [`Self::service`] for the block's interrupt, which is level-high: afterwards the FIFO is below its threshold and
    /// no overflow is pending, so the line is low. If more than 16 in a row find next to nothing it is an
    /// [`AudioError::InterruptStuck`], and the caller has to mask the line.
    pub fn service_irq<const N: usize>(&mut self, out: &mut Producer<'_, N>) -> Result<usize, AudioError> {
        let frames = self.service(out);
        self.answered(frames)
    }

    /// [`Self::measure`] for the block's interrupt, see [`Self::service_irq`].
    pub fn measure_irq(&mut self, stats: &mut MicStats) -> Result<usize, AudioError> {
        let frames = self.measure(stats);
        self.answered(frames)
    }

    fn answered(&mut self, frames: usize) -> Result<usize, AudioError> {
        // A line that is stuck finds a frame now and then, as the microphones go on.
        if 2 * frames >= self.interrupt_frames() as usize {
            self.idle_interrupts = 0;
        } else {
            self.idle_interrupts += 1;
            if self.idle_interrupts > IDLE_INTERRUPTS {
                self.idle_interrupts = 0;
                return Err(AudioError::InterruptStuck);
            }
        }
        Ok(frames)
    }

    fn drain<const N: usize>(&mut self, out: &mut Producer<'_, N>, mut tap: impl FnMut([i16; 2])) -> usize {
        let frames = self.take_frames(|mic, channels| {
            tap(channels);
            let mono = mix(mic.config.mix, channels);
            let sample = match mic.config.rate {
                CaptureRate::Hz48000 => mic.decimator.push(mono),
                CaptureRate::Hz16000 => Some(mono),
            };
            if let Some(sample) = sample {
                out.push(core::iter::once(sample));
            }
        });
        // How many is not known.
        if self.take_overflow() { out.note_lost(1); }
        frames
    }

    fn take_frames(&mut self, mut each: impl FnMut(&mut Self, [i16; 2])) -> usize {
        let frames = (self.io.read32(PDM_FIFO_CTRL) & FIFO_LEVEL_MASK).min(FIFO_FRAMES) as usize;
        for _ in 0..frames {
            let word = self.io.read32(PDM_RXFIFO);
            each(self, [word as u16 as i16, (word >> 16) as u16 as i16]);
        }
        frames
    }

    fn take_overflow(&mut self) -> bool {
        let overflowed = self.io.read32(PDM_INT_ST) & INT_OVERFLOW != 0;
        if overflowed {
            self.io.write32(PDM_INT_CLR, INT_OVERFLOW);
            self.overruns = self.overruns.wrapping_add(1);
        }
        overflowed
    }

    /// How often the FIFO overflowed: the caller serviced it too late.
    pub fn overruns(&self) -> u32 {
        self.overruns
    }

    /// Stops the receiver and the microphone's clock.
    pub fn stop(&mut self) -> Result<(), AudioError> {
        self.io.write32(PDM_INT_EN, 0);
        self.io.write32(PDM_SYSCONFIG, 0);
        let cleared = self.clear();
        self.io.write32(PDM_CLK_CTRL, CLK_CTRL_INPUT_MAP);
        cleared
    }

    fn clear(&self) -> Result<(), AudioError> {
        self.io.write32(PDM_SYSCONFIG, SYSCONFIG_CLEAR);
        for _ in 0..CLEAR_POLLS {
            if self.io.read32(PDM_SYSCONFIG) & SYSCONFIG_CLEAR == 0 {
                return Ok(());
            }
            self.io.delay_us(CLEAR_POLL_US);
        }
        Err(AudioError::ClearTimeout)
    }
}

fn mix(mix: MonoMix, channels: [i16; 2]) -> i16 {
    match mix {
        MonoMix::Average => average(channels),
        MonoMix::Left => channels[0],
        MonoMix::Right => channels[1],
    }
}
