//! AMD GCN5 / RDNA2 / RDNA3 instruction emitter with automatic `S_WAITCNT` hazard insertion,
//! two-pass branch offset resolution, and exact `SPI_SHADER_PGM_RSRC1/RSRC2` computation.

use std::collections::BTreeMap;

use crate::isa::{
    dpp, encode_inst, pack_waitcnt, sreg, AmdArch, DsOp, ExpTarget, GlobalOp, Inst, MimgOp,
    MubufOp, SmemOp, Sop1Op, Sop2Op, SoppOp, Src, VinterpOp, Vop1Op, Vop2Op, Vop3Op, VopcOp,
};
use crate::lower::{AmdStage, ComputeBuiltinKind, InterpMode, MirAluOp, MirOp, MirProg, TexSampleKind};
use crate::regalloc::allocate_registers;

/// One compiled AMD shader stage ready to pack into `MKPAMD1` and upload to GPU memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledStage {
    pub arch: AmdArch,
    pub code_words: Vec<u32>,
    pub vgpr_count: u16,
    pub sgpr_count: u16,
    pub lds_blocks: u16,
    pub rsrc1: u32,
    pub rsrc2: u32,
    pub ps_input_ena: u32,
    pub ps_input_addr: u32,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    pub waitcnt_count: u32,
}

impl CompiledStage {
    pub fn code_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.code_words.len() * 4);
        for &w in &self.code_words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }
}

enum EmitItem {
    Inst(Inst),
    Label(u32),
    Branch { op: SoppOp, target_label: u32 },
}

/// ABI SGPR layout loaded from descriptor table pointer `s0..s1`.
mod abi_s {
    pub const DESC_PTR: u8 = 0; // s0..s1 (64-bit descriptor / param table pointer)
    pub const WG_ID_X: u8 = 2;  // compute: s2=tgid_x, s3=tgid_y, s4=tgid_z
    pub const WG_ID_Y: u8 = 3;
    pub const WG_ID_Z: u8 = 4;
    pub const UNIFORM_V: u8 = 4; // draw: s4..s7 uniform buffer V#
    pub const GEOM_V: u8 = 8;    // draw VS: s8..s11 geometry vertex buffer V#
    pub const INST_V: u8 = 12;   // draw VS: s12..s15 instance buffer V#
    pub const TEX_T: u8 = 16;    // draw PS: s16..s23 texture T#
    pub const SAMP_S: u8 = 24;   // draw PS: s24..s27 sampler S#
    pub const TMP0: u8 = 16;     // compute scratch s16..s19 (64-bit storage ptr / scalar param)
}

/// Emit `MirProg` into validated AMD machine code for `arch` and `stage`.
pub fn emit_stage(arch: AmdArch, stage: AmdStage, prog: &MirProg) -> Result<CompiledStage, String> {
    let ra = allocate_registers(prog, stage)?;
    let t0 = ra.scratch_vgpr;
    let t1 = t0 + 1;
    let t2 = t0 + 2;
    let mut items: Vec<EmitItem> = Vec::with_capacity(prog.ops.len() * 2 + 16);
    let mut waitcnt_count = 0u32;

    let push_wait = |items: &mut Vec<EmitItem>, wc: &mut u32, vm: u8, exp: u8, lgkm: u8| {
        items.push(EmitItem::Inst(Inst::Sopp {
            op: SoppOp::Waitcnt,
            simm16: pack_waitcnt(arch, vm, exp, lgkm),
        }));
        *wc += 1;
    };

    // --- Stage prologue: load descriptor V#/T#/S# from `s0..s1` and enable WQM if derivatives used ---
    match stage {
        AmdStage::Vertex => {
            let mut need_lgkm = false;
            if prog.uses_uniforms {
                items.push(EmitItem::Inst(Inst::Smem {
                    op: SmemOp::LoadDwordX4,
                    sdata: abi_s::UNIFORM_V,
                    sbase: abi_s::DESC_PTR,
                    offset: 0,
                }));
                need_lgkm = true;
            }
            if prog.uses_geometry {
                items.push(EmitItem::Inst(Inst::Smem {
                    op: SmemOp::LoadDwordX4,
                    sdata: abi_s::GEOM_V,
                    sbase: abi_s::DESC_PTR,
                    offset: 16,
                }));
                need_lgkm = true;
            }
            if prog.uses_instances {
                items.push(EmitItem::Inst(Inst::Smem {
                    op: SmemOp::LoadDwordX4,
                    sdata: abi_s::INST_V,
                    sbase: abi_s::DESC_PTR,
                    offset: 32,
                }));
                need_lgkm = true;
            }
            if need_lgkm {
                push_wait(&mut items, &mut waitcnt_count, 63, 7, 0);
            }
        }
        AmdStage::Fragment => {
            if prog.uses_derivatives {
                let wqm = if arch.wave_size() == 64 { Sop1Op::WqmB64 } else { Sop1Op::WqmB32 };
                items.push(EmitItem::Inst(Inst::Sop1 {
                    op: wqm,
                    sdst: sreg::EXEC_LO,
                    ssrc0: Src::ExecLo,
                }));
            }
            if prog.uses_uniforms {
                items.push(EmitItem::Inst(Inst::Smem {
                    op: SmemOp::LoadDwordX4,
                    sdata: abi_s::UNIFORM_V,
                    sbase: abi_s::DESC_PTR,
                    offset: 0,
                }));
                push_wait(&mut items, &mut waitcnt_count, 63, 7, 0);
            }
        }
        AmdStage::Compute => {}
    }

    // --- Emit body instructions ---
    for op in &prog.ops {
        match *op {
            MirOp::Const { dst, bits } => {
                items.push(EmitItem::Inst(Inst::Vop1 {
                    op: Vop1Op::MovB32,
                    vdst: ra.vgpr(dst),
                    src0: Src::const_bits(bits),
                }));
            }
            MirOp::Mov { dst, src } => {
                let d = ra.vgpr(dst);
                let s = ra.vgpr(src);
                if d != s {
                    items.push(EmitItem::Inst(Inst::Vop1 {
                        op: Vop1Op::MovB32,
                        vdst: d,
                        src0: Src::Vgpr(s),
                    }));
                }
            }
            MirOp::Unary { op, dst, src } => {
                let d = ra.vgpr(dst);
                let s = ra.vgpr(src);
                match op {
                    MirAluOp::Fabs => {
                        items.push(EmitItem::Inst(Inst::Vop3 {
                            op: Vop3Op::MovB32,
                            vdst: d,
                            src0: Src::Vgpr(s),
                            src1: Src::InlineInt(0),
                            src2: Src::InlineInt(0),
                            abs: 1,
                            neg: 0,
                            clamp: false,
                        }));
                    }
                    MirAluOp::Fneg => {
                        items.push(EmitItem::Inst(Inst::Vop3 {
                            op: Vop3Op::MovB32,
                            vdst: d,
                            src0: Src::Vgpr(s),
                            src1: Src::InlineInt(0),
                            src2: Src::InlineInt(0),
                            abs: 0,
                            neg: 1,
                            clamp: false,
                        }));
                    }
                    _ => {
                        let vop1 = match op {
                            MirAluOp::Fmov => Vop1Op::MovB32,
                            MirAluOp::Ffloor => Vop1Op::FloorF32,
                            MirAluOp::Fceil => Vop1Op::CeilF32,
                            MirAluOp::Fround => Vop1Op::RndneF32,
                            MirAluOp::Ftrunc => Vop1Op::TruncF32,
                            MirAluOp::Ffract => Vop1Op::FractF32,
                            MirAluOp::Frcp => Vop1Op::RcpF32,
                            MirAluOp::Frsqrt => Vop1Op::RsqF32,
                            MirAluOp::Fsqrt => Vop1Op::SqrtF32,
                            MirAluOp::Fexp2 => Vop1Op::ExpF32,
                            MirAluOp::Flog2 => Vop1Op::LogF32,
                            MirAluOp::FsinTurns => Vop1Op::SinF32,
                            MirAluOp::FcosTurns => Vop1Op::CosF32,
                            MirAluOp::F2i => Vop1Op::CvtI32F32,
                            MirAluOp::F2u => Vop1Op::CvtU32F32,
                            MirAluOp::I2f => Vop1Op::CvtF32I32,
                            MirAluOp::U2f => Vop1Op::CvtF32U32,
                            MirAluOp::F16ToF32 => Vop1Op::CvtF32F16,
                            MirAluOp::F32ToF16 => Vop1Op::CvtF16F32,
                            MirAluOp::Inot => Vop1Op::NotB32,
                            _ => return Err(format!("non-unary op {op:?} in Unary")),
                        };
                        items.push(EmitItem::Inst(Inst::Vop1 { op: vop1, vdst: d, src0: Src::Vgpr(s) }));
                    }
                }
            }
            MirOp::Binary { op, dst, a, b } => {
                let d = ra.vgpr(dst);
                let va = ra.vgpr(a);
                let vb = ra.vgpr(b);
                match op {
                    MirAluOp::Imul => {
                        items.push(EmitItem::Inst(Inst::Vop3 {
                            op: Vop3Op::MulLoU32,
                            vdst: d,
                            src0: Src::Vgpr(va),
                            src1: Src::Vgpr(vb),
                            src2: Src::InlineInt(0),
                            abs: 0,
                            neg: 0,
                            clamp: false,
                        }));
                    }
                    // Shift ops on AMD are REV (src0 = shift amount, vsrc1 = value).
                    MirAluOp::Ishl => {
                        items.push(EmitItem::Inst(Inst::Vop2 {
                            op: Vop2Op::LshlrevB32,
                            vdst: d,
                            src0: Src::Vgpr(vb),
                            vsrc1: va,
                        }));
                    }
                    MirAluOp::Ushr => {
                        items.push(EmitItem::Inst(Inst::Vop2 {
                            op: Vop2Op::LshrrevB32,
                            vdst: d,
                            src0: Src::Vgpr(vb),
                            vsrc1: va,
                        }));
                    }
                    MirAluOp::Ishr => {
                        items.push(EmitItem::Inst(Inst::Vop2 {
                            op: Vop2Op::AshrrevI32,
                            vdst: d,
                            src0: Src::Vgpr(vb),
                            vsrc1: va,
                        }));
                    }
                    MirAluOp::Feq | MirAluOp::Fne | MirAluOp::Flt | MirAluOp::Fle
                    | MirAluOp::Ieq | MirAluOp::Ine | MirAluOp::Ilt | MirAluOp::Ile
                    | MirAluOp::Ult | MirAluOp::Ule => {
                        let cmp = match op {
                            MirAluOp::Feq => VopcOp::CmpEqF32,
                            MirAluOp::Fne => VopcOp::CmpNeqF32,
                            MirAluOp::Flt => VopcOp::CmpLtF32,
                            MirAluOp::Fle => VopcOp::CmpLeF32,
                            MirAluOp::Ieq => VopcOp::CmpEqI32,
                            MirAluOp::Ine => VopcOp::CmpNeI32,
                            MirAluOp::Ilt => VopcOp::CmpLtI32,
                            MirAluOp::Ile => VopcOp::CmpLeI32,
                            MirAluOp::Ult => VopcOp::CmpLtU32,
                            MirAluOp::Ule => VopcOp::CmpLeU32,
                            _ => unreachable!(),
                        };
                        // V_CMP writes VCC; materialize 0xFFFF_FFFF / 0 into `d` via `V_CNDMASK_B32`.
                        items.push(EmitItem::Inst(Inst::Vopc { op: cmp, src0: Src::Vgpr(va), vsrc1: vb }));
                        items.push(EmitItem::Inst(Inst::Vop1 {
                            op: Vop1Op::MovB32,
                            vdst: t0,
                            src0: Src::InlineInt(-1),
                        }));
                        items.push(EmitItem::Inst(Inst::Vop2 {
                            op: Vop2Op::CndmaskB32,
                            vdst: d,
                            src0: Src::InlineInt(0),
                            vsrc1: t0,
                        }));
                    }
                    _ => {
                        let vop2 = match op {
                            MirAluOp::Fadd => Vop2Op::AddF32,
                            MirAluOp::Fsub => Vop2Op::SubF32,
                            MirAluOp::Fmul => Vop2Op::MulF32,
                            MirAluOp::Fmin => Vop2Op::MinF32,
                            MirAluOp::Fmax => Vop2Op::MaxF32,
                            MirAluOp::Iadd => Vop2Op::AddU32,
                            MirAluOp::Isub => Vop2Op::SubU32,
                            MirAluOp::Imin => Vop2Op::MinI32,
                            MirAluOp::Imax => Vop2Op::MaxI32,
                            MirAluOp::Umin => Vop2Op::MinU32,
                            MirAluOp::Umax => Vop2Op::MaxU32,
                            MirAluOp::Iand => Vop2Op::AndB32,
                            MirAluOp::Ior => Vop2Op::OrB32,
                            MirAluOp::Ixor => Vop2Op::XorB32,
                            _ => return Err(format!("non-binary op {op:?} in Binary")),
                        };
                        items.push(EmitItem::Inst(Inst::Vop2 {
                            op: vop2,
                            vdst: d,
                            src0: Src::Vgpr(va),
                            vsrc1: vb,
                        }));
                    }
                }
            }
            MirOp::Fma { dst, a, b, c } => {
                items.push(EmitItem::Inst(Inst::Vop3 {
                    op: Vop3Op::FmaF32,
                    vdst: ra.vgpr(dst),
                    src0: Src::Vgpr(ra.vgpr(a)),
                    src1: Src::Vgpr(ra.vgpr(b)),
                    src2: Src::Vgpr(ra.vgpr(c)),
                    abs: 0,
                    neg: 0,
                    clamp: false,
                }));
            }
            MirOp::Select { dst, cond, a, b } => {
                // VCC = (cond != 0); dst = VCC ? a : b (V_CNDMASK selects vsrc1 when VCC==1, src0 when VCC==0).
                items.push(EmitItem::Inst(Inst::Vopc {
                    op: VopcOp::CmpNeU32,
                    src0: Src::InlineInt(0),
                    vsrc1: ra.vgpr(cond),
                }));
                items.push(EmitItem::Inst(Inst::Vop2 {
                    op: Vop2Op::CndmaskB32,
                    vdst: ra.vgpr(dst),
                    src0: Src::Vgpr(ra.vgpr(b)),
                    vsrc1: ra.vgpr(a),
                }));
            }
            MirOp::LoadUniform { dst, byte_offset } => {
                let d = ra.vgpr(dst);
                if byte_offset < 4096 {
                    items.push(EmitItem::Inst(Inst::Mubuf {
                        op: MubufOp::BufferLoadDword,
                        vdata: d,
                        vaddr: 0,
                        srsrc: abi_s::UNIFORM_V,
                        soffset: 128, // inline 0
                        offset: byte_offset as u16,
                        idxen: false,
                        offen: false,
                        glc: false,
                    }));
                } else {
                    items.push(EmitItem::Inst(Inst::Vop1 {
                        op: Vop1Op::MovB32,
                        vdst: t0,
                        src0: Src::const_bits(byte_offset),
                    }));
                    items.push(EmitItem::Inst(Inst::Mubuf {
                        op: MubufOp::BufferLoadDword,
                        vdata: d,
                        vaddr: t0,
                        srsrc: abi_s::UNIFORM_V,
                        soffset: 128,
                        offset: 0,
                        idxen: false,
                        offen: true,
                        glc: false,
                    }));
                }
                push_wait(&mut items, &mut waitcnt_count, 0, 7, 63);
            }
            MirOp::LoadParam { dst, byte_offset } => {
                items.push(EmitItem::Inst(Inst::Smem {
                    op: SmemOp::LoadDword,
                    sdata: abi_s::TMP0,
                    sbase: abi_s::DESC_PTR,
                    offset: byte_offset,
                }));
                push_wait(&mut items, &mut waitcnt_count, 63, 7, 0);
                items.push(EmitItem::Inst(Inst::Vop1 {
                    op: Vop1Op::MovB32,
                    vdst: ra.vgpr(dst),
                    src0: Src::Sgpr(abi_s::TMP0),
                }));
            }
            MirOp::LoadVertexId { dst } => {
                items.push(EmitItem::Inst(Inst::Vop1 {
                    op: Vop1Op::MovB32,
                    vdst: ra.vgpr(dst),
                    src0: Src::Vgpr(0),
                }));
            }
            MirOp::LoadInstanceId { dst } => {
                items.push(EmitItem::Inst(Inst::Vop1 {
                    op: Vop1Op::MovB32,
                    vdst: ra.vgpr(dst),
                    src0: Src::Vgpr(1),
                }));
            }
            MirOp::LoadAttrVec4 { dsts, is_instance, word_offset, .. } => {
                let srsrc = if is_instance { abi_s::INST_V } else { abi_s::GEOM_V };
                let idx_v = if is_instance { 1u8 } else { 0u8 };
                let base_off = word_offset * 4;
                items.push(EmitItem::Inst(Inst::Mubuf {
                    op: MubufOp::BufferLoadDwordX4,
                    vdata: t0,
                    vaddr: idx_v,
                    srsrc,
                    soffset: 128,
                    offset: base_off,
                    idxen: true,
                    offen: false,
                    glc: false,
                }));
                push_wait(&mut items, &mut waitcnt_count, 0, 7, 63);
                for (lane, d) in dsts.into_iter().enumerate() {
                    if let Some(vr) = d {
                        items.push(EmitItem::Inst(Inst::Vop1 {
                            op: Vop1Op::MovB32,
                            vdst: ra.vgpr(vr),
                            src0: Src::Vgpr(t0 + lane as u8),
                        }));
                    }
                }
            }
            MirOp::LoadFragCoord { dsts } => {
                for (lane, d) in dsts.into_iter().enumerate() {
                    if let Some(vr) = d {
                        items.push(EmitItem::Inst(Inst::Vop1 {
                            op: Vop1Op::MovB32,
                            vdst: ra.vgpr(vr),
                            src0: Src::Vgpr(2 + lane as u8),
                        }));
                    }
                }
            }
            MirOp::InterpVarying { dst, param_idx, chan, mode } => {
                let d = ra.vgpr(dst);
                match mode {
                    InterpMode::Flat => {
                        items.push(EmitItem::Inst(Inst::Vinterp {
                            op: VinterpOp::MovF32,
                            vdst: d,
                            vsrc: 0,
                            attr: param_idx,
                            attr_chan: chan,
                            vsrc2: 0,
                        }));
                    }
                    InterpMode::Perspective | InterpMode::ScreenLinear => {
                        items.push(EmitItem::Inst(Inst::Vinterp {
                            op: VinterpOp::P1F32,
                            vdst: d,
                            vsrc: 0, // barycentric i
                            attr: param_idx,
                            attr_chan: chan,
                            vsrc2: 0,
                        }));
                        items.push(EmitItem::Inst(Inst::Vinterp {
                            op: VinterpOp::P2F32,
                            vdst: d,
                            vsrc: 1, // barycentric j
                            attr: param_idx,
                            attr_chan: chan,
                            vsrc2: d,
                        }));
                    }
                }
            }
            MirOp::TexSample { kind, tex_slot, samp_slot, coord_x, coord_y, extra, dsts } => {
                // Load T# (8 dwords) and S# (4 dwords) from descriptor table `s0..s1`.
                let t_off = 64 + u32::from(tex_slot) * 32;
                let s_off = 320 + u32::from(samp_slot) * 16;
                items.push(EmitItem::Inst(Inst::Smem {
                    op: SmemOp::LoadDwordX8,
                    sdata: abi_s::TEX_T,
                    sbase: abi_s::DESC_PTR,
                    offset: t_off,
                }));
                items.push(EmitItem::Inst(Inst::Smem {
                    op: SmemOp::LoadDwordX4,
                    sdata: abi_s::SAMP_S,
                    sbase: abi_s::DESC_PTR,
                    offset: s_off,
                }));
                push_wait(&mut items, &mut waitcnt_count, 63, 7, 0);

                // Stage UV (+ optional LOD/ref) into contiguous scratch VGPRs `T0..T2`.
                items.push(EmitItem::Inst(Inst::Vop1 {
                    op: Vop1Op::MovB32,
                    vdst: t0,
                    src0: Src::Vgpr(ra.vgpr(coord_x)),
                }));
                items.push(EmitItem::Inst(Inst::Vop1 {
                    op: Vop1Op::MovB32,
                    vdst: t1,
                    src0: Src::Vgpr(ra.vgpr(coord_y)),
                }));
                if let Some(ex) = extra {
                    items.push(EmitItem::Inst(Inst::Vop1 {
                        op: Vop1Op::MovB32,
                        vdst: t2,
                        src0: Src::Vgpr(ra.vgpr(ex)),
                    }));
                }

                let mimg_op = match kind {
                    TexSampleKind::Implicit => MimgOp::ImageSample,
                    TexSampleKind::Lod => MimgOp::ImageSampleL,
                    TexSampleKind::Grad => MimgOp::ImageSampleD,
                    TexSampleKind::Shadow => MimgOp::ImageSampleCLz,
                };
                items.push(EmitItem::Inst(Inst::Mimg {
                    op: mimg_op,
                    vdata: t0,
                    vaddr: t0,
                    srsrc: abi_s::TEX_T,
                    ssamp: abi_s::SAMP_S,
                    dmask: 0xF,
                }));
                push_wait(&mut items, &mut waitcnt_count, 0, 7, 63);
                for (lane, d) in dsts.into_iter().enumerate() {
                    if let Some(vr) = d {
                        items.push(EmitItem::Inst(Inst::Vop1 {
                            op: Vop1Op::MovB32,
                            vdst: ra.vgpr(vr),
                            src0: Src::Vgpr(t0 + lane as u8),
                        }));
                    }
                }
            }
            MirOp::Deriv { dy, dst, src } => {
                // DPP16 quad-permute neighbor read followed by `V_SUB_F32(neighbor, self)`.
                let quad_ctrl = if dy { dpp::QUAD_PERM_DFDY } else { dpp::QUAD_PERM_DFDX };
                let s = ra.vgpr(src);
                items.push(EmitItem::Inst(Inst::Vop1 {
                    op: Vop1Op::MovB32,
                    vdst: t0,
                    src0: Src::Dpp16(s, quad_ctrl),
                }));
                items.push(EmitItem::Inst(Inst::Vop2 {
                    op: Vop2Op::SubF32,
                    vdst: ra.vgpr(dst),
                    src0: Src::Vgpr(t0),
                    vsrc1: s,
                }));
            }
            MirOp::ExportPos { xyzw } => {
                let mut vsrc = [0u8; 4];
                let mut en = 0u8;
                for (lane, r) in xyzw.into_iter().enumerate() {
                    if let Some(vr) = r {
                        vsrc[lane] = ra.vgpr(vr);
                        en |= 1 << lane;
                    }
                }
                let done = prog.varying_count == 0;
                items.push(EmitItem::Inst(Inst::Exp {
                    target: ExpTarget::Pos(0),
                    en,
                    vsrc,
                    done,
                    vm: false,
                    compr: false,
                }));
            }
            MirOp::ExportParam { param_idx, xyzw } => {
                let mut vsrc = [0u8; 4];
                let mut en = 0u8;
                for (lane, r) in xyzw.into_iter().enumerate() {
                    if let Some(vr) = r {
                        vsrc[lane] = ra.vgpr(vr);
                        en |= 1 << lane;
                    }
                }
                let done = param_idx + 1 >= prog.varying_count;
                items.push(EmitItem::Inst(Inst::Exp {
                    target: ExpTarget::Param(param_idx),
                    en,
                    vsrc,
                    done,
                    vm: false,
                    compr: false,
                }));
            }
            MirOp::ExportMrt { target, rgba } => {
                let mut vsrc = [0u8; 4];
                let mut en = 0u8;
                for (lane, r) in rgba.into_iter().enumerate() {
                    if let Some(vr) = r {
                        vsrc[lane] = ra.vgpr(vr);
                        en |= 1 << lane;
                    }
                }
                items.push(EmitItem::Inst(Inst::Exp {
                    target: ExpTarget::Mrt(target),
                    en,
                    vsrc,
                    done: true,
                    vm: true,
                    compr: false,
                }));
                push_wait(&mut items, &mut waitcnt_count, 63, 0, 63);
            }
            MirOp::Discard => {
                // Clear current active lanes from EXEC (`s_andn2_b32/64 exec, exec, exec` or `s_mov exec, 0`).
                let op = if arch.wave_size() == 64 { Sop2Op::AndN2B64 } else { Sop2Op::AndN2B32 };
                items.push(EmitItem::Inst(Inst::Sop2 {
                    op,
                    sdst: sreg::EXEC_LO,
                    ssrc0: Src::ExecLo,
                    ssrc1: Src::ExecLo,
                }));
            }
            MirOp::Label(lbl) => items.push(EmitItem::Label(lbl.0)),
            MirOp::Jump(lbl) => items.push(EmitItem::Branch { op: SoppOp::Branch, target_label: lbl.0 }),
            MirOp::BranchIfZero { cond, target } => {
                items.push(EmitItem::Inst(Inst::Vopc {
                    op: VopcOp::CmpNeU32,
                    src0: Src::InlineInt(0),
                    vsrc1: ra.vgpr(cond),
                }));
                items.push(EmitItem::Branch { op: SoppOp::CbranchVccz, target_label: target.0 });
            }
            MirOp::BranchIfNonZero { cond, target } => {
                items.push(EmitItem::Inst(Inst::Vopc {
                    op: VopcOp::CmpNeU32,
                    src0: Src::InlineInt(0),
                    vsrc1: ra.vgpr(cond),
                }));
                items.push(EmitItem::Branch { op: SoppOp::CbranchVccnz, target_label: target.0 });
            }
            MirOp::LoadComputeBuiltin { dst, kind } => {
                let d = ra.vgpr(dst);
                match kind {
                    ComputeBuiltinKind::LocalIdX => {
                        items.push(EmitItem::Inst(Inst::Vop1 { op: Vop1Op::MovB32, vdst: d, src0: Src::Vgpr(0) }));
                    }
                    ComputeBuiltinKind::LocalIdY => {
                        items.push(EmitItem::Inst(Inst::Vop1 { op: Vop1Op::MovB32, vdst: d, src0: Src::Vgpr(1) }));
                    }
                    ComputeBuiltinKind::LocalIdZ => {
                        items.push(EmitItem::Inst(Inst::Vop1 { op: Vop1Op::MovB32, vdst: d, src0: Src::Vgpr(2) }));
                    }
                    ComputeBuiltinKind::GroupIdX => {
                        items.push(EmitItem::Inst(Inst::Vop1 { op: Vop1Op::MovB32, vdst: d, src0: Src::Sgpr(abi_s::WG_ID_X) }));
                    }
                    ComputeBuiltinKind::GroupIdY => {
                        items.push(EmitItem::Inst(Inst::Vop1 { op: Vop1Op::MovB32, vdst: d, src0: Src::Sgpr(abi_s::WG_ID_Y) }));
                    }
                    ComputeBuiltinKind::GroupIdZ => {
                        items.push(EmitItem::Inst(Inst::Vop1 { op: Vop1Op::MovB32, vdst: d, src0: Src::Sgpr(abi_s::WG_ID_Z) }));
                    }
                    ComputeBuiltinKind::GlobalIdX | ComputeBuiltinKind::GlobalIdY | ComputeBuiltinKind::GlobalIdZ => {
                        let (sg, lv, wg_sz) = match kind {
                            ComputeBuiltinKind::GlobalIdX => (abi_s::WG_ID_X, 0u8, prog.workgroup[0].max(1)),
                            ComputeBuiltinKind::GlobalIdY => (abi_s::WG_ID_Y, 1u8, prog.workgroup[1].max(1)),
                            _ => (abi_s::WG_ID_Z, 2u8, prog.workgroup[2].max(1)),
                        };
                        items.push(EmitItem::Inst(Inst::Vop3 {
                            op: Vop3Op::MulLoU32,
                            vdst: t0,
                            src0: Src::Sgpr(sg),
                            src1: Src::const_bits(wg_sz),
                            src2: Src::InlineInt(0),
                            abs: 0,
                            neg: 0,
                            clamp: false,
                        }));
                        items.push(EmitItem::Inst(Inst::Vop2 {
                            op: Vop2Op::AddU32,
                            vdst: d,
                            src0: Src::Vgpr(t0),
                            vsrc1: lv,
                        }));
                    }
                    ComputeBuiltinKind::GroupCountX | ComputeBuiltinKind::GroupCountY | ComputeBuiltinKind::GroupCountZ => {
                        items.push(EmitItem::Inst(Inst::Vop1 {
                            op: Vop1Op::MovB32,
                            vdst: d,
                            src0: Src::InlineInt(1),
                        }));
                    }
                }
            }
            MirOp::GlobalLoad { dst, param_ptr_offset, elem_idx, stride_bytes, field_byte_off } => {
                // Load 64-bit buffer device address into s16..s17 (`TMP0`).
                items.push(EmitItem::Inst(Inst::Smem {
                    op: SmemOp::LoadDwordX2,
                    sdata: abi_s::TMP0,
                    sbase: abi_s::DESC_PTR,
                    offset: param_ptr_offset,
                }));
                push_wait(&mut items, &mut waitcnt_count, 63, 7, 0);
                // Byte offset = elem_idx * stride_bytes + field_byte_off.
                items.push(EmitItem::Inst(Inst::Vop3 {
                    op: Vop3Op::MulLoU32,
                    vdst: t0,
                    src0: Src::Vgpr(ra.vgpr(elem_idx)),
                    src1: Src::const_bits(stride_bytes),
                    src2: Src::InlineInt(0),
                    abs: 0,
                    neg: 0,
                    clamp: false,
                }));
                items.push(EmitItem::Inst(Inst::Global {
                    op: GlobalOp::LoadDword,
                    vdst_or_data: ra.vgpr(dst),
                    vaddr: t0,
                    saddr: abi_s::TMP0,
                    offset: field_byte_off as i16,
                }));
                push_wait(&mut items, &mut waitcnt_count, 0, 7, 63);
            }
            MirOp::GlobalStore { param_ptr_offset, elem_idx, stride_bytes, field_byte_off, val } => {
                items.push(EmitItem::Inst(Inst::Smem {
                    op: SmemOp::LoadDwordX2,
                    sdata: abi_s::TMP0,
                    sbase: abi_s::DESC_PTR,
                    offset: param_ptr_offset,
                }));
                push_wait(&mut items, &mut waitcnt_count, 63, 7, 0);
                items.push(EmitItem::Inst(Inst::Vop3 {
                    op: Vop3Op::MulLoU32,
                    vdst: t0,
                    src0: Src::Vgpr(ra.vgpr(elem_idx)),
                    src1: Src::const_bits(stride_bytes),
                    src2: Src::InlineInt(0),
                    abs: 0,
                    neg: 0,
                    clamp: false,
                }));
                items.push(EmitItem::Inst(Inst::Global {
                    op: GlobalOp::StoreDword,
                    vdst_or_data: ra.vgpr(val),
                    vaddr: t0,
                    saddr: abi_s::TMP0,
                    offset: field_byte_off as i16,
                }));
            }
            MirOp::LdsLoad { dst, byte_idx } => {
                items.push(EmitItem::Inst(Inst::Ds {
                    op: DsOp::ReadB32,
                    vdst: ra.vgpr(dst),
                    vaddr: ra.vgpr(byte_idx),
                    vdata0: 0,
                    offset: 0,
                }));
                push_wait(&mut items, &mut waitcnt_count, 63, 7, 0);
            }
            MirOp::LdsStore { byte_idx, val } => {
                items.push(EmitItem::Inst(Inst::Ds {
                    op: DsOp::WriteB32,
                    vdst: 0,
                    vaddr: ra.vgpr(byte_idx),
                    vdata0: ra.vgpr(val),
                    offset: 0,
                }));
            }
            MirOp::Barrier => {
                push_wait(&mut items, &mut waitcnt_count, 0, 7, 0);
                items.push(EmitItem::Inst(Inst::Sopp { op: SoppOp::Barrier, simm16: 0 }));
            }
        }
    }

    // Final `S_ENDPGM` terminator.
    items.push(EmitItem::Inst(Inst::Sopp { op: SoppOp::Endpgm, simm16: 0 }));

    // --- Two-pass layout and branch offset resolution ---
    let mut label_dw: BTreeMap<u32, usize> = BTreeMap::new();
    let mut cur_dw = 0usize;
    let mut scratch = Vec::with_capacity(4);
    for it in &items {
        match it {
            EmitItem::Label(id) => {
                label_dw.insert(*id, cur_dw);
            }
            EmitItem::Inst(inst) => {
                scratch.clear();
                encode_inst(arch, inst, &mut scratch);
                cur_dw += scratch.len();
            }
            EmitItem::Branch { .. } => {
                cur_dw += 1; // SOPP branch is always 1 dword
            }
        }
    }

    let mut code_words = Vec::with_capacity(cur_dw);
    for it in &items {
        match *it {
            EmitItem::Label(_) => {}
            EmitItem::Inst(inst) => encode_inst(arch, &inst, &mut code_words),
            EmitItem::Branch { op, target_label } => {
                let target_dw = *label_dw
                    .get(&target_label)
                    .ok_or_else(|| format!("unresolved branch label {target_label}"))?;
                let next_pc = code_words.len() + 1;
                let rel = (target_dw as isize) - (next_pc as isize);
                let simm16 = i16::try_from(rel)
                    .map_err(|_| format!("branch offset {rel} exceeds i16 range"))?;
                encode_inst(arch, &Inst::Sopp { op, simm16 }, &mut code_words);
            }
        }
    }

    // Compute exact hardware register resource words.
    let lds_blocks = prog.lds_bytes.div_ceil(512) as u16;
    let rsrc1 = arch.compute_rsrc1(ra.vgpr_count, ra.sgpr_count);
    let rsrc2 = arch.compute_rsrc2(2, lds_blocks, stage == AmdStage::Compute);
    let (ps_input_ena, ps_input_addr) = if stage == AmdStage::Fragment {
        // Bit 1: PERSP_CENTER_ENA; bits 8..11: POS_X/Y/Z/W_FLOAT_ENA if fragcoord read.
        let mut ena = 1u32 << 1;
        if prog.reads_fragcoord {
            ena |= 0xF << 8;
        }
        (ena, ena)
    } else {
        (0, 0)
    };

    Ok(CompiledStage {
        arch,
        code_words,
        vgpr_count: ra.vgpr_count,
        sgpr_count: ra.sgpr_count,
        lds_blocks,
        rsrc1,
        rsrc2,
        ps_input_ena,
        ps_input_addr,
        uses_discard: prog.uses_discard,
        reads_fragcoord: prog.reads_fragcoord,
        waitcnt_count,
    })
}
