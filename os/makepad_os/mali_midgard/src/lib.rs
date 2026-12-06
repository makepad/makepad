//! Clean-room pure-Rust `makepad-shader` `ShaderIr` -> ARM Midgard (Mali-T860) 128-bit VLIW
//! shader compiler and `MKPMAL1` binary container.
//!
//! Zero external crates, zero nightly features, `#![forbid(unsafe_code)]`.

#![forbid(unsafe_code)]

pub mod binary;
pub mod isa;
pub mod lower;
pub mod pack;

pub use binary::{
    block, BankCopy, MaliDrawBinary, MaliField, MaliStageBinary, MaliTexture, MaliUniform,
    MaliVarying, MKPMAL_ARCH_T860, MKPMAL_MAGIC, MKPMAL_VERSION,
};
pub use isa::{
    decode_stream, AluBundle, AluOp, AluUnit, BranchCond, BranchExtended, BranchOp, Bundle,
    BundleTag, LdstBundle, LdstOp, LdstWord, OutMod, SrcMod, Swizzle, TexBundle, TexOp,
    VaryInterp, VectorAlu, WriteMask,
};
pub use lower::{compile_draw, compile_stage, lower_stage, CompiledMidgardDraw, Stage};
pub use pack::{pack_program, Label, MirOp, MirProg, PackedStage, PhysLane, VReg};
