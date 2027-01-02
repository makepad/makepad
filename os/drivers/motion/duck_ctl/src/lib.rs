//! The MicroDuck's 50 Hz controller: fifteen servos and a body IMU in, a trained policy or a held
//! pose, limited goals out, and `DuckLinkV2` to whoever drives it.
//!
//! The caller owns the clock and the wires. Every 20 ms it hands [`DuckController::tick`] the time
//! and the newest body IMU sample, and it passes on each [`wire::Message`] that it receives.
//!
//! Two facts about the robot shape this crate, both from `os/docs/hw/rk3566/`:
//! - The robot balances by the IMU in its body, which sits behind a board on the servo bus:
//!   [`DxlBodyImu`]. Its LSM6DSV16X is in the head, which turns against the body. So the controller
//!   takes samples from any source, and each source needs a [`BodyMount`] proof.
//! - That board hears every broadcast, and what it makes of a write is not known. Goals therefore go out as one addressed write per servo,
//!   until the bus carries `BusPolicy::VerifiedSyncWriteSafe`.
//!
//! DOD budget:
//! - Layout: fixed arrays of small `Copy` structs, by [`Servo`]; policy weights stay in the file.
//! - Alloc/lock: none. The crate does not link `alloc`.
//! - Reuse: one servo read a tick brings position, current, voltage, temperature and alerts.
//! - Forbid: weight copies, name lookups in a tick, goals that skip [`config::ServoConfig::limit`] and
//!   [`config::ServoConfig::follow`].
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod config;
pub mod controller;
pub mod policy;
pub mod safety;
pub mod wire;

#[cfg(test)]
mod tests;

pub use config::{AboveRating, Config, OnFall, PickupConfig, Servo, ServoConfig, ServoMap, Supply, JOINTS, SERVOS};
pub use controller::{check_policy, BodyMount, DuckController, DxlBodyImu, ImuSample, LsmBodyImu, PolicySlot, Refusal};
pub use policy::{MlpPolicy, PolicyError};
pub use safety::Fault;
