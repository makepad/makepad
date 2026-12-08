//! Clean-room pure-Rust `makepad-shader` `ShaderIr` -> Intel Gen12 / Xe-LP, Xe-HPG / Xe-LPG,
//! and Xe2-LPG / Xe2-HPG 128-bit EU/XVE shader compiler and `MKPINT1` binary container.
//!
//! Zero external crates, zero nightly features, `#![forbid(unsafe_code)]`.

#![forbid(unsafe_code)]

pub mod binary;
pub mod emit;
pub mod isa;
pub mod lower;
pub mod regalloc;

pub use binary::{
    block, BankCopy, IntelComputeBinary, IntelComputeSlot, IntelComputeSlotKind, IntelDrawBinary,
    IntelField, IntelStageBinary, IntelTexture, IntelUniform, IntelVarying, MKPINT_MAGIC,
    MKPINT_VERSION,
};
pub use emit::{emit_stage, CompiledStage};
pub use isa::{
    decode_inst, decode_stream, disassemble, encode_inst, encode_stream, Alu2Op, ArfReg, BranchOp,
    CondMod, ExecSize, Inst, IntelArch, MathFc, Operand, PredCtrl, Reg, RegType, Sfid, SrcMod,
    Swsb, SyncFc,
};
pub use lower::{
    collect_varyings, compile_compute, compile_draw, compile_draw_stage, has_vertex_pos,
    lower_compute, lower_draw_stage, CompiledIntelDraw, ComputeBuiltinKind, IntelStage, InterpMode,
    Label, MirAluOp, MirOp, MirProg, TexSampleKind, VReg,
};
pub use regalloc::{allocate_registers, RegAllocResult};
