//! The RK3566's VEPU540 hardware H.264 encoder: NV12, YUYV or BGRA in physical memory in, a Constrained
//! Baseline Annex B stream of IDR pictures at constant QP out.
//!
//! Written from the specification `rk3566.rk3566-vepu540` (`os/docs/hw/rk3566/`). Its open questions are
//! limits of this driver, not guesses in it:
//!
//! - The stream's byte order, the unit of its length, the read pointer rule and the interrupt mask's polarity
//!   are unknown. [`Vepu::calibrate_h1`] finds them with one grey picture, and [`Vepu::encode_idr`] refuses to
//!   run before that, or before [`Vepu::set_calibration`] has passed on what an earlier run found.
//! - P pictures need two motion search settings without a known formula. There are none here.
//! - Both MMUs are in bypass, so nothing confines a wrong address. Every buffer that the encoder writes lies between
//!   patterned guards in one region. They show an overrun, they do not stop it.
//! - In a single slice, the rows below the first are predicted wrong without further settings. [`Vepu::probe_h1`] codes
//!   two flat pictures of different tones with some of them, and live pictures use one that is right at their own size.
//!
//! The order of use: [`Vepu::probe_state`], which only reads the power and clock controllers,
//! [`Vepu::power_up_and_init`], [`Vepu::calibrate_h1`] and [`Vepu::probe_h1`], then
//! [`Vepu::encode_idr`] per picture. After [`Vepu::power_down`] it begins with the power again, and the calibration
//! stays. A picture ends by interrupt. Only power, reset and MMU states are polled, each for at most 1 ms.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

mod encoder;
mod mmu;
mod nv12;
mod profile;
mod regs;
mod sps_pps;
#[cfg(test)]
mod tests;

pub use encoder::{
    BringUp, Calibration, ColourRange, Encoded, Failure, H1Probes, H1Report, LengthUnit, Measured, Probe, PackedStride, PicSize, PictureStatus, ProbeState,
    ReadPointer, Source, SourceFormat, State, Vepu, DRAM_END,
};
pub use mmu::MmuState;
pub use nv12::{rgb8_to_nv12, write_test_picture};
pub use profile::{Layer2Scan, Profile};
pub use sps_pps::{start_code, IdrSliceHeader, ParameterSets};

/// The encoder's interrupt: SPI 140, level-high.
pub const ENCODER_INTID: u32 = 172;

/// 32-bit register access at physical addresses. The registers lie in the pages of the encoder (0xfdf40000),
/// the PMU (0xfdd90000) and the CRU (0xfdd20000), all mapped as device memory.
pub trait VepuMmio {
    fn read32(&mut self, address: u32) -> u32;
    fn write32(&mut self, address: u32, value: u32);
    /// Completes all earlier memory and register writes before any later register write (`dsb sy`).
    fn dma_barrier(&mut self);
}

/// One physically contiguous buffer that the CPU and the encoder share. Offsets count from its start, and a
/// range outside it is the caller's error.
///
/// The encoder does not snoop the CPU's caches. On an uncached mapping [`Self::clean`] and
/// [`Self::invalidate`] have nothing to do.
pub trait VepuDma {
    /// The physical address of the first byte.
    fn bus(&self) -> u64;
    fn len(&self) -> usize;
    fn read(&self, offset: usize, to: &mut [u8]);
    fn fill(&mut self, offset: usize, len: usize, byte: u8);
    fn write(&mut self, offset: usize, from: &[u8]);
    /// Writes the CPU's cached changes back to memory and drops the lines, so that none can be written back
    /// over what the encoder writes (`dc civac`).
    fn clean(&mut self, offset: usize, len: usize);
    /// Drops the CPU's cached copies, before a look at what the encoder wrote.
    fn invalidate(&mut self, offset: usize, len: usize);
}

/// The encoder's interrupt line, [`ENCODER_INTID`]. It is masked at the interrupt controller except during
/// [`Self::wait_frame_done`].
pub trait VepuIrq {
    /// Unmasks the line and sleeps until its handler has run and `ready`, which reads the encoder's status,
    /// is true. Sleeps for at most `timeout_ns`. The handler masks the line, as the status stays set until the
    /// driver clears it. The line is masked again on return, also after a timeout.
    ///
    /// Returns whether the handler ran. If only `ready` became true, the interrupt is missing: return false.
    fn wait_frame_done(&mut self, timeout_ns: u64, ready: impl FnMut() -> bool) -> bool;
}

/// Time for the reset pulse and for the limit on each wait for a power, reset or MMU state.
pub trait VepuClock {
    fn now_ns(&mut self) -> u64;
    fn delay_us(&mut self, us: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VepuError {
    /// [`Vepu::power_up_and_init`] has not succeeded, or a recovery failed after it. Run it again.
    NotReady,
    /// The encoder could not be stopped or turned off, so it may still write to memory. Keep the buffers out
    /// of use and leave the block alone until the next boot.
    Dead,
    /// PD_RKVENC or its bus did not reach a state within 1 ms. Holds the register and its value.
    Power { address: u32, found: u32 },
    Readback { address: u32, expected: u32, found: u32 },
    /// A clock's rate is unknown or above 297 MHz. Holds the selector and its value.
    ClockRate { address: u32, found: u32 },
    /// An MMU did not enter bypass, left it, or faulted.
    Mmu { index: usize, state: MmuState },
    /// The version register of something else than this encoder.
    WrongVersion(u32),
    /// What is wrong with a picture's size, stride, format or QP.
    BadPicture(&'static str),
    /// What is wrong with a buffer's address or length.
    BadBuffer(&'static str),
    /// [`Calibration::length`] is not known yet.
    NotCalibrated,
    /// The encoder was not idle before a start. Holds its working state and its interrupt status.
    Busy { working: u32, status: u32 },
    /// The encoder reported nothing within 100 ms.
    Deadline,
    /// The encoder reported this status, but no interrupt arrived within 100 ms.
    InterruptMissing { status: u32 },
    /// A read or write bus error, or too many open writes. Holds the bus state.
    Bus { state: u32 },
    /// The stream did not fit. `written` is how far it got, in steps of 16 bytes.
    StreamFull { written: u32 },
    Watchdog,
    UnexpectedStatus(u32),
    /// Finished with the wrong number of macroblocks.
    Incomplete { macroblocks: u32 },
    /// Some macroblock was not coded at the picture's QP.
    QpSum { expected: u32, found: u32 },
    /// The interrupt status could not be cleared.
    StatusStuck(u32),
    /// The encoder wrote outside its buffers, at this offset in the work memory.
    Overrun { offset: usize },
    /// The length register does not fit the stream in memory. Holds the register, and how far
    /// the encoder wrote: up to the last changed byte in H1, by its write address later.
    BadLength { register: u32, written: u32 },
    /// The stream does not start with the slice header that was asked for. Holds its first bytes.
    BadStream([u8; 16]),
    /// The caller's output buffer must hold this many bytes.
    OutputTooSmall { needed: usize },
}

/// The limit on each wait for a power, reset or MMU state.
const STATE_NS: u64 = 1_000_000;
const STATE_POLL_US: u32 = 5;

/// Polls a hardware state for at most 1 ms. Never used to wait for a picture.
fn wait_until(clock: &mut impl VepuClock, mut reached: impl FnMut() -> bool) -> bool {
    let start = clock.now_ns();
    while !reached() {
        if clock.now_ns().saturating_sub(start) >= STATE_NS {
            // The thread may have been away for the whole time.
            return reached();
        }
        clock.delay_us(STATE_POLL_US);
    }
    true
}
