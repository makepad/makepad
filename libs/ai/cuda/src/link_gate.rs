//! The link gate: how this crate keeps its CUDA entry points out of a build
//! that has no CUDA, and out of every link.
//!
//! `makepad-ai-cuda` is an unconditional dependency of every AI family crate
//! (`ai-common`, `ai-llm`, `ai-metal`, `voice`, and through them `ai-stems`),
//! and therefore of standalone apps — the VJ — that must build and run on
//! machines that have no CUDA at all. `build.rs` is the single authority on
//! whether this build has CUDA (the `cuda` feature, on Linux or Windows,
//! without `MAKEPAD_GGML_NO_CUDA`); it emits
//! `cargo:rustc-cfg=makepad_ai_cuda_kernels` only then.
//!
//! No build links a CUDA library: the driver, cuBLAS and cuDNN are loaded at
//! run time (`dynlib.rs`), so there is no CUDA extern block here and nothing
//! for a linker to miss. What the gate decides is what an entry point does. The
//! CUDA runtime entry points over the Driver API (`driver_rt.rs`) and the
//! cuBLAS ones over the loaded libraries (`cublas_rt.rs`) are written through
//! [`cuda_rt!`], which emits either the function as written, or a
//! same-signature Rust function that fails closed and loads nothing. The
//! public API, the wrapper types and every call site are identical in both
//! modes. Runtime behaviour in stub mode is an error return, which the
//! existing `CudaError` paths already handle: no device is found, so callers
//! fall through to Metal or the CPU.

/// The value a stubbed entry point returns when this build has no CUDA.
///
/// Implemented only for the return types that actually appear in this
/// crate's entry points, deliberately: a blanket pointer impl would
/// silently hand a null to some future string getter.
#[cfg(not(makepad_ai_cuda_kernels))]
pub(crate) trait NoCudaValue {
    fn no_cuda_value() -> Self;
}

/// `cudaError_t` and `cublasStatus_t` are both `c_int`, so they share this
/// impl. 100 is `cudaErrorNoDevice`, which is the literal truth here and is
/// non-zero — i.e. an error — for the cuBLAS checks as well.
#[cfg(not(makepad_ai_cuda_kernels))]
impl NoCudaValue for std::ffi::c_int {
    fn no_cuda_value() -> Self {
        100
    }
}

/// `cudaGetErrorString`. Callers null-check, but a real message beats a
/// null: `CudaError::message()` then says why there is no CUDA rather than
/// printing a bare code.
#[cfg(not(makepad_ai_cuda_kernels))]
impl NoCudaValue for *const std::ffi::c_char {
    fn no_cuda_value() -> Self {
        c"CUDA unavailable: makepad-ai-cuda was built without kernels".as_ptr()
    }
}

/// Define CUDA entry points written in Rust (`driver_rt.rs` over the Driver
/// API, `cublas_rt.rs` over the loaded cuBLAS): the function as written in a
/// build with CUDA, and in a build without, a stub of the same signature that
/// returns [`NoCudaValue::no_cuda_value`]. Every function has an explicit
/// return type: there is no useful stub for a `void` CUDA call.
macro_rules! cuda_rt {
    ($(
        $(#[$attr:meta])*
        pub unsafe fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty $body:block
    )*) => {
        $(
            $(#[$attr])*
            #[cfg(makepad_ai_cuda_kernels)]
            #[allow(non_snake_case, clippy::missing_safety_doc)]
            pub unsafe fn $name($($arg: $ty),*) -> $ret $body

            $(#[$attr])*
            #[cfg(not(makepad_ai_cuda_kernels))]
            #[allow(non_snake_case, unused_variables, clippy::missing_safety_doc)]
            #[inline]
            pub unsafe fn $name($($arg: $ty),*) -> $ret {
                <$ret as $crate::link_gate::NoCudaValue>::no_cuda_value()
            }
        )*
    };
}
