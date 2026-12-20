//! Apple9 compute kernels and Makepad draw shaders for Apple AGX2 (`G13`/`G14`) and Apple9 (`G16G`/`G17`) GPUs.
#![forbid(unsafe_code)]

pub mod apple9_lower;
pub mod encode;
pub mod binary;
mod compute_emit;
mod compute_lower;
mod compute_regalloc;
#[cfg(test)]
#[path = "../../../../../platform/shader/tests/ir_draw_bridge.rs"]
mod draw_bridge;
mod lower;
mod regalloc;
pub mod shader_cache;

pub use binary::{
    AgxArch, AgxDrawBinary, AgxStage, Blend, BlendEquation, BlendFactor, BlendOp, CFBinding, ColorTarget, DrawOptions,
    Export, Field, Texture, Uniform, UscPointer,
};
pub use encode::TileFormat;
pub use makepad_os_gpu_exec as gpu_exec;

pub use compute_lower::{compile_compute_ir, AgxIsaBackend, CompileError};
