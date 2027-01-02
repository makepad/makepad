//! Clean-room pure-Rust `makepad-shader` `ShaderIr` -> ARM Midgard (Mali-T860) 128-bit VLIW
//! shader compiler and `MKPMAL1` binary container.
//!
//! Zero external crates, zero nightly features, `#![forbid(unsafe_code)]`.

#![forbid(unsafe_code)]

pub mod binary;
pub mod clip_probes;
pub mod f16_probes;
pub mod isa;
pub mod lower;
mod opt;
pub mod pack;
pub mod shader_cache;

pub use binary::{
    block, BankCopy, MaliDrawBinary, MaliField, MaliStageBinary, MaliTexture, MaliUniform,
    MaliVarying, COMPILER_ABI_VERSION, MKPMAL_ARCH_T860, MKPMAL_MAGIC, MKPMAL_VERSION,
};
pub use isa::{
    decode_stream, f16_to_f32, f32_to_f16, AluBundle, AluOp, AluUnit, BranchCond, BranchExtended,
    BranchOp, Bundle, BundleTag, DestOverride, LdstBundle, LdstOp, LdstWord, OutMod, RegMode,
    SrcMod, Swizzle, TexBundle, TexOp, VaryInterp, VectorAlu, WriteMask,
};
pub use lower::{compile_draw, compile_stage, lower_stage, CompiledMidgardDraw, Stage};
pub use pack::{pack_program, Label, MirOp, MirPrecision, MirProg, PackedAttribute, PackedFormat, PackedStage, PhysLane, VReg};
