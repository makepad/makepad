//! Synchronous, allocation-free NT products after backend initialization.
//! For `[m, n, k]`, A is row-major [m, k], weights are [n, k], and the
//! result overwrites [m, n]. Byte weights use little-endian GGUF layout.
//! Each packed row includes a complete last block even for a partial K.
//! Callers with a padded tensor pass the logical K here.
#![no_std]
#![deny(unsafe_code)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

mod backend;
mod detect;
pub mod scalar;

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod neon;
// Relax does not assemble SME: its builds use NEON.
#[cfg(all(feature = "std", not(makepad_os), not(relax), target_arch = "aarch64", target_os = "macos"))]
mod sme2;
#[cfg(all(feature = "std", not(makepad_os), target_arch = "x86_64"))]
mod x86;

pub use backend::{CpuMatrix, PackedF32, gemm_f32, gemm_packed_f32, gemm_f16_acc_f32, gemv_q4_0_f32, gemv_q4_k_f32, gemv_q8_0_f32};
pub use detect::{CpuMatrixCaps, detect};
pub use makepad_ai_accel::{AccelError, AccelResult, CpuMatrixBackend, StorageEncoding};

/// GGML type IDs and block geometry as used by the loader.
pub const Q4_0: StorageEncoding = StorageEncoding::Packed {
    format: 2, elements: 32, bytes: 18, alignment: 2,
};
pub const Q8_0: StorageEncoding = StorageEncoding::Packed {
    format: 8, elements: 32, bytes: 34, alignment: 2,
};
pub const Q4_K: StorageEncoding = StorageEncoding::Packed {
    format: 12, elements: 256, bytes: 144, alignment: 2,
};
