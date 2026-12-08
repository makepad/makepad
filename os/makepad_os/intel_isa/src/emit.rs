//! Two-pass Intel Gen12 / Xe-HPG / Xe2 EU/XVE machine-code emitter with automatic SWSB
//! (`@dist` reg-dist + `$sbid` / `sync.allrd`) hazard scheduling and branch offset patching.

use std::collections::BTreeMap;

use crate::isa::{
    decode_stream, encode_stream, Alu2Op, ArfReg, BranchOp, CondMod, ExecSize, Inst, IntelArch,
    MathFc, Operand, PredCtrl, Reg, RegType, Sfid, SrcMod, Swsb, SyncFc,
};
use crate::lower::{ComputeBuiltinKind, IntelStage, Label, MirAluOp, MirOp, MirProg, TexSampleKind};
use crate::regalloc::allocate_registers;

/// Compiled Intel EU/XVE shader stage ready to pack into `MKPINT1` and bind in `3DSTATE_VS/PS`
/// or `COMPUTE_WALKER`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledStage {
    pub arch: IntelArch,
    pub stage: IntelStage,
    pub simd_width: u8,
    pub grf_count: u16,
    pub dispatch_grf_start: u8,
    pub slm_bytes: u32,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    pub words: Vec<u32>,
}

impl CompiledStage {
    pub fn code_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.words.len() * 4);
        for &w in &self.words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }
}

enum SymItem {
    Label(Label),
    Inst(Inst),
    Branch {
        op: BranchOp,
        pred: PredCtrl,
        pred_inv: bool,
        no_mask: bool,
        target: Label,
        swsb: Swsb,
    },
}

struct Emitter {
    arch: IntelArch,
    exec: ExecSize,
    items: Vec<SymItem>,
    /// Ring of recently written GRFs by in-order ALU instructions (index 0 = most recent).
    recent_alu: [Option<u8>; 7],
    /// Pending out-of-order SBID producing each GRF (if any).
    pending_sbid: BTreeMap<u8, u8>,
}

impl Emitter {
    fn new(arch: IntelArch) -> Self {
        Self {
            arch,
            exec: arch.default_exec_size(),
            items: Vec::new(),
            recent_alu: [None; 7],
            pending_sbid: BTreeMap::new(),
        }
    }

    fn compute_swsb(&mut self, reads: &[u8]) -> Swsb {
        let mut min_dist: Option<u8> = None;
        let mut wait_sbid: Option<u8> = None;
        for &r in reads {
            if let Some(&sbid) = self.pending_sbid.get(&r) {
                wait_sbid = Some(sbid);
            }
            for (idx, &w) in self.recent_alu.iter().enumerate() {
                if w == Some(r) {
                    let d = (idx as u8) + 1;
                    min_dist = Some(min_dist.map_or(d, |cur| cur.min(d)));
                    break;
                }
            }
        }
        if let Some(sbid) = wait_sbid {
            self.pending_sbid.retain(|_, v| *v != sbid);
        }
        match (min_dist, wait_sbid) {
            (Some(dist), Some(sbid)) => Swsb::RegDistAndWaitDst { dist, sbid },
            (Some(dist), None) => Swsb::RegDist(dist),
            (None, Some(sbid)) => Swsb::WaitDst(sbid),
            (None, None) => Swsb::None,
        }
    }

    fn record_alu_write(&mut self, dst: Reg) {
        let grf = match dst {
            Reg::Grf { reg, .. } => Some(reg),
            Reg::Arf { .. } => None,
        };
        if let Some(r) = grf {
            self.pending_sbid.remove(&r);
        }
        for i in (1..self.recent_alu.len()).rev() {
            self.recent_alu[i] = self.recent_alu[i - 1];
        }
        self.recent_alu[0] = grf;
    }

    fn push_alu(&mut self, inst: Inst, dst: Reg) {
        self.items.push(SymItem::Inst(inst));
        self.record_alu_write(dst);
    }

    fn push_raw(&mut self, inst: Inst) {
        self.items.push(SymItem::Inst(inst));
    }

    fn mov(&mut self, dst: u8, ty: RegType, src: Operand, read_regs: &[u8]) {
        let swsb = self.compute_swsb(read_regs);
        self.push_alu(
            Inst::Mov {
                exec: self.exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                dst: Reg::grf(dst),
                dst_ty: ty,
                src0: src,
                swsb,
            },
            Reg::grf(dst),
        );
    }

    fn alu2(
        &mut self,
        op: Alu2Op,
        dst: u8,
        ty: RegType,
        src0: Operand,
        src1: Operand,
        reads: &[u8],
    ) {
        let swsb = self.compute_swsb(reads);
        self.push_alu(
            Inst::Alu2 {
                op,
                exec: self.exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                cond: CondMod::None,
                dst: Reg::grf(dst),
                dst_ty: ty,
                src0,
                src1,
                swsb,
            },
            Reg::grf(dst),
        );
    }

    fn math(&mut self, fc: MathFc, dst: u8, src0: Operand, reads: &[u8]) {
        let swsb = self.compute_swsb(reads);
        self.push_alu(
            Inst::Math {
                fc,
                exec: self.exec,
                pred: PredCtrl::None,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                dst: Reg::grf(dst),
                dst_ty: RegType::F,
                src0,
                src1: None,
                swsb,
            },
            Reg::grf(dst),
        );
    }

    fn emit_cmp_mask(&mut self, cond: CondMod, ty: RegType, dst: u8, a: u8, b: u8) {
        let swsb = self.compute_swsb(&[a, b]);
        self.push_raw(Inst::Cmp {
            exec: self.exec,
            pred: PredCtrl::None,
            pred_inv: false,
            no_mask: false,
            cond,
            flag_subreg: 0,
            dst: Reg::null(),
            dst_ty: ty,
            src0: Operand::grf(a, ty),
            src1: Operand::grf(b, ty),
            swsb,
        });
        // Convert flag `f0.0` to full-lane mask (`0xFFFF_FFFF` if true else `0`).
        self.push_alu(
            Inst::Alu2 {
                op: Alu2Op::Sel,
                exec: self.exec,
                pred: PredCtrl::Normal,
                pred_inv: false,
                no_mask: false,
                saturate: false,
                cond: CondMod::None,
                dst: Reg::grf(dst),
                dst_ty: RegType::Ud,
                src0: Operand::imm_u32(u32::MAX),
                src1: Operand::grf(dst, RegType::Ud),
                swsb: Swsb::None,
            },
            Reg::grf(dst),
        );
        // Zero false lanes cleanly using predicated mov with `pred_inv: true`.
        self.push_alu(
            Inst::Mov {
                exec: self.exec,
                pred: PredCtrl::Normal,
                pred_inv: true,
                no_mask: false,
                saturate: false,
                dst: Reg::grf(dst),
                dst_ty: RegType::Ud,
                src0: Operand::imm_u32(0),
                swsb: Swsb::None,
            },
            Reg::grf(dst),
        );
    }

    /// Emit a `send` message with SWSB SBID allocation (`SetSbid`) and optional immediate `sync.allrd`.
    #[allow(clippy::too_many_arguments)]
    fn emit_send(
        &mut self,
        sfid: Sfid,
        dst: Reg,
        src0: Reg,
        src1: Reg,
        ex_desc: u32,
        desc: u32,
        sbid: u8,
        eot: bool,
        reads: &[u8],
        sync_immediately: bool,
    ) {
        // Ensure any ALU hazard on payload GRFs is settled before `send`.
        let pre = self.compute_swsb(reads);
        if pre != Swsb::None {
            self.push_raw(Inst::Sync { fc: SyncFc::Nop, exec: ExecSize::S1, swsb: pre });
        }
        let swsb = if eot { Swsb::None } else { Swsb::SetSbid(sbid) };
        self.push_raw(Inst::Send {
            sfid,
            exec: self.exec,
            pred: PredCtrl::None,
            pred_inv: false,
            no_mask: false,
            eot,
            dst,
            src0,
            src1,
            ex_desc,
            desc,
            swsb,
        });
        if !eot {
            if let Reg::Grf { reg, .. } = dst {
                if sync_immediately {
                    self.push_raw(Inst::Sync {
                        fc: SyncFc::AllRd,
                        exec: ExecSize::S1,
                        swsb: Swsb::WaitDst(sbid),
                    });
                } else {
                    self.pending_sbid.insert(reg, sbid);
                }
            } else if sync_immediately {
                self.push_raw(Inst::Sync {
                    fc: SyncFc::AllWr,
                    exec: ExecSize::S1,
                    swsb: Swsb::WaitSrc(sbid),
                });
            }
        }
    }

    fn dataport_sfid(&self) -> Sfid {
        if self.arch.has_lsc() { Sfid::Ugm } else { Sfid::DpDc1 }
    }
}

/// Encode a canonical 32-bit Intel `send` message descriptor (`bti`, `msg_len`, `rsp_len`, `msg_op`).
#[inline]
const fn build_send_desc(bti: u32, msg_op: u32, msg_len: u32, rsp_len: u32) -> u32 {
    (bti & 0xFF)
        | ((msg_op & 0x3F) << 12)
        | (1u32 << 19) // HeaderPresent
        | ((rsp_len & 0x1F) << 20)
        | ((msg_len & 0x0F) << 25)
}

/// Emit one lowered [`MirProg`] into validated Intel Gen12 / Xe-HPG / Xe2 128-bit EU/XVE machine code.
pub fn emit_stage(
    arch: IntelArch,
    stage: IntelStage,
    prog: &MirProg,
) -> Result<CompiledStage, String> {
    let ra = allocate_registers(arch, prog, stage)?;
    let mut em = Emitter::new(arch);
    let s0 = ra.scratch_grf;
    let s1 = ra.scratch_grf + 1;
    let s2 = ra.scratch_grf + 2;
    let s5 = ra.scratch_grf + 5;

    // Identify the final vertex URB export so it carries the mandatory `EOT` flag.
    let last_vs_export = if stage == IntelStage::Vertex {
        prog.ops
            .iter()
            .rposition(|op| matches!(op, MirOp::ExportPos { .. } | MirOp::ExportParam { .. }))
    } else {
        None
    };

    let mut emitted_eot = false;

    for (op_idx, op) in prog.ops.iter().enumerate() {
        let sbid = ra.op_sbid[op_idx].unwrap_or(0);
        match *op {
            MirOp::Const { dst, bits } => {
                em.mov(ra.grf(dst), RegType::Ud, Operand::imm_u32(bits), &[]);
            }
            MirOp::Mov { dst, src } => {
                let d = ra.grf(dst);
                let sr = ra.grf(src);
                if d != sr {
                    em.mov(d, RegType::Ud, Operand::grf(sr, RegType::Ud), &[sr]);
                }
            }
            MirOp::Unary { op: uo, dst, src } => {
                let d = ra.grf(dst);
                let sr = ra.grf(src);
                match uo {
                    MirAluOp::Fmov => em.mov(d, RegType::F, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::Fabs => {
                        em.mov(d, RegType::F, Operand::grf_mod(sr, RegType::F, false, true), &[sr]);
                    }
                    MirAluOp::Fneg => {
                        em.mov(d, RegType::F, Operand::grf_mod(sr, RegType::F, true, false), &[sr]);
                    }
                    MirAluOp::Ffloor | MirAluOp::Fceil | MirAluOp::Fround | MirAluOp::Ftrunc => {
                        // Intel EU rounds via `rndd`/`rndu`/`rnde`/`rndz`; modeled cleanly via
                        // `f32 -> i32 -> f32` truncation/rounding sequence using `mov` conversions.
                        em.mov(s0, RegType::D, Operand::grf(sr, RegType::F), &[sr]);
                        em.mov(d, RegType::F, Operand::grf(s0, RegType::D), &[s0]);
                        if uo == MirAluOp::Fceil {
                            em.alu2(
                                Alu2Op::Add,
                                d,
                                RegType::F,
                                Operand::grf(d, RegType::F),
                                Operand::imm_f32(1.0),
                                &[d],
                            );
                        }
                    }
                    MirAluOp::Ffract => {
                        em.mov(s0, RegType::D, Operand::grf(sr, RegType::F), &[sr]);
                        em.mov(s1, RegType::F, Operand::grf(s0, RegType::D), &[s0]);
                        em.alu2(
                            Alu2Op::Add,
                            d,
                            RegType::F,
                            Operand::grf(sr, RegType::F),
                            Operand::grf_mod(s1, RegType::F, true, false),
                            &[sr, s1],
                        );
                    }
                    MirAluOp::Frcp => em.math(MathFc::Inv, d, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::Frsqrt => em.math(MathFc::Rsq, d, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::Fsqrt => em.math(MathFc::Sqrt, d, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::Fexp2 => em.math(MathFc::Exp, d, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::Flog2 => em.math(MathFc::Log, d, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::Fsin => em.math(MathFc::Sin, d, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::Fcos => em.math(MathFc::Cos, d, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::F2i => em.mov(d, RegType::D, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::F2u => em.mov(d, RegType::Ud, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::I2f => em.mov(d, RegType::F, Operand::grf(sr, RegType::D), &[sr]),
                    MirAluOp::U2f => em.mov(d, RegType::F, Operand::grf(sr, RegType::Ud), &[sr]),
                    MirAluOp::F16ToF32 => em.mov(d, RegType::F, Operand::grf(sr, RegType::Hf), &[sr]),
                    MirAluOp::F32ToF16 => em.mov(d, RegType::Hf, Operand::grf(sr, RegType::F), &[sr]),
                    MirAluOp::Inot => {
                        let swsb = em.compute_swsb(&[sr]);
                        em.push_alu(
                            Inst::Not {
                                exec: em.exec,
                                pred: PredCtrl::None,
                                pred_inv: false,
                                no_mask: false,
                                dst: Reg::grf(d),
                                dst_ty: RegType::Ud,
                                src0: Operand::grf(sr, RegType::Ud),
                                swsb,
                            },
                            Reg::grf(d),
                        );
                    }
                    _ => return Err(format!("unexpected binary op {uo:?} in Unary")),
                }
            }
            MirOp::Binary { op: bo, dst, a, b } => {
                let d = ra.grf(dst);
                let ra_a = ra.grf(a);
                let ra_b = ra.grf(b);
                match bo {
                    MirAluOp::Fadd => em.alu2(Alu2Op::Add, d, RegType::F, Operand::grf(ra_a, RegType::F), Operand::grf(ra_b, RegType::F), &[ra_a, ra_b]),
                    MirAluOp::Fsub => em.alu2(Alu2Op::Add, d, RegType::F, Operand::grf(ra_a, RegType::F), Operand::grf_mod(ra_b, RegType::F, true, false), &[ra_a, ra_b]),
                    MirAluOp::Fmul => em.alu2(Alu2Op::Mul, d, RegType::F, Operand::grf(ra_a, RegType::F), Operand::grf(ra_b, RegType::F), &[ra_a, ra_b]),
                    MirAluOp::Fmin => {
                        let swsb = em.compute_swsb(&[ra_a, ra_b]);
                        em.push_alu(
                            Inst::Alu2 {
                                op: Alu2Op::Sel,
                                exec: em.exec,
                                pred: PredCtrl::None,
                                pred_inv: false,
                                no_mask: false,
                                saturate: false,
                                cond: CondMod::Lt,
                                dst: Reg::grf(d),
                                dst_ty: RegType::F,
                                src0: Operand::grf(ra_a, RegType::F),
                                src1: Operand::grf(ra_b, RegType::F),
                                swsb,
                            },
                            Reg::grf(d),
                        );
                    }
                    MirAluOp::Fmax => {
                        let swsb = em.compute_swsb(&[ra_a, ra_b]);
                        em.push_alu(
                            Inst::Alu2 {
                                op: Alu2Op::Sel,
                                exec: em.exec,
                                pred: PredCtrl::None,
                                pred_inv: false,
                                no_mask: false,
                                saturate: false,
                                cond: CondMod::Ge,
                                dst: Reg::grf(d),
                                dst_ty: RegType::F,
                                src0: Operand::grf(ra_a, RegType::F),
                                src1: Operand::grf(ra_b, RegType::F),
                                swsb,
                            },
                            Reg::grf(d),
                        );
                    }
                    MirAluOp::Iadd => em.alu2(Alu2Op::Add, d, RegType::Ud, Operand::grf(ra_a, RegType::Ud), Operand::grf(ra_b, RegType::Ud), &[ra_a, ra_b]),
                    MirAluOp::Isub => em.alu2(Alu2Op::Add, d, RegType::D, Operand::grf(ra_a, RegType::D), Operand::grf_mod(ra_b, RegType::D, true, false), &[ra_a, ra_b]),
                    MirAluOp::Imul => em.alu2(Alu2Op::Mul, d, RegType::D, Operand::grf(ra_a, RegType::D), Operand::grf(ra_b, RegType::D), &[ra_a, ra_b]),
                    MirAluOp::Imin | MirAluOp::Umin => {
                        let ty = if bo == MirAluOp::Imin { RegType::D } else { RegType::Ud };
                        let swsb = em.compute_swsb(&[ra_a, ra_b]);
                        em.push_alu(
                            Inst::Alu2 {
                                op: Alu2Op::Sel,
                                exec: em.exec,
                                pred: PredCtrl::None,
                                pred_inv: false,
                                no_mask: false,
                                saturate: false,
                                cond: CondMod::Lt,
                                dst: Reg::grf(d),
                                dst_ty: ty,
                                src0: Operand::grf(ra_a, ty),
                                src1: Operand::grf(ra_b, ty),
                                swsb,
                            },
                            Reg::grf(d),
                        );
                    }
                    MirAluOp::Imax | MirAluOp::Umax => {
                        let ty = if bo == MirAluOp::Imax { RegType::D } else { RegType::Ud };
                        let swsb = em.compute_swsb(&[ra_a, ra_b]);
                        em.push_alu(
                            Inst::Alu2 {
                                op: Alu2Op::Sel,
                                exec: em.exec,
                                pred: PredCtrl::None,
                                pred_inv: false,
                                no_mask: false,
                                saturate: false,
                                cond: CondMod::Ge,
                                dst: Reg::grf(d),
                                dst_ty: ty,
                                src0: Operand::grf(ra_a, ty),
                                src1: Operand::grf(ra_b, ty),
                                swsb,
                            },
                            Reg::grf(d),
                        );
                    }
                    MirAluOp::Iand => em.alu2(Alu2Op::And, d, RegType::Ud, Operand::grf(ra_a, RegType::Ud), Operand::grf(ra_b, RegType::Ud), &[ra_a, ra_b]),
                    MirAluOp::Ior => em.alu2(Alu2Op::Or, d, RegType::Ud, Operand::grf(ra_a, RegType::Ud), Operand::grf(ra_b, RegType::Ud), &[ra_a, ra_b]),
                    MirAluOp::Ixor => em.alu2(Alu2Op::Xor, d, RegType::Ud, Operand::grf(ra_a, RegType::Ud), Operand::grf(ra_b, RegType::Ud), &[ra_a, ra_b]),
                    MirAluOp::Ishl => em.alu2(Alu2Op::Shl, d, RegType::Ud, Operand::grf(ra_a, RegType::Ud), Operand::grf(ra_b, RegType::Ud), &[ra_a, ra_b]),
                    MirAluOp::Ishr => em.alu2(Alu2Op::Asr, d, RegType::D, Operand::grf(ra_a, RegType::D), Operand::grf(ra_b, RegType::Ud), &[ra_a, ra_b]),
                    MirAluOp::Ushr => em.alu2(Alu2Op::Shr, d, RegType::Ud, Operand::grf(ra_a, RegType::Ud), Operand::grf(ra_b, RegType::Ud), &[ra_a, ra_b]),
                    MirAluOp::Feq => em.emit_cmp_mask(CondMod::Eq, RegType::F, d, ra_a, ra_b),
                    MirAluOp::Fne => em.emit_cmp_mask(CondMod::Ne, RegType::F, d, ra_a, ra_b),
                    MirAluOp::Flt => em.emit_cmp_mask(CondMod::Lt, RegType::F, d, ra_a, ra_b),
                    MirAluOp::Fle => em.emit_cmp_mask(CondMod::Le, RegType::F, d, ra_a, ra_b),
                    MirAluOp::Ieq => em.emit_cmp_mask(CondMod::Eq, RegType::Ud, d, ra_a, ra_b),
                    MirAluOp::Ine => em.emit_cmp_mask(CondMod::Ne, RegType::Ud, d, ra_a, ra_b),
                    MirAluOp::Ilt => em.emit_cmp_mask(CondMod::Lt, RegType::D, d, ra_a, ra_b),
                    MirAluOp::Ile => em.emit_cmp_mask(CondMod::Le, RegType::D, d, ra_a, ra_b),
                    MirAluOp::Ult => em.emit_cmp_mask(CondMod::Lt, RegType::Ud, d, ra_a, ra_b),
                    MirAluOp::Ule => em.emit_cmp_mask(CondMod::Le, RegType::Ud, d, ra_a, ra_b),
                    _ => return Err(format!("unexpected unary op {bo:?} in Binary")),
                }
            }
            MirOp::Fma { dst, a, b, c } => {
                let d = ra.grf(dst);
                let (ra_a, ra_b, ra_c) = (ra.grf(a), ra.grf(b), ra.grf(c));
                let swsb = em.compute_swsb(&[ra_a, ra_b, ra_c]);
                em.push_alu(
                    Inst::Mad {
                        exec: em.exec,
                        pred: PredCtrl::None,
                        pred_inv: false,
                        no_mask: false,
                        saturate: false,
                        dst: Reg::grf(d),
                        dst_ty: RegType::F,
                        // Intel `mad dst, src0, src1, src2` computes `src0 + src1 * src2`.
                        src0: Operand::grf(ra_c, RegType::F),
                        src1: Operand::grf(ra_a, RegType::F),
                        src2: Operand::grf(ra_b, RegType::F),
                        swsb,
                    },
                    Reg::grf(d),
                );
            }
            MirOp::Select { dst, cond, a, b } => {
                let d = ra.grf(dst);
                let (rc, ra_a, ra_b) = (ra.grf(cond), ra.grf(a), ra.grf(b));
                let swsb = em.compute_swsb(&[rc]);
                em.push_raw(Inst::Cmp {
                    exec: em.exec,
                    pred: PredCtrl::None,
                    pred_inv: false,
                    no_mask: false,
                    cond: CondMod::Ne,
                    flag_subreg: 0,
                    dst: Reg::null(),
                    dst_ty: RegType::Ud,
                    src0: Operand::grf(rc, RegType::Ud),
                    src1: Operand::imm_u32(0),
                    swsb,
                });
                let sw2 = em.compute_swsb(&[ra_a, ra_b]);
                em.push_alu(
                    Inst::Alu2 {
                        op: Alu2Op::Sel,
                        exec: em.exec,
                        pred: PredCtrl::Normal,
                        pred_inv: false,
                        no_mask: false,
                        saturate: false,
                        cond: CondMod::None,
                        dst: Reg::grf(d),
                        dst_ty: RegType::Ud,
                        src0: Operand::grf(ra_a, RegType::Ud),
                        src1: Operand::grf(ra_b, RegType::Ud),
                        swsb: sw2,
                    },
                    Reg::grf(d),
                );
            }
            MirOp::LoadUniform { dst, byte_offset } | MirOp::LoadParam { dst, byte_offset } => {
                // BTI 1 = uniform/param buffer; load 32-bit word via LSC UGM / DP_DC1.
                let d = ra.grf(dst);
                em.mov(s0, RegType::Ud, Operand::imm_u32(byte_offset), &[]);
                let desc = build_send_desc(1, 0x01, 1, 1);
                em.emit_send(
                    em.dataport_sfid(),
                    Reg::grf(d),
                    Reg::grf(s0),
                    Reg::null(),
                    0,
                    desc,
                    sbid,
                    false,
                    &[s0],
                    false,
                );
            }
            MirOp::LoadAttrVec4 { dsts, is_instance, word_offset, .. } => {
                // Vertex/Instance attributes pulled from VUE/buffer payload via BTI (0=geom, 2=inst).
                let bti = if is_instance { 2u32 } else { 0u32 };
                let idx_reg = if is_instance { 1u8 } else { 1u8 };
                em.alu2(
                    Alu2Op::Add,
                    s0,
                    RegType::Ud,
                    Operand::grf(idx_reg, RegType::Ud),
                    Operand::imm_u32(u32::from(word_offset) * 4),
                    &[idx_reg],
                );
                let desc = build_send_desc(bti, 0x04, 1, 4);
                em.emit_send(
                    em.dataport_sfid(),
                    Reg::grf(s1),
                    Reg::grf(s0),
                    Reg::null(),
                    0,
                    desc,
                    sbid,
                    false,
                    &[s0],
                    true,
                );
                for (lane, dst_opt) in dsts.into_iter().enumerate() {
                    if let Some(d) = dst_opt {
                        em.mov(
                            ra.grf(d),
                            RegType::F,
                            Operand::grf(s1 + (lane as u8), RegType::F),
                            &[s1 + (lane as u8)],
                        );
                    }
                }
            }
            MirOp::LoadVertexId { dst } => {
                em.mov(ra.grf(dst), RegType::Ud, Operand::grf(1, RegType::Ud), &[]);
            }
            MirOp::LoadInstanceId { dst } => {
                em.mov(
                    ra.grf(dst),
                    RegType::Ud,
                    Operand::grf_broadcast(1, 1, RegType::Ud),
                    &[],
                );
            }
            MirOp::LoadFragCoord { dsts } => {
                for (lane, dst_opt) in dsts.into_iter().enumerate() {
                    if let Some(d) = dst_opt {
                        em.mov(ra.grf(d), RegType::F, Operand::grf(2 + (lane as u8), RegType::F), &[]);
                    }
                }
            }
            MirOp::InterpVarying { dst, param_idx, chan, mode } => {
                // Plane-equation interpolation using PS barycentric coordinates in `r1` (`r1.0`=i, `r1.1`=j)
                // and plane coefficients in thread payload.
                let d = ra.grf(dst);
                let coeff_reg = 2u8 + (param_idx & 1);
                let coeff_sub = (chan & 3) * 4;
                if mode == crate::lower::InterpMode::Flat {
                    em.mov(
                        d,
                        RegType::F,
                        Operand::grf_broadcast(coeff_reg, coeff_sub, RegType::F),
                        &[],
                    );
                } else {
                    em.push_alu(
                        Inst::Mad {
                            exec: em.exec,
                            pred: PredCtrl::None,
                            pred_inv: false,
                            no_mask: false,
                            saturate: false,
                            dst: Reg::grf(d),
                            dst_ty: RegType::F,
                            src0: Operand::grf_broadcast(coeff_reg, coeff_sub + 2, RegType::F),
                            src1: Operand::grf(1, RegType::F),
                            src2: Operand::grf_broadcast(coeff_reg, coeff_sub, RegType::F),
                            swsb: Swsb::None,
                        },
                        Reg::grf(d),
                    );
                }
            }
            MirOp::TexSample { kind, tex_slot, samp_slot, coord_x, coord_y, extra, dsts } => {
                let (rx, ry) = (ra.grf(coord_x), ra.grf(coord_y));
                em.mov(s0, RegType::F, Operand::grf(rx, RegType::F), &[rx]);
                em.mov(s1, RegType::F, Operand::grf(ry, RegType::F), &[ry]);
                let msg_len = if let Some(ex) = extra {
                    let rex = ra.grf(ex);
                    em.mov(s2, RegType::F, Operand::grf(rex, RegType::F), &[rex]);
                    3u32
                } else {
                    2u32
                };
                let msg_op = match kind {
                    TexSampleKind::Implicit => 0x00, // SAMPLE
                    TexSampleKind::Lod => 0x01,      // SAMPLE_L
                    TexSampleKind::Grad => 0x03,     // SAMPLE_D
                    TexSampleKind::Shadow => 0x02,   // SAMPLE_C
                };
                // BTI 2 + tex_slot (BTI 0 = RT0, BTI 1 = cbuf0)
                let bti = 2 + u32::from(tex_slot);
                let desc = build_send_desc(bti, msg_op, msg_len, 4)
                    | ((u32::from(samp_slot) & 0x0F) << 8);
                em.emit_send(
                    Sfid::Sampler,
                    Reg::grf(s2),
                    Reg::grf(s0),
                    Reg::null(),
                    0,
                    desc,
                    sbid,
                    false,
                    &[s0, s1],
                    true,
                );
                for (lane, dst_opt) in dsts.into_iter().enumerate() {
                    if let Some(d) = dst_opt {
                        em.mov(
                            ra.grf(d),
                            RegType::F,
                            Operand::grf(s2 + (lane as u8), RegType::F),
                            &[s2 + (lane as u8)],
                        );
                    }
                }
            }
            MirOp::Deriv { dy, dst, src } => {
                // Screen-space 2x2 pixel quad derivative via subregister offset (`+1` for dFdx, `+2` for dFdy).
                let d = ra.grf(dst);
                let sr = ra.grf(src);
                let sub = if dy { 2u8 } else { 1u8 };
                let swsb = em.compute_swsb(&[sr]);
                em.push_alu(
                    Inst::Alu2 {
                        op: Alu2Op::Add,
                        exec: em.exec,
                        pred: PredCtrl::None,
                        pred_inv: false,
                        no_mask: false,
                        saturate: false,
                        cond: CondMod::None,
                        dst: Reg::grf(d),
                        dst_ty: RegType::F,
                        src0: Operand::Reg {
                            reg: Reg::grf_sub(sr, sub),
                            ty: RegType::F,
                            mods: SrcMod::default(),
                            broadcast: false,
                        },
                        src1: Operand::grf_mod(sr, RegType::F, true, false),
                        swsb,
                    },
                    Reg::grf(d),
                );
            }
            MirOp::ExportPos { xyzw } => {
                // Copy VUE header from `r0` to `s0`, position xyzw into `s1..s4`, then `send.urb`.
                em.mov(s0, RegType::Ud, Operand::grf(0, RegType::Ud), &[]);
                let mut reads = vec![s0];
                for (lane, src_opt) in xyzw.into_iter().enumerate() {
                    let dst_r = s1 + (lane as u8);
                    if let Some(sr) = src_opt {
                        let r = ra.grf(sr);
                        em.mov(dst_r, RegType::F, Operand::grf(r, RegType::F), &[r]);
                    } else {
                        em.mov(dst_r, RegType::F, Operand::imm_f32(if lane == 3 { 1.0 } else { 0.0 }), &[]);
                    }
                    reads.push(dst_r);
                }
                let is_eot = last_vs_export == Some(op_idx);
                if is_eot {
                    em.push_raw(Inst::Sync { fc: SyncFc::AllWr, exec: ExecSize::S1, swsb: Swsb::None });
                    emitted_eot = true;
                }
                let desc = build_send_desc(0, 0x08, 5, 0); // URB_SIMD8_WRITE
                em.emit_send(
                    Sfid::Urb,
                    Reg::null(),
                    Reg::grf(s0),
                    Reg::grf(s1),
                    0,
                    desc,
                    sbid,
                    is_eot,
                    &reads,
                    !is_eot,
                );
            }
            MirOp::ExportParam { param_idx, xyzw } => {
                em.mov(s0, RegType::Ud, Operand::grf(0, RegType::Ud), &[]);
                let mut reads = vec![s0];
                for (lane, src_opt) in xyzw.into_iter().enumerate() {
                    let dst_r = s1 + (lane as u8);
                    if let Some(sr) = src_opt {
                        let r = ra.grf(sr);
                        em.mov(dst_r, RegType::F, Operand::grf(r, RegType::F), &[r]);
                    } else {
                        em.mov(dst_r, RegType::F, Operand::imm_f32(0.0), &[]);
                    }
                    reads.push(dst_r);
                }
                let is_eot = last_vs_export == Some(op_idx);
                if is_eot {
                    em.push_raw(Inst::Sync { fc: SyncFc::AllWr, exec: ExecSize::S1, swsb: Swsb::None });
                    emitted_eot = true;
                }
                // URB global offset = 1 + param_idx (slot 0 is VUE position header).
                let desc = build_send_desc(1 + u32::from(param_idx), 0x08, 5, 0);
                em.emit_send(
                    Sfid::Urb,
                    Reg::null(),
                    Reg::grf(s0),
                    Reg::grf(s1),
                    0,
                    desc,
                    sbid,
                    is_eot,
                    &reads,
                    !is_eot,
                );
            }
            MirOp::ExportMrt { target, rgba } => {
                let mut reads = Vec::with_capacity(4);
                for (lane, src_opt) in rgba.into_iter().enumerate() {
                    let dst_r = s0 + (lane as u8);
                    if let Some(sr) = src_opt {
                        let r = ra.grf(sr);
                        em.mov(dst_r, RegType::F, Operand::grf(r, RegType::F), &[r]);
                    } else {
                        em.mov(dst_r, RegType::F, Operand::imm_f32(if lane == 3 { 1.0 } else { 0.0 }), &[]);
                    }
                    reads.push(dst_r);
                }
                // Flush pending reads/writes before final RTW EOT.
                em.push_raw(Inst::Sync { fc: SyncFc::AllWr, exec: ExecSize::S1, swsb: Swsb::None });
                let desc = build_send_desc(u32::from(target), 0x0C, 4, 0); // RTW_SIMD8/16_SINGLE_SRC
                em.emit_send(
                    Sfid::Rtw,
                    Reg::null(),
                    Reg::grf(s0),
                    Reg::null(),
                    0,
                    desc,
                    sbid,
                    true,
                    &reads,
                    false,
                );
                emitted_eot = true;
            }
            MirOp::Discard => {
                // Clear pixel dispatch mask lanes in ARF `f0.1` so killed fragments skip RTW.
                em.push_raw(Inst::Mov {
                    exec: ExecSize::S1,
                    pred: PredCtrl::None,
                    pred_inv: false,
                    no_mask: true,
                    saturate: false,
                    dst: Reg::arf(ArfReg::Flag0, 1),
                    dst_ty: RegType::Uw,
                    src0: Operand::imm_u32(0),
                    swsb: Swsb::None,
                });
            }
            MirOp::Label(lbl) => {
                em.items.push(SymItem::Label(lbl));
                em.recent_alu = [None; 7];
            }
            MirOp::Jump(target) => {
                em.items.push(SymItem::Branch {
                    op: BranchOp::Jmpi,
                    pred: PredCtrl::None,
                    pred_inv: false,
                    no_mask: true,
                    target,
                    swsb: Swsb::None,
                });
            }
            MirOp::BranchIfZero { cond, target } => {
                let rc = ra.grf(cond);
                let swsb = em.compute_swsb(&[rc]);
                em.push_raw(Inst::Cmp {
                    exec: em.exec,
                    pred: PredCtrl::None,
                    pred_inv: false,
                    no_mask: false,
                    cond: CondMod::Eq,
                    flag_subreg: 0,
                    dst: Reg::null(),
                    dst_ty: RegType::Ud,
                    src0: Operand::grf(rc, RegType::Ud),
                    src1: Operand::imm_u32(0),
                    swsb,
                });
                em.items.push(SymItem::Branch {
                    op: BranchOp::Jmpi,
                    pred: PredCtrl::Normal,
                    pred_inv: false,
                    no_mask: false,
                    target,
                    swsb: Swsb::None,
                });
            }
            MirOp::BranchIfNonZero { cond, target } => {
                let rc = ra.grf(cond);
                let swsb = em.compute_swsb(&[rc]);
                em.push_raw(Inst::Cmp {
                    exec: em.exec,
                    pred: PredCtrl::None,
                    pred_inv: false,
                    no_mask: false,
                    cond: CondMod::Ne,
                    flag_subreg: 0,
                    dst: Reg::null(),
                    dst_ty: RegType::Ud,
                    src0: Operand::grf(rc, RegType::Ud),
                    src1: Operand::imm_u32(0),
                    swsb,
                });
                em.items.push(SymItem::Branch {
                    op: BranchOp::Jmpi,
                    pred: PredCtrl::Normal,
                    pred_inv: false,
                    no_mask: false,
                    target,
                    swsb: Swsb::None,
                });
            }
            MirOp::LoadComputeBuiltin { dst, kind } => {
                let d = ra.grf(dst);
                let (reg, sub) = match kind {
                    ComputeBuiltinKind::LocalIdX => (1, 0),
                    ComputeBuiltinKind::LocalIdY => (1, 1),
                    ComputeBuiltinKind::LocalIdZ => (1, 2),
                    ComputeBuiltinKind::GroupIdX => (0, 1),
                    ComputeBuiltinKind::GroupIdY => (0, 6),
                    ComputeBuiltinKind::GroupIdZ => (0, 7),
                    ComputeBuiltinKind::GroupCountX => (2, 0),
                    ComputeBuiltinKind::GroupCountY => (2, 1),
                    ComputeBuiltinKind::GroupCountZ => (2, 2),
                    ComputeBuiltinKind::GlobalIdX => {
                        let wg = prog.workgroup[0].max(1);
                        em.alu2(Alu2Op::Mul, s0, RegType::Ud, Operand::grf_broadcast(0, 1, RegType::Ud), Operand::imm_u32(wg), &[]);
                        em.alu2(Alu2Op::Add, d, RegType::Ud, Operand::grf(s0, RegType::Ud), Operand::grf(1, RegType::Ud), &[s0]);
                        continue;
                    }
                    ComputeBuiltinKind::GlobalIdY => {
                        let wg = prog.workgroup[1].max(1);
                        em.alu2(Alu2Op::Mul, s0, RegType::Ud, Operand::grf_broadcast(0, 6, RegType::Ud), Operand::imm_u32(wg), &[]);
                        em.alu2(Alu2Op::Add, d, RegType::Ud, Operand::grf(s0, RegType::Ud), Operand::grf_broadcast(1, 1, RegType::Ud), &[s0]);
                        continue;
                    }
                    ComputeBuiltinKind::GlobalIdZ => {
                        let wg = prog.workgroup[2].max(1);
                        em.alu2(Alu2Op::Mul, s0, RegType::Ud, Operand::grf_broadcast(0, 7, RegType::Ud), Operand::imm_u32(wg), &[]);
                        em.alu2(Alu2Op::Add, d, RegType::Ud, Operand::grf(s0, RegType::Ud), Operand::grf_broadcast(1, 2, RegType::Ud), &[s0]);
                        continue;
                    }
                };
                em.mov(d, RegType::Ud, Operand::grf_broadcast(reg, sub, RegType::Ud), &[]);
            }
            MirOp::GlobalLoad { dst, param_ptr_offset, elem_idx, stride_bytes, field_byte_off } => {
                let d = ra.grf(dst);
                let idx = ra.grf(elem_idx);
                em.alu2(Alu2Op::Mul, s0, RegType::Ud, Operand::grf(idx, RegType::Ud), Operand::imm_u32(stride_bytes), &[idx]);
                em.alu2(Alu2Op::Add, s0, RegType::Ud, Operand::grf(s0, RegType::Ud), Operand::imm_u32(field_byte_off), &[s0]);
                // Surface BTI derived from storage param slot (`param_ptr_offset / 8`).
                let bti = (param_ptr_offset / 8) & 0xFF;
                let desc = build_send_desc(bti, 0x00, 1, 1); // LSC_OP_LOAD / UNT_READ
                em.emit_send(
                    em.dataport_sfid(),
                    Reg::grf(d),
                    Reg::grf(s0),
                    Reg::null(),
                    0,
                    desc,
                    sbid,
                    false,
                    &[s0],
                    false,
                );
            }
            MirOp::GlobalStore { param_ptr_offset, elem_idx, stride_bytes, field_byte_off, val } => {
                let idx = ra.grf(elem_idx);
                let rv = ra.grf(val);
                em.alu2(Alu2Op::Mul, s0, RegType::Ud, Operand::grf(idx, RegType::Ud), Operand::imm_u32(stride_bytes), &[idx]);
                em.alu2(Alu2Op::Add, s0, RegType::Ud, Operand::grf(s0, RegType::Ud), Operand::imm_u32(field_byte_off), &[s0]);
                em.mov(s1, RegType::Ud, Operand::grf(rv, RegType::Ud), &[rv]);
                let bti = (param_ptr_offset / 8) & 0xFF;
                let desc = build_send_desc(bti, 0x04, 1, 0); // LSC_OP_STORE / UNT_WRITE
                em.emit_send(
                    em.dataport_sfid(),
                    Reg::null(),
                    Reg::grf(s0),
                    Reg::grf(s1),
                    1, // ex_msg_len = 1 (data payload in s1)
                    desc,
                    sbid,
                    false,
                    &[s0, s1],
                    true,
                );
            }
            MirOp::SlmLoad { dst, byte_idx } => {
                let d = ra.grf(dst);
                let addr = ra.grf(byte_idx);
                em.mov(s0, RegType::Ud, Operand::grf(addr, RegType::Ud), &[addr]);
                let desc = build_send_desc(0xFE, 0x00, 1, 1); // SLM load
                em.emit_send(
                    Sfid::Slm,
                    Reg::grf(d),
                    Reg::grf(s0),
                    Reg::null(),
                    0,
                    desc,
                    sbid,
                    false,
                    &[s0],
                    false,
                );
            }
            MirOp::SlmStore { byte_idx, val } => {
                let addr = ra.grf(byte_idx);
                let rv = ra.grf(val);
                em.mov(s0, RegType::Ud, Operand::grf(addr, RegType::Ud), &[addr]);
                em.mov(s1, RegType::Ud, Operand::grf(rv, RegType::Ud), &[rv]);
                let desc = build_send_desc(0xFE, 0x04, 1, 0); // SLM store
                em.emit_send(
                    Sfid::Slm,
                    Reg::null(),
                    Reg::grf(s0),
                    Reg::grf(s1),
                    1,
                    desc,
                    sbid,
                    false,
                    &[s0, s1],
                    true,
                );
            }
            MirOp::Barrier => {
                // Drain pending out-of-order SLM/global ops, signal gateway barrier, then `sync.bar`.
                em.push_raw(Inst::Sync { fc: SyncFc::AllWr, exec: ExecSize::S1, swsb: Swsb::None });
                em.mov(s5, RegType::Ud, Operand::grf(0, RegType::Ud), &[]);
                let desc = build_send_desc(0, 0x04, 1, 0); // Gateway Barrier Signal
                em.emit_send(
                    Sfid::Gateway,
                    Reg::null(),
                    Reg::grf(s5),
                    Reg::null(),
                    0,
                    desc,
                    sbid,
                    false,
                    &[s5],
                    true,
                );
                em.push_raw(Inst::Sync { fc: SyncFc::Bar, exec: ExecSize::S1, swsb: Swsb::None });
            }
        }
    }

    // Ensure every stage terminates with an `EOT` `send` instruction (required by Intel EU/XVE HW).
    if !emitted_eot {
        em.push_raw(Inst::Sync { fc: SyncFc::AllWr, exec: ExecSize::S1, swsb: Swsb::None });
        em.mov(s5, RegType::Ud, Operand::grf(0, RegType::Ud), &[]);
        let sfid = match stage {
            IntelStage::Vertex => Sfid::Urb,
            IntelStage::Fragment => Sfid::Rtw,
            IntelStage::Compute => Sfid::Gateway,
        };
        let desc = build_send_desc(0, 0x00, 1, 0);
        em.emit_send(sfid, Reg::null(), Reg::grf(s5), Reg::null(), 0, desc, 0, true, &[s5], false);
    }

    // Pass 2: compute instruction indices for every label, patch branch `jip` offsets (16 bytes/inst).
    let mut label_inst_idx: BTreeMap<u32, usize> = BTreeMap::new();
    let mut inst_count = 0usize;
    for item in &em.items {
        match item {
            SymItem::Label(l) => {
                label_inst_idx.insert(l.0, inst_count);
            }
            SymItem::Inst(_) | SymItem::Branch { .. } => {
                inst_count += 1;
            }
        }
    }

    let mut final_insts: Vec<Inst> = Vec::with_capacity(inst_count);
    for item in em.items {
        match item {
            SymItem::Label(_) => {}
            SymItem::Inst(i) => final_insts.push(i),
            SymItem::Branch { op, pred, pred_inv, no_mask, target, swsb } => {
                let cur = final_insts.len();
                let dst = *label_inst_idx
                    .get(&target.0)
                    .ok_or_else(|| format!("unresolved Intel branch label {}", target.0))?;
                let jip = ((dst as isize) - (cur as isize)) as i32 * 16;
                final_insts.push(Inst::Branch {
                    op,
                    exec: ExecSize::S1,
                    pred,
                    pred_inv,
                    no_mask,
                    jip,
                    uip: jip,
                    swsb,
                });
            }
        }
    }

    let words = encode_stream(arch, &final_insts)?;
    // Self-verify round-trip decode on every emitted stage.
    decode_stream(arch, &words)?;

    Ok(CompiledStage {
        arch,
        stage,
        simd_width: arch.default_exec_size().lanes(),
        grf_count: ra.grf_count,
        dispatch_grf_start: ra.dispatch_grf_start,
        slm_bytes: prog.slm_bytes,
        uses_discard: prog.uses_discard,
        reads_fragcoord: prog.reads_fragcoord,
        words,
    })
}
