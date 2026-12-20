use makepad_ai_llm::gpu_exec::{cuda_ptx::CudaPtxDriver, GpuResult};

/// Compile Splash on the selected CUDA device using its reported PTX target.
pub fn open_ptx(ordinal: i32) -> GpuResult<CudaPtxDriver> {
    CudaPtxDriver::new(ordinal, |module| module.layout.slots.iter().map(super::slot_type).collect())
}

/// Compile native SM120 SASS and load its CUBIN on a CUDA stream.
#[cfg(target_os = "linux")]
pub fn open_cubin(ordinal: i32) -> GpuResult<
    makepad_ai_llm::gpu_exec::sass_cubin::SassCubinDriver<CudaPtxDriver, super::CubinCompiler>
> {
    super::cubin_driver(open_ptx(ordinal)?)
}
