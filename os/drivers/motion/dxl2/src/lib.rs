//! DYNAMIXEL Protocol 2.0 and the XL330-M288-T servo, over any half-duplex serial line.
//!
//! Written from `os/docs/hw/rk3566/microduck-peripherals.md` (packets, control table) and
//! `os/docs/hw/rk3566/microduck-face-board-v1.md` (shared-bus safety, joined replies).
//!
//! The bus may be shared with devices whose register map is unknown. A broadcast reaches them
//! too, so there is no way to send a broadcast Write or Reboot, Factory Reset, Reg Write and
//! Action do not exist here, and Sync Write needs a [`SyncWriteAllowed`] proof.
//!
//! DOD budget:
//! - Layout: flat wire bytes in fixed `[u8; MAX_PACKET]` buffers; replies are slices into them.
//! - Alloc/lock: none. The crate does not link `alloc`.
//! - Reuse: one const CRC table, one packet scanner, one ID bitmask.
//! - Forbid: copies of reply data, rescans of received bytes, per-device tables.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod bus;
pub mod crc;
pub mod fast_sync;
pub mod id_set;
pub mod imu_to_dxl;
pub mod packet;
pub mod xl330;

#[cfg(test)]
mod tests;

pub use bus::{BusConfig, BusPolicy, BusReader, DxlBus, HalfDuplexSerial, StopSummary, SyncReadKind, SyncWriteAllowed};
pub use id_set::IdSet;
pub use packet::{Item, Status, StatusCode, BROADCAST, MAX_ID, MAX_PACKET};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DxlError {
    /// Not a device ID: above 252, and not a permitted broadcast.
    InvalidId(u8),
    /// This instruction is never sent to every device at once.
    BroadcastForbidden,
    /// The ID list is empty or names a device twice, or the data does not match the list.
    InvalidRequest,
    /// The request or its reply does not fit `MAX_PACKET`. Split the ID list.
    BufferTooSmall,
    /// Sync Write without `BusPolicy::VerifiedSyncWriteSafe`.
    SyncWriteForbidden,
    /// Drive Mode bit 3 is set, or could not be read: a goal write might turn torque on.
    TorqueOnByGoalEnabled,
    /// This servo also answers to a Secondary ID, so it obeys goals meant for another one.
    SecondaryIdActive(u8),
    /// Drive Mode must be checked with torque off, and torque is on.
    TorqueEnabled,
    /// A goal write to a servo that has not passed `prepare_goal_safe` or `prepare_fleet_goal_safe`.
    GoalNotPrepared,
    Timeout,
    CrcMismatch,
    /// An intact reply of the wrong size, or from the wrong device.
    UnexpectedReply,
    /// The bytes read back while sending are not the bytes sent.
    EchoMismatch,
    /// The line did not fall quiet after a fault, so a late reply could pass for a new one. Nothing
    /// was sent.
    BusNoisy,
    /// The device refused the instruction. `alert`: it reports a hardware error as well.
    Device { code: StatusCode, alert: bool },
    /// The device did as told but reports a hardware error, so it gets no goals.
    HardwareAlert,
    /// The serial port reported a failure.
    Serial,
}

impl DxlError {
    /// The device's reply said that its Hardware Error Status is not zero.
    pub fn has_hardware_alert(self) -> bool {
        matches!(self, Self::HardwareAlert | Self::Device { alert: true, .. })
    }
}
