//! The I2S1 transmitter: 48 kHz, 16-bit stereo, master, fed through its FIFO.

use crate::clock::I2S_MCLK_HZ;
use crate::regs::*;
use crate::speaker::SpeakerPath;
use crate::{AudioError, MmioSpace};

pub const SAMPLE_RATE_HZ: u32 = 48_000;
/// Bit clocks per frame: 32 per channel, of which 16 carry data.
pub const SCLK_PER_FRAME: u32 = 64;
/// Stereo frames in the FIFO, 0.67 ms.
pub const FIFO_FRAMES: u32 = 32;
/// The FIFO interrupt comes when this many frames are left, 0.33 ms before it runs dry.
const REFILL_THRESHOLD: u32 = 16;
/// The most frames that may be left when the line goes up. Whether the block compares with the threshold or with
/// one more has not been measured, so both are in order.
const HIGHEST_LINE_LEVEL: u32 = REFILL_THRESHOLD + 1;

const SCLK_HZ: u32 = SAMPLE_RATE_HZ * SCLK_PER_FRAME;
const CLKDIV: u32 = I2S_MCLK_HZ / SCLK_HZ - 1;
const _: () = assert!(I2S_MCLK_HZ == 256 * SAMPLE_RATE_HZ && I2S_MCLK_HZ % SCLK_HZ == 0);

const INTCR: u32 = INTCR_RX_THRESHOLD_RESET
    | REFILL_THRESHOLD << INTCR_TX_THRESHOLD_SHIFT
    | INTCR_TX_UNDERRUN_ENABLE
    | INTCR_TX_EMPTY_ENABLE;

/// So many interrupts in a row without a whole refill, and the line counts as stuck.
const IDLE_INTERRUPTS: u8 = 16;

const CLEAR_POLLS: u32 = 100;
const CLEAR_POLL_US: u64 = 10;

pub struct I2sController<M: MmioSpace> {
    io: M,
    underruns: u32,
    /// An underrun stopped the transmitter, and it has not started again yet.
    needs_restart: bool,
    /// Interrupts since the last whole refill.
    idle_interrupts: u8,
}

impl<M: MmioSpace> I2sController<M> {
    /// [`crate::clock::enable_i2s1`] must have run.
    pub fn new(io: M) -> Self {
        Self { io, underruns: 0, needs_restart: false, idle_interrupts: 0 }
    }

    /// Starts the clocks and sends silence. Call [`I2sController::service`] from now on, at least
    /// every 0.6 ms, or from the block's interrupt.
    pub fn start(&mut self) -> Result<(), AudioError> {
        let version = self.io.read32(I2S_VERSION);
        if version != I2S_VERSION_VALUE {
            return Err(AudioError::WrongController { address: I2S1, version });
        }
        self.io.write32(I2S_XFER, 0);
        self.clear()?;
        self.io.write32(I2S_TXCR, TXCR_STEREO_16);
        self.io.write32(I2S_CKR, CKR_COMMON_TX | (SCLK_PER_FRAME - 1) << 8 | (SCLK_PER_FRAME - 1));
        self.io.write32(I2S_CLKDIV, CLKDIV << 8 | CLKDIV);
        self.io.write32(I2S_DMACR, 0);
        self.io.write32(I2S_INTCR, INTCR | INTCR_TX_UNDERRUN_CLEAR);
        for _ in 0..FIFO_FRAMES {
            self.io.write32(I2S_TXDR, 0);
        }
        self.io.write32(I2S_XFER, XFER_TX);
        self.needs_restart = false;
        Ok(())
    }

    /// Tops up the FIFO from `path`. Returns the frames written.
    ///
    /// If the FIFO ran dry, the transmitter starts again with silence and `path` ramps up from zero.
    /// On an error it stands still, and the next call tries again before it takes any speech.
    pub fn service<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>) -> Result<usize, AudioError> {
        if self.underran() {
            path.cut();
            self.restart()?;
        }
        Ok(self.fill(path))
    }

    /// [`Self::service`] for the block's interrupt, which is level-high: when this returns `Ok`, the FIFO is above
    /// its threshold and no underrun is pending, so the line is low. If that fails more than 16 times in a row it
    /// is an [`AudioError::InterruptStuck`]. After any error the caller has to mask the line.
    pub fn service_irq<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>) -> Result<usize, AudioError> {
        let sent = self.service(path)?;
        // A real one finds about half of the FIFO free. A line that is stuck finds a frame or two now and then, as
        // the FIFO plays on.
        if sent >= (FIFO_FRAMES - HIGHEST_LINE_LEVEL) as usize && self.level() > HIGHEST_LINE_LEVEL {
            self.idle_interrupts = 0;
        } else {
            // Also after an underrun: a few are bad luck, and one after the other means that the clock runs wild.
            self.idle_interrupts += 1;
            if self.idle_interrupts > IDLE_INTERRUPTS {
                self.idle_interrupts = 0;
                return Err(AudioError::InterruptStuck);
            }
        }
        Ok(sent)
    }

    /// Whether the FIFO ran dry, until [`Self::restart`] has succeeded.
    pub(crate) fn underran(&mut self) -> bool {
        // The interrupt's state may clear before a retry.
        self.needs_restart |= self.io.read32(I2S_INTSR) & INTSR_TX_UNDERRUN != 0;
        self.needs_restart
    }

    /// Starts again after an underrun, with a FIFO full of silence.
    pub(crate) fn restart(&mut self) -> Result<(), AudioError> {
        self.start()?;
        self.underruns = self.underruns.wrapping_add(1);
        Ok(())
    }

    /// Fills the FIFO from `path`. Returns the frames written: as many have left it since it was last
    /// full.
    pub(crate) fn fill<const N: usize>(&mut self, path: &mut SpeakerPath<'_, N>) -> usize {
        let room = self.room();
        path.render_each(room, |frame| self.io.write32(I2S_TXDR, frame));
        room
    }

    /// [`Self::fill`] with zeros.
    pub(crate) fn fill_silence(&mut self) -> usize {
        let room = self.room();
        for _ in 0..room {
            self.io.write32(I2S_TXDR, 0);
        }
        room
    }

    fn room(&self) -> usize {
        FIFO_FRAMES.saturating_sub(self.level()) as usize
    }

    fn level(&self) -> u32 {
        self.io.read32(I2S_TXFIFOLR) & TXFIFO_LEVEL_MASK
    }

    /// How often the FIFO ran dry: the caller serviced it too late.
    pub fn underruns(&self) -> u32 {
        self.underruns
    }

    /// Stops SCLK and LRCK. The path must be silent and must have filled the FIFO with that silence:
    /// call it one [`I2sController::service`] after [`SpeakerPath::is_silent`] turned true. The codec
    /// loses its frames, so mute the amplifier and the codec first. MCLK comes from the clock
    /// controller and keeps running.
    pub fn stop<const N: usize>(&mut self, path: &SpeakerPath<'_, N>) -> Result<(), AudioError> {
        if !path.is_silent() {
            return Err(AudioError::StillAudible);
        }
        self.halt()
    }

    /// [`Self::stop`] whatever still plays: only for an output that nobody can hear.
    pub fn halt(&mut self) -> Result<(), AudioError> {
        self.needs_restart = false;
        self.io.write32(I2S_INTCR, INTCR_RX_THRESHOLD_RESET);
        self.io.write32(I2S_XFER, 0);
        self.clear()
    }

    fn clear(&self) -> Result<(), AudioError> {
        self.io.write32(I2S_CLR, CLR_TX_RX);
        for _ in 0..CLEAR_POLLS {
            if self.io.read32(I2S_CLR) & CLR_TX_RX == 0 {
                return Ok(());
            }
            self.io.delay_us(CLEAR_POLL_US);
        }
        Err(AudioError::ClearTimeout)
    }
}
