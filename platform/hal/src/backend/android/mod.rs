//! Android's Activity is host-owned; JNI callbacks never enter the HAL's world lock.
//! Every native on MakepadNative (shell, media, network) is registered together, strictly.
pub mod state;
pub mod frame_results;
#[cfg(target_os = "android")]
mod shell;
#[cfg(target_os = "android")]
mod gles_fallback;
#[cfg(target_os = "android")]
mod surface;
#[cfg(target_os = "android")]
pub(crate) mod xr;
#[cfg(target_os = "android")]
pub use xr::system_property;
#[cfg(target_os = "android")]
pub mod jni;
#[cfg(target_os = "android")]
pub mod inject;
#[cfg(target_os = "android")]
pub use shell::{open, AndroidBackend, AndroidParams};
#[cfg(target_os = "android")]
pub use jni::register_natives;

#[cfg(target_os = "android")]
pub mod assets;

#[cfg(target_os = "android")]
pub mod socket;

#[cfg(target_os = "android")]
pub mod fleet;

#[cfg(target_os = "android")]
pub mod standalone;

#[cfg(target_os = "android")]
pub mod media;
#[cfg(target_os = "android")]
pub(crate) mod jhelp;
#[cfg(target_os = "android")]
pub mod performance_hint;

#[cfg(target_os = "android")]
pub(crate) mod a11y;
#[cfg(target_os = "android")]
pub(crate) mod native_layer;

#[cfg(all(test, target_os = "linux", not(makepad_os)))]
#[path = "xr/abi_tests.rs"]
mod xr_abi_tests;
