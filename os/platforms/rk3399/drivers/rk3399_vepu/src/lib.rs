//! The RK3399's VEPU121 hardware H.264 encoder: BGRA8888 in physical memory in, Constrained
//! Baseline Annex-B out, with no CPU copy or colour conversion of the picture.
//!
//! Written from `docs/hw-specs/rk3399-vepu-rga2.md` (section numbers in the comments are that
//! card's).
//!
//! - [`regs`]: the register map and the builder of one picture's register words;
//! - [`params`]: the SPS and PPS that match the slice headers the hardware writes;
//! - [`rate`]: fixed-QP and per-picture rate control;
//! - [`encoder`]: bring-up, one encode, reference ping-pong and recovery;
//! - [`probe`]: the first-use hardware checks, which log what the silicon does.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod encoder;
pub mod params;
pub mod probe;
pub mod rate;
pub mod regs;

pub use encoder::{quiesce, Board, Encoded, Request, Vepu};

/// Physical base of the page that holds the encoder, the decoder and their MMU (§1.1).
pub const VPU_BASE: u64 = 0xff65_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VepuError {
    /// Power, clocks, reset or identity did not come up: no encoder register is to be touched.
    Unreachable,
    /// The MMU did not enter bypass.
    Mmu,
    /// A picture size, stride or address the encoder cannot take.
    BadPicture(&'static str),
    NoMemory,
    /// The previous job never ended.
    Busy,
    /// The status register's error bits (§3.6).
    Fuse,
    Bus,
    BufferFull,
    HardwareTimeout,
    /// No completion within the software deadline.
    Deadline,
    /// Completed, but with the wrong macroblock count or an impossible length.
    Incomplete,
    /// The caller's buffer is too small, or refused the bytes.
    Output,
    /// The probes found no byte order that gives an H.264 stream.
    Probe,
    /// The engine could not be reset. It may still own its buffers.
    Dead,
}
