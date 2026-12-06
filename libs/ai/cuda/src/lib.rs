//! THE CUDA store: the CUDA runtime entry points over the Driver API, cuBLAS
//! and cuDNN loaded at run time, every Splash kernel with its host, the
//! dense `gpu_*` launch surface, and the llm ops (`llm_ops`). No build of it
//! links a CUDA library.
//! Plan of record: /aiarch.md §1 + §4.

// Declared first, and with `#[macro_use]`, so `cuda_rt!` is in scope for
// every module below: `macro_rules!` visibility is textual.
#[macro_use]
mod link_gate;

// The CPU quant kernels, the accel specs and the op profiler are backend-
// neutral and live in makepad-ai-loader; the launch surface reaches them as
// `crate::{quant, accel, prof}`. Nothing here re-exports them — consumers
// import from the loader, so a build without this crate loses nothing.
#[allow(unused_imports)] // launch.rs is an empty stub off linux/windows-with-kernels
use makepad_ai_loader::{accel, prof, quant};

mod cublas_rt;
pub mod cudnn;
pub mod cudnn_v8_bench;
pub mod driver;
mod driver_rt;
mod dynlib;
pub mod launch_profile;
pub mod ptx_driver;
pub mod ptx_library;
pub mod splash_affine;
pub mod splash_aux;
pub mod splash_llm;
pub mod splash_llm_fattn;
pub mod splash_llm_mmq;
pub mod splash_quant;
pub mod splash_diff_core;
pub mod splash_diff_vision;
pub mod splash_diff_mma;
pub mod splash_train;
pub mod splash_geom_paint;
pub mod splash_ops;
pub mod launch;
pub mod geometry_ops;
pub mod llm_ops;
pub mod roformer_ops;
pub mod train;

pub use driver::*;
// `launch` is an empty stub off linux/windows-with-kernels (e.g. this
// macOS build), so the glob has nothing to re-export there.
#[allow(unused_imports)]
pub use launch::*;
// Both modules export `is_available`. Prefer the driver probe (device
// count) at the crate root so `crate::is_available()` is unambiguous on
// linux/windows where launch.rs is not an empty stub.
pub use driver::is_available;
