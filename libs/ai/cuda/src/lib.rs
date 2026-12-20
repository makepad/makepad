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

pub mod accel_adapter;
pub use accel_adapter::CudaAccelBackend;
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
pub mod splash_llm_csa2;
pub mod splash_llm_fattn;
pub mod splash_llm_mmq;
pub mod splash_llm_moe;
pub mod splash_llm_nemochonk;
pub mod splash_llm_qwen4;
pub mod splash_llm_msa;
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

/// Native low-precision matrix paths requantize activations. Keep the
/// reference precision unless the caller explicitly opts in at startup.
pub fn native_mma_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MAKEPAD_CUDA_NATIVE_MMA").as_deref() == Ok("1"))
}

pub use driver::*;
// `launch` is an empty stub off linux/windows-with-kernels (e.g. this
// macOS build), so the glob has nothing to re-export there.
#[allow(unused_imports)]
pub use launch::*;
// Both modules export `is_available`. Prefer the driver probe (device
// count) at the crate root so `crate::is_available()` is unambiguous on
// linux/windows where launch.rs is not an empty stub.
pub use driver::is_available;

// Owned, byte-addressable storage for the PTX driver. The mapped address is
// valid only while the host allocation lives in its original primary context.
mod ptx_memory {
    use crate::{driver, ptx_driver::{PtxDevice, CUstream}};
    use std::{ptr::NonNull, sync::Arc};

    #[cfg(makepad_ai_cuda_kernels)]
    pub(super) fn properties(ordinal: i32) -> Result<(String, (u32, u32), u64), driver::CudaError> {
        let mut name = [0; 256];
        let (mut major, mut minor, mut total) = (0, 0, 0);
        // SAFETY: all non-null outputs refer to writable storage of the given size.
        driver::check(unsafe {
            crate::ptx_driver::device_info(ordinal, name.as_mut_ptr(), name.len() as i32,
                &mut major, &mut minor, &mut total, std::ptr::null_mut())
        })?;
        let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        Ok((String::from_utf8_lossy(&name[..len]).into_owned(), (major as u32, minor as u32), total as u64))
    }

    pub(super) struct Pinned {
        device: Arc<PtxDevice>,
        host: NonNull<u8>,
        bytes: usize,
    }

    impl Pinned {
        pub(super) fn new(device: Arc<PtxDevice>, bytes: usize) -> Result<Self, driver::CudaError> {
            assert!(bytes > 0 && bytes <= isize::MAX as usize);
            driver::set_device(device.ordinal)?;
            // SAFETY: the owner initializes the entire region and frees it once.
            let host = unsafe {
                let ptr = driver::host_alloc_mapped(bytes)?.cast::<u8>();
                ptr.as_ptr().write_bytes(0, bytes);
                ptr
            };
            Ok(Self { device, host, bytes })
        }

        pub(super) fn address(&self) -> Result<u64, driver::CudaError> {
            // SAFETY: host is the base of a live, mapped CUDA allocation.
            let ptr = unsafe { driver::host_get_device_pointer(self.host.cast())? };
            Ok(ptr.as_ptr() as u64)
        }
    }

    impl AsMut<[u8]> for Pinned {
        fn as_mut(&mut self) -> &mut [u8] {
            // SAFETY: initialized and uniquely borrowed, only exposed between submissions.
            unsafe { std::slice::from_raw_parts_mut(self.host.as_ptr(), self.bytes) }
        }
    }

    impl Drop for Pinned {
        fn drop(&mut self) {
            if self.device.make_current().is_ok() {
                // SAFETY: the original allocation is no longer in use by the device.
                let _ = unsafe { driver::free_host(self.host.cast()) };
            }
        }
    }

    pub(super) fn copy(dst: u64, src: u64, bytes: usize, stream: CUstream) -> Result<(), driver::CudaError> {
        // SAFETY: the worker validates non-overlapping device ranges and retains
        // both allocations through stream synchronization, including on failure.
        driver::check(unsafe { driver::cudaMemcpyAsync(dst as *mut _, src as *const _, bytes, 3, stream) })
    }
}
