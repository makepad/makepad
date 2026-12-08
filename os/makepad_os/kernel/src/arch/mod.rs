//! Architecture selection. Everything above this module speaks to `CurrentArch` and the HAL
//! traits of `makepad-os-core`.

#[cfg(target_arch = "x86_64")]
pub mod x86_64;
#[cfg(target_arch = "x86_64")]
pub use self::x86_64::X64 as CurrentArch;

#[cfg(target_arch = "aarch64")]
pub mod arm64;
#[cfg(target_arch = "aarch64")]
pub use self::arm64::Arm64 as CurrentArch;
