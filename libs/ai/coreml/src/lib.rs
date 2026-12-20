//! Static neural graph compilation for Core ML.
//!
//! [`mil::emit`] works without Apple frameworks. [`CoreMlBackend`] runs
//! synchronously on a macOS 13+ worker. Use [`CoreMlBackend::allocate`] for
//! each input and output and the accelerator's `NeuralGraphBackend` trait
//! to compile, enqueue and destroy a plan. Release retired fences and free
//! arrays when finished. An application owns its private cache directory.
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]

mod wire;
mod backend;
mod digest;
mod pixel;
pub use pixel::PixelBufferIo;
pub mod cache;
pub mod mil;
pub use backend::CoreMlBackend;

/// Placement is chosen by Core ML for each operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(isize)]
pub enum ComputeUnits {
    CpuOnly = 0,
    All = 2,
    #[default]
    CpuAndNeuralEngine = 3,
}

#[cfg(target_os = "macos")]
mod runtime;
#[cfg(not(target_os = "macos"))]
#[path = "stub.rs"]
mod runtime;

#[cfg(test)]
mod tests;
