//! Rockchip RK3399 SoC drivers for MakepadOS, as on the Rigol DHO900 oscilloscope.
//!
//! Every block is reached through `mmio::MmioSpace`, so the register sequences, state machines
//! and calculations here run unchanged against the hardware (kernel's `PhysMmio`) and against
//! the deterministic `MockMmio` of the host tests.
//!
//! Written from the RK3399 TRM register maps, the Synopsys DesignWare block documentation, the
//! SD Physical Layer Simplified Specification and the board's device tree.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod boot_control;
pub mod cru_grf;
pub mod dwmmc;
pub mod ext4_pinned;
pub mod gpio;
pub mod i2c;
pub mod mmio;
pub mod opp;
pub mod pmu;
pub mod rk808_rtc;
pub mod spi;
pub mod tsadc_pwm_wdt;
pub mod uart;

use makepad_os_core::hal::HalError;

/// The `compatible` this driver binds to.
pub const DTB_COMPATIBLE: &str = "rockchip,rk3399";

/// What a block driver reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocError {
    /// The hardware did not reach the expected state in time.
    Timeout,
    /// An I2C target did not acknowledge.
    Nak,
    /// A transfer failed (bus error, FIFO over/underrun).
    Io,
    /// A CRC check failed on the wire.
    Crc,
    /// No card, no device, nothing answering.
    NoDevice,
    /// The caller asked for something out of range.
    InvalidArg,
    /// The operation is refused by policy (a write to a protected partition).
    ReadOnly,
    /// On-media data does not have the expected structure.
    Corrupt,
}

impl From<SocError> for HalError {
    fn from(e: SocError) -> Self {
        match e {
            SocError::InvalidArg => HalError::InvalidArg,
            SocError::ReadOnly => HalError::Unsupported,
            SocError::NoDevice => HalError::NotFound,
            SocError::Corrupt => HalError::Corrupt,
            SocError::Timeout | SocError::Nak | SocError::Io | SocError::Crc => HalError::Io,
        }
    }
}

pub type SocResult<T> = Result<T, SocError>;
