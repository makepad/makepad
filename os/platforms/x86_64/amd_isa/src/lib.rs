//! Clean-room pure-Rust `makepad-shader` `ShaderIr` -> AMD GCN5 (`GFX9`), RDNA2 (`GFX10.3`),
//! and RDNA3 (`GFX11` / `GFX11.5`) shader compiler and `MKPAMD1` binary container.
//!
//! Zero external crates, zero nightly features, `#![forbid(unsafe_code)]`.

#![forbid(unsafe_code)]

pub mod binary;
pub mod emit;
pub mod isa;
pub mod lower;
pub mod regalloc;

pub use binary::{
    block, AmdComputeBinary, AmdComputeSlot, AmdComputeSlotKind, AmdDrawBinary, AmdField,
    AmdStageBinary, AmdTexture, AmdUniform, AmdVarying, BankCopy, MKPAMD_MAGIC, MKPAMD_VERSION,
};
pub use emit::{emit_stage, CompiledStage};
pub use isa::{
    decode_stream, disassemble, encode_inst, encode_stream, pack_waitcnt, unpack_waitcnt, AmdArch,
    DsOp, ExpTarget, GlobalOp, InlineF32, Inst, MimgOp, MubufOp, SmemOp, Sop1Op, Sop2Op, SopcOp,
    SopkOp, SoppOp, Src, VinterpOp, Vop1Op, Vop2Op, Vop3Op, VopcOp,
};
pub use lower::{
    collect_varyings, compile_compute, compile_draw, compile_draw_stage, has_vertex_pos,
    lower_compute, lower_draw_stage, AmdStage, CompiledAmdDraw, InterpMode, Label, MirAluOp, MirOp,
    MirProg, TexSampleKind, VReg,
};
pub use regalloc::{allocate_registers, RegAllocResult};
