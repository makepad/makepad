//! Midgard virtual-register MIR, liveness-based lane register allocator (`r0.x..r15.w` = 64
//! 32-bit scalar lanes), and 128-bit VLIW bundle packer with branch-offset resolution and
//! lookahead `next_tag` chaining.

use crate::isa::*;

/// A scalar 32-bit virtual register produced by [`crate::lower`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VReg(pub u32);

/// Physical 32-bit scalar lane `(reg 0..=15, lane 0..=3)` inside Midgard's 16 vec4 work regs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysLane {
    pub reg: u8,
    pub lane: u8,
}

impl PhysLane {
    #[inline]
    pub const fn from_slot(slot: u8) -> Self {
        Self { reg: slot / 4, lane: slot % 4 }
    }
    #[inline]
    pub const fn to_slot(self) -> u8 {
        self.reg * 4 + self.lane
    }
}

/// Control-flow label identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Label(pub u32);

/// Stage-level Midgard MIR instruction operating on scalar virtual registers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirOp {
    /// Label target (zero bytes emitted).
    Label(Label),
    /// Load a 32-bit constant into `dst` (packed via inline 128-bit constant `r26.x`).
    Const { dst: VReg, bits: u32 },
    /// Move `src` to `dst` (`fmov` / `imov` bit-exact 32-bit lane copy).
    Mov { dst: VReg, src: VReg },
    /// Read a push uniform scalar (`vec4_idx` in `0..8`, `lane` in `0..4`) from `r23 - vec4_idx`.
    ReadPushUniform { dst: VReg, vec4_idx: u8, lane: u8 },
    /// Load a 128-bit vec4 from UBO `ubo_idx` at `byte_offset` into `dsts` (`None` lanes skipped).
    LoadUboVec4 { dsts: [Option<VReg>; 4], ubo_idx: u16, byte_offset: u16 },
    /// Load a vertex/instance attribute vec4 (`attr_index`) into `dsts`.
    LoadAttrVec4 { dsts: [Option<VReg>; 4], attr_index: u16 },
    /// Load & interpolate a fragment varying vec4 (`vary_index`) into `dsts`.
    LoadVaryVec4 { dsts: [Option<VReg>; 4], vary_index: u16, interp: VaryInterp },
    /// Load `gl_FragCoord` (`xyzw`) into `dsts`.
    LoadFragCoord { dsts: [Option<VReg>; 4] },
    /// Store up to 4 scalar lanes to varying slot `vary_index` (`0` = `gl_Position`, `1..` = generic).
    StoreVaryVec4 { srcs: [Option<VReg>; 4], vary_index: u16 },
    /// Unary ALU op (`dst = op(src)`).
    Unary { op: AluOp, dst: VReg, src: VReg, mod1: SrcMod, outmod: OutMod },
    /// Binary ALU op (`dst = op(a, b)`).
    Binary { op: AluOp, dst: VReg, a: VReg, b: VReg, mod_a: SrcMod, mod_b: SrcMod, outmod: OutMod },
    /// Conditional select (`dst = (cond != 0) ? a : b`, lowered via compare -> `r31` + `fcsel`/`icsel`).
    Select { dst: VReg, cond: VReg, a: VReg, b: VReg },
    /// 2D texture sample (`coord_x`, `coord_y`, optional `extra` = lod/ref) -> `dsts[0..4]`.
    TexSample {
        op: TexOp,
        vertex_stage: bool,
        texture_idx: u16,
        sampler_idx: u16,
        coord_x: VReg,
        coord_y: VReg,
        extra: Option<VReg>,
        dsts: [Option<VReg>; 4],
    },
    /// Screen-space derivative (`dFdx` or `dFdy`) on Midgard's T-pipe.
    Deriv { dy: bool, dst: VReg, src: VReg },
    /// Unconditional branch to `target`.
    Jump(Label),
    /// Branch to `target` when `cond == 0` (if `jump_if_zero`) or `cond != 0`.
    BranchIf { cond: VReg, jump_if_zero: bool, target: Label },
    /// Fragment kill (`discard()`).
    Discard,
    /// Fragment tile-buffer color writeout (`r0.xyzw` = `rgba`) and shader exit.
    FragWriteOut { rgba: [Option<VReg>; 4] },
}

/// Complete MIR function ready for register allocation and VLIW packing.
#[derive(Clone, Debug, Default)]
pub struct MirProg {
    pub ops: Vec<MirOp>,
    pub next_vreg: u32,
    pub next_label: u32,
    /// Number of push-uniform vec4 registers used (`0..=8`).
    pub uniform_reg_count: u8,
    /// Number of UBOs referenced (`0` or `1`).
    pub ubo_count: u8,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
}

impl MirProg {
    pub fn vreg(&mut self) -> VReg {
        let v = VReg(self.next_vreg);
        self.next_vreg += 1;
        v
    }
    pub fn label(&mut self) -> Label {
        let l = Label(self.next_label);
        self.next_label += 1;
        l
    }
    pub fn push(&mut self, op: MirOp) {
        self.ops.push(op);
    }
}

/// Packed Midgard VLIW machine code and hardware metadata for one shader stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackedStage {
    pub code_bytes: Vec<u8>,
    pub first_tag: BundleTag,
    /// Required Midgard work registers (`1..=16`).
    pub work_reg_count: u8,
    /// Required Midgard push-uniform registers (`0..=8`).
    pub uniform_reg_count: u8,
    pub ubo_count: u8,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    pub bundle_count: usize,
}

/// Allocate `VReg`s onto Midgard's 64 scalar work lanes (`r0.x..r15.w`) and pack `prog` into
/// verified 128-bit-aligned Midgard VLIW machine code.
pub fn pack_program(prog: &MirProg) -> Result<PackedStage, String> {
    let cleaned = dce_mir(prog);
    let prog = &cleaned;
    let (alloc_map, work_reg_count) = allocate_lanes(prog)?;

    let mut raw_bundles: Vec<RawItem> = Vec::with_capacity(prog.ops.len() + 4);
    let phys = |v: VReg| -> PhysLane { alloc_map[v.0 as usize] };

    for op in &prog.ops {
        match *op {
            MirOp::Label(lbl) => raw_bundles.push(RawItem::Label(lbl)),
            MirOp::Const { dst, bits } => {
                let d = phys(dst);
                let alu = VectorAlu {
                    unit: AluUnit::Vmul,
                    op: AluOp::Fmov,
                    dst: d.reg,
                    src1: reg::INLINE_CONST,
                    src2: reg::INLINE_CONST,
                    has_inline_const: true,
                    mask: WriteMask::single_lane(d.lane),
                    swizzle1: Swizzle::XXXX,
                    swizzle2: Swizzle::XXXX,
                    mod1: SrcMod::NONE,
                    mod2: SrcMod::NONE,
                    outmod: OutMod::None,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                    alu,
                    Some([bits, 0, 0, 0]),
                ))));
            }
            MirOp::Mov { dst, src } => {
                let (d, s) = (phys(dst), phys(src));
                if d != s {
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        mov_lane(d.reg, d.lane, s.reg, s.lane),
                        None,
                    ))));
                }
            }
            MirOp::ReadPushUniform { dst, vec4_idx, lane } => {
                let d = phys(dst);
                let ureg = reg::push_uniform(vec4_idx);
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                    mov_lane(d.reg, d.lane, ureg, lane),
                    None,
                ))));
            }
            MirOp::LoadUboVec4 { dsts, ubo_idx, byte_offset } => {
                if dsts.iter().any(|d| d.is_some()) {
                    raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                        LdstWord::ld_ubo(reg::LDST_DATA, ubo_idx, byte_offset),
                    ))));
                    emit_unpack_reg(&mut raw_bundles, reg::LDST_DATA, dsts, &alloc_map);
                }
            }
            MirOp::LoadAttrVec4 { dsts, attr_index } => {
                let mask4 = mask4_of(&dsts);
                if mask4 != 0 {
                    raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                        LdstWord::ld_attr(reg::LDST_DATA, attr_index, mask4),
                    ))));
                    emit_unpack_reg(&mut raw_bundles, reg::LDST_DATA, dsts, &alloc_map);
                }
            }
            MirOp::LoadVaryVec4 { dsts, vary_index, interp } => {
                let mask4 = mask4_of(&dsts);
                if mask4 != 0 {
                    raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                        LdstWord::ld_vary(reg::LDST_DATA, vary_index, mask4, interp),
                    ))));
                    emit_unpack_reg(&mut raw_bundles, reg::LDST_DATA, dsts, &alloc_map);
                }
            }
            MirOp::LoadFragCoord { dsts } => {
                let mask4 = mask4_of(&dsts);
                if mask4 != 0 {
                    raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                        LdstWord::ld_frag_coord(reg::LDST_DATA, mask4),
                    ))));
                    emit_unpack_reg(&mut raw_bundles, reg::LDST_DATA, dsts, &alloc_map);
                }
            }
            MirOp::StoreVaryVec4 { srcs, vary_index } => {
                let mask4 = mask4_of(&srcs);
                if mask4 != 0 {
                    emit_pack_reg(&mut raw_bundles, reg::LDST_DATA, srcs, &alloc_map);
                    raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                        LdstWord::st_vary(reg::LDST_DATA, vary_index, mask4),
                    ))));
                }
            }
            MirOp::Unary { op, dst, src, mod1, outmod } => {
                let (d, s) = (phys(dst), phys(src));
                let alu = VectorAlu {
                    unit: op.preferred_unit(),
                    op,
                    dst: d.reg,
                    src1: s.reg,
                    src2: s.reg,
                    has_inline_const: false,
                    mask: WriteMask::single_lane(d.lane),
                    swizzle1: Swizzle::splat(s.lane),
                    swizzle2: Swizzle::splat(s.lane),
                    mod1,
                    mod2: SrcMod::NONE,
                    outmod,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(alu, None))));
            }
            MirOp::Binary { op, dst, a, b, mod_a, mod_b, outmod } => {
                let (d, pa, pb) = (phys(dst), phys(a), phys(b));
                let alu = VectorAlu {
                    unit: op.preferred_unit(),
                    op,
                    dst: d.reg,
                    src1: pa.reg,
                    src2: pb.reg,
                    has_inline_const: false,
                    mask: WriteMask::single_lane(d.lane),
                    swizzle1: Swizzle::splat(pa.lane),
                    swizzle2: Swizzle::splat(pb.lane),
                    mod1: mod_a,
                    mod2: mod_b,
                    outmod,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(alu, None))));
            }
            MirOp::Select { dst, cond, a, b } => {
                // Step 1: compare `cond != 0` into Midgard condition register `r31.x`.
                let pc = phys(cond);
                let cmp = VectorAlu {
                    unit: AluUnit::Vadd,
                    op: AluOp::Ine,
                    dst: reg::UNUSED,
                    src1: pc.reg,
                    src2: reg::INLINE_CONST,
                    has_inline_const: true,
                    mask: WriteMask::X,
                    swizzle1: Swizzle::splat(pc.lane),
                    swizzle2: Swizzle::XXXX,
                    mod1: SrcMod::NONE,
                    mod2: SrcMod::NONE,
                    outmod: OutMod::None,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                    cmp,
                    Some([0, 0, 0, 0]),
                ))));
                // Step 2: `fcsel dst, a, b` consumes `r31.x`.
                let (d, pa, pb) = (phys(dst), phys(a), phys(b));
                let sel = VectorAlu {
                    unit: AluUnit::Vmul,
                    op: AluOp::Fcsel,
                    dst: d.reg,
                    src1: pa.reg,
                    src2: pb.reg,
                    has_inline_const: false,
                    mask: WriteMask::single_lane(d.lane),
                    swizzle1: Swizzle::splat(pa.lane),
                    swizzle2: Swizzle::splat(pb.lane),
                    mod1: SrcMod::NONE,
                    mod2: SrcMod::NONE,
                    outmod: OutMod::None,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(sel, None))));
            }
            MirOp::TexSample {
                op,
                vertex_stage,
                texture_idx,
                sampler_idx,
                coord_x,
                coord_y,
                extra,
                dsts,
            } => {
                emit_pack_reg(
                    &mut raw_bundles,
                    reg::TEX_IO_0,
                    [Some(coord_x), Some(coord_y), extra, None],
                    &alloc_map,
                );
                let mask4 = mask4_of(&dsts).max(0xF);
                raw_bundles.push(RawItem::Bundle(Bundle::Tex(TexBundle {
                    op,
                    vertex_stage,
                    texture_idx,
                    sampler_idx,
                    in_reg: reg::TEX_IO_0,
                    out_reg: reg::TEX_IO_0,
                    in_swizzle: Swizzle::XYZW,
                    out_swizzle: Swizzle::XYZW,
                    out_mask4: mask4,
                })));
                emit_unpack_reg(&mut raw_bundles, reg::TEX_IO_0, dsts, &alloc_map);
            }
            MirOp::Deriv { dy, dst, src } => {
                let ps = phys(src);
                let pd = phys(dst);
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                    mov_lane(reg::TEX_IO_0, 0, ps.reg, ps.lane),
                    None,
                ))));
                raw_bundles.push(RawItem::Bundle(Bundle::Tex(TexBundle {
                    op: if dy { TexOp::Dfdy } else { TexOp::Dfdx },
                    vertex_stage: false,
                    texture_idx: 0,
                    sampler_idx: 0,
                    in_reg: reg::TEX_IO_0,
                    out_reg: reg::TEX_IO_0,
                    in_swizzle: Swizzle::XXXX,
                    out_swizzle: Swizzle::XXXX,
                    out_mask4: 0x1,
                })));
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                    mov_lane(pd.reg, pd.lane, reg::TEX_IO_0, 0),
                    None,
                ))));
            }
            MirOp::Jump(target) => {
                raw_bundles.push(RawItem::Branch {
                    cond: BranchCond::Always,
                    target,
                });
            }
            MirOp::BranchIf { cond, jump_if_zero, target } => {
                let pc = phys(cond);
                let cmp = VectorAlu {
                    unit: AluUnit::Vadd,
                    op: AluOp::Ine,
                    dst: reg::UNUSED,
                    src1: pc.reg,
                    src2: reg::INLINE_CONST,
                    has_inline_const: true,
                    mask: WriteMask::X,
                    swizzle1: Swizzle::splat(pc.lane),
                    swizzle2: Swizzle::XXXX,
                    mod1: SrcMod::NONE,
                    mod2: SrcMod::NONE,
                    outmod: OutMod::None,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                    cmp,
                    Some([0, 0, 0, 0]),
                ))));
                raw_bundles.push(RawItem::Branch {
                    cond: if jump_if_zero { BranchCond::IfFalse } else { BranchCond::IfTrue },
                    target,
                });
            }
            MirOp::Discard => {
                let mut b = AluBundle::empty();
                b.branch = Some(BranchExtended::discard(BranchCond::Always));
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(b)));
            }
            MirOp::FragWriteOut { rgba } => {
                // Stage final output lanes into r27 first so moving into r0.xyzw can never
                // clobber a source lane that happened to live in r0!
                emit_pack_reg(&mut raw_bundles, reg::LDST_DATA, rgba, &alloc_map);
                let mov_to_r0 = VectorAlu {
                    unit: AluUnit::Vmul,
                    op: AluOp::Fmov,
                    dst: 0,
                    src1: reg::LDST_DATA,
                    src2: reg::LDST_DATA,
                    has_inline_const: false,
                    mask: WriteMask::XYZW,
                    swizzle1: Swizzle::XYZW,
                    swizzle2: Swizzle::XYZW,
                    mod1: SrcMod::NONE,
                    mod2: SrcMod::NONE,
                    outmod: OutMod::None,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(mov_to_r0, None))));
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::writeout_r0())));
            }
        }
    }

    // Ensure non-empty program (e.g., trivial empty vertex shader).
    if !raw_bundles.iter().any(|r| !matches!(r, RawItem::Label(_))) {
        raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
            mov_lane(0, 0, 0, 0),
            None,
        ))));
    }

    // Pass 1: compute quadword offset and tag of every emitted bundle and resolve label positions.
    let mut label_qw: Vec<Option<(usize, BundleTag)>> = vec![None; prog.next_label as usize];
    let mut concrete: Vec<(usize, BundleKind)> = Vec::with_capacity(raw_bundles.len());
    let mut cur_qw = 0usize;
    let mut pending_labels: Vec<Label> = Vec::new();

    for item in raw_bundles {
        match item {
            RawItem::Label(lbl) => pending_labels.push(lbl),
            RawItem::Bundle(b) => {
                let tag = b.tag();
                for lbl in pending_labels.drain(..) {
                    label_qw[lbl.0 as usize] = Some((cur_qw, tag));
                }
                let qw = b.quadwords();
                concrete.push((cur_qw, BundleKind::Ready(b)));
                cur_qw += qw;
            }
            RawItem::Branch { cond, target } => {
                // Placeholder Alu4 branch bundle (1 quadword).
                let tag = BundleTag::Alu4;
                for lbl in pending_labels.drain(..) {
                    label_qw[lbl.0 as usize] = Some((cur_qw, tag));
                }
                concrete.push((cur_qw, BundleKind::Branch { cond, target }));
                cur_qw += 1;
            }
        }
    }
    // Any trailing label resolves to a clean trailing NOP/exit bundle.
    if !pending_labels.is_empty() {
        let nop = Bundle::Alu(AluBundle::single(mov_lane(reg::UNUSED, 0, 0, 0), None));
        let tag = nop.tag();
        for lbl in pending_labels.drain(..) {
            label_qw[lbl.0 as usize] = Some((cur_qw, tag));
        }
        concrete.push((cur_qw, BundleKind::Ready(nop)));
    }

    // Pass 2: materialize branches with exact signed quadword displacement and target tag.
    let mut finalized: Vec<Bundle> = Vec::with_capacity(concrete.len());
    for (my_qw, kind) in concrete {
        match kind {
            BundleKind::Ready(b) => finalized.push(b),
            BundleKind::Branch { cond, target } => {
                let (dst_qw, dst_tag) = label_qw
                    .get(target.0 as usize)
                    .copied()
                    .flatten()
                    .ok_or_else(|| format!("unresolved branch label {:?}", target))?;
                let disp = (dst_qw as isize - my_qw as isize) as i32;
                let mut alu = AluBundle::empty();
                alu.branch = Some(BranchExtended {
                    op: BranchOp::Jump,
                    cond,
                    dest_tag: dst_tag,
                    offset: disp,
                });
                finalized.push(Bundle::Alu(alu));
            }
        }
    }

    // Pass 3: chain lookahead `next_tag` across all bundles and terminate with `END_OF_SHADER`.
    let first_tag = finalized[0].tag();
    let mut code_bytes = Vec::with_capacity(finalized.len() * 16);
    for i in 0..finalized.len() {
        let next_tag = if i + 1 < finalized.len() {
            finalized[i + 1].tag()
        } else {
            BundleTag::EndOfShader
        };
        code_bytes.extend_from_slice(&finalized[i].encode(next_tag));
    }

    // Self-verify decoded stream cleanly before returning.
    decode_stream(first_tag, &code_bytes)?;

    Ok(PackedStage {
        code_bytes,
        first_tag,
        work_reg_count,
        uniform_reg_count: prog.uniform_reg_count.min(reg::UNIFORM_MAX_REGS),
        ubo_count: prog.ubo_count,
        uses_discard: prog.uses_discard,
        reads_fragcoord: prog.reads_fragcoord,
        bundle_count: finalized.len(),
    })
}

enum RawItem {
    Label(Label),
    Bundle(Bundle),
    Branch { cond: BranchCond, target: Label },
}

enum BundleKind {
    Ready(Bundle),
    Branch { cond: BranchCond, target: Label },
}

fn mov_lane(dst_reg: u8, dst_lane: u8, src_reg: u8, src_lane: u8) -> VectorAlu {
    VectorAlu {
        unit: AluUnit::Vmul,
        op: AluOp::Fmov,
        dst: dst_reg,
        src1: src_reg,
        src2: src_reg,
        has_inline_const: false,
        mask: WriteMask::single_lane(dst_lane),
        swizzle1: Swizzle::splat(src_lane),
        swizzle2: Swizzle::splat(src_lane),
        mod1: SrcMod::NONE,
        mod2: SrcMod::NONE,
        outmod: OutMod::None,
    }
}

fn mask4_of(lanes: &[Option<VReg>; 4]) -> u8 {
    let mut m = 0u8;
    for (i, l) in lanes.iter().enumerate() {
        if l.is_some() {
            m |= 1 << i;
        }
    }
    m
}

fn emit_unpack_reg(out: &mut Vec<RawItem>, src_reg: u8, dsts: [Option<VReg>; 4], map: &[PhysLane]) {
    for (lane, d) in dsts.iter().enumerate() {
        if let Some(v) = d {
            let p = map[v.0 as usize];
            out.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                mov_lane(p.reg, p.lane, src_reg, lane as u8),
                None,
            ))));
        }
    }
}

fn emit_pack_reg(out: &mut Vec<RawItem>, dst_reg: u8, srcs: [Option<VReg>; 4], map: &[PhysLane]) {
    for (lane, s) in srcs.iter().enumerate() {
        if let Some(v) = s {
            let p = map[v.0 as usize];
            out.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                mov_lane(dst_reg, lane as u8, p.reg, p.lane),
                None,
            ))));
        } else {
            let zero = VectorAlu {
                unit: AluUnit::Vmul,
                op: AluOp::Fmov,
                dst: dst_reg,
                src1: reg::INLINE_CONST,
                src2: reg::INLINE_CONST,
                has_inline_const: true,
                mask: WriteMask::single_lane(lane as u8),
                swizzle1: Swizzle::XXXX,
                swizzle2: Swizzle::XXXX,
                mod1: SrcMod::NONE,
                mod2: SrcMod::NONE,
                outmod: OutMod::None,
            };
            out.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                zero,
                Some([0, 0, 0, 0]),
            ))));
        }
    }
}

/// Linear-scan liveness allocator over Midgard's 64 scalar work lanes (`r0.x..r15.w`).
///
/// Handles loops conservatively by extending any value live across a backward branch to the
/// end of that loop so loop-carried variables are never clobbered.
fn allocate_lanes(prog: &MirProg) -> Result<(Vec<PhysLane>, u8), String> {
    let n = prog.next_vreg as usize;
    if n == 0 {
        return Ok((Vec::new(), 1));
    }
    let mut first = vec![usize::MAX; n];
    let mut last = vec![0usize; n];
    let mut label_pos = vec![0usize; prog.next_label as usize];

    for (idx, op) in prog.ops.iter().enumerate() {
        if let MirOp::Label(l) = *op {
            label_pos[l.0 as usize] = idx;
        }
        visit_vregs(op, |v| {
            let k = v.0 as usize;
            if idx < first[k] {
                first[k] = idx;
            }
            if idx > last[k] {
                last[k] = idx;
            }
        });
    }

    // Extend live intervals over backward branches (loops).
    let mut back_edges: Vec<(usize, usize)> = Vec::new();
    for (idx, op) in prog.ops.iter().enumerate() {
        let target = match *op {
            MirOp::Jump(l) | MirOp::BranchIf { target: l, .. } => Some(label_pos[l.0 as usize]),
            _ => None,
        };
        if let Some(t) = target {
            if t < idx {
                back_edges.push((t, idx));
            }
        }
    }
    // Iterate until fixpoint so nested loops extend outer live values too.
    let mut changed = true;
    while changed {
        changed = false;
        for &(loop_start, loop_end) in &back_edges {
            for k in 0..n {
                if first[k] < loop_start && last[k] >= loop_start && last[k] < loop_end {
                    last[k] = loop_end;
                    changed = true;
                }
            }
        }
    }

    // Build sorted list of live virtual registers.
    let mut order: Vec<usize> = (0..n).filter(|&k| first[k] != usize::MAX).collect();
    order.sort_by_key(|&k| (first[k], last[k]));

    // Midgard has 16 vec4 work registers = 64 scalar 32-bit lanes (`0..64`).
    const MAX_SLOTS: usize = (reg::WORK_MAX as usize) * 4;
    let mut active: Vec<(usize, u8)> = Vec::new(); // (last_idx, slot)
    let mut free_slots: Vec<u8> = (0..MAX_SLOTS as u8).rev().collect();
    let mut map = vec![PhysLane::from_slot(0); n];
    let mut max_slot = 0u8;

    for v in order {
        let start = first[v];
        // Expire intervals that ended strictly before `start`.
        let mut i = 0;
        while i < active.len() {
            if active[i].0 < start {
                let (_, slot) = active.swap_remove(i);
                free_slots.push(slot);
            } else {
                i += 1;
            }
        }
        // Prefer lowest slot number to minimize `work_reg_count` (and maximize GPU occupancy).
        free_slots.sort_unstable_by(|a, b| b.cmp(a));
        let slot = free_slots.pop().ok_or_else(|| {
            format!(
                "Midgard register pressure exceeded 64 live scalar lanes (16 vec4 work registers) at op {start}"
            )
        })?;
        map[v] = PhysLane::from_slot(slot);
        if slot > max_slot {
            max_slot = slot;
        }
        active.push((last[v], slot));
    }

    let work_regs = (max_slot / 4 + 1).clamp(1, reg::WORK_MAX);
    Ok((map, work_regs))
}

fn visit_vregs(op: &MirOp, mut f: impl FnMut(VReg)) {
    match *op {
        MirOp::Label(_) | MirOp::Jump(_) | MirOp::Discard => {}
        MirOp::Const { dst, .. } | MirOp::ReadPushUniform { dst, .. } => f(dst),
        MirOp::Mov { dst, src } | MirOp::Unary { dst, src, .. } | MirOp::Deriv { dst, src, .. } => {
            f(src);
            f(dst);
        }
        MirOp::Binary { dst, a, b, .. } => {
            f(a);
            f(b);
            f(dst);
        }
        MirOp::Select { dst, cond, a, b } => {
            f(cond);
            f(a);
            f(b);
            f(dst);
        }
        MirOp::LoadUboVec4 { dsts, .. }
        | MirOp::LoadAttrVec4 { dsts, .. }
        | MirOp::LoadVaryVec4 { dsts, .. }
        | MirOp::LoadFragCoord { dsts } => {
            for d in dsts.into_iter().flatten() {
                f(d);
            }
        }
        MirOp::StoreVaryVec4 { srcs, .. } | MirOp::FragWriteOut { rgba: srcs } => {
            for s in srcs.into_iter().flatten() {
                f(s);
            }
        }
        MirOp::TexSample { coord_x, coord_y, extra, dsts, .. } => {
            f(coord_x);
            f(coord_y);
            if let Some(e) = extra {
                f(e);
            }
            for d in dsts.into_iter().flatten() {
                f(d);
            }
        }
        MirOp::BranchIf { cond, .. } => f(cond),
    }
}

/// Remove pure MIR ops whose destination virtual registers are never consumed by any live root
/// (eliminates unread uniform/geometry/instance words copied by `build_sass_entries` before
/// register allocation).
fn dce_mir(prog: &MirProg) -> MirProg {
    let nv = prog.next_vreg as usize;
    let no = prog.ops.len();
    let mut live_op = vec![false; no];
    let mut live_vreg = vec![false; nv];

    let is_root = |op: &MirOp| {
        matches!(
            op,
            MirOp::Label(_)
                | MirOp::StoreVaryVec4 { .. }
                | MirOp::Jump(_)
                | MirOp::BranchIf { .. }
                | MirOp::Discard
                | MirOp::FragWriteOut { .. }
        )
    };

    for (i, op) in prog.ops.iter().enumerate() {
        if is_root(op) {
            live_op[i] = true;
            visit_uses(op, |v| live_vreg[v.0 as usize] = true);
        }
    }

    let mut changed = true;
    while changed {
        changed = false;
        for (i, op) in prog.ops.iter().enumerate().rev() {
            if live_op[i] {
                continue;
            }
            let mut defines_live = false;
            visit_defs(op, |v| {
                if live_vreg[v.0 as usize] {
                    defines_live = true;
                }
            });
            if defines_live {
                live_op[i] = true;
                changed = true;
                visit_uses(op, |v| {
                    if !live_vreg[v.0 as usize] {
                        live_vreg[v.0 as usize] = true;
                    }
                });
            }
        }
    }

    let mut out_ops = Vec::with_capacity(no);
    for (i, op) in prog.ops.iter().enumerate() {
        if !live_op[i] {
            continue;
        }
        // Trim unused lanes out of multi-dst loads so dead lanes don't occupy register slots.
        let trimmed = match *op {
            MirOp::LoadUboVec4 { mut dsts, ubo_idx, byte_offset } => {
                for d in &mut dsts {
                    if d.is_some_and(|v| !live_vreg[v.0 as usize]) {
                        *d = None;
                    }
                }
                MirOp::LoadUboVec4 { dsts, ubo_idx, byte_offset }
            }
            MirOp::LoadAttrVec4 { mut dsts, attr_index } => {
                for d in &mut dsts {
                    if d.is_some_and(|v| !live_vreg[v.0 as usize]) {
                        *d = None;
                    }
                }
                MirOp::LoadAttrVec4 { dsts, attr_index }
            }
            MirOp::LoadVaryVec4 { mut dsts, vary_index, interp } => {
                for d in &mut dsts {
                    if d.is_some_and(|v| !live_vreg[v.0 as usize]) {
                        *d = None;
                    }
                }
                MirOp::LoadVaryVec4 { dsts, vary_index, interp }
            }
            MirOp::LoadFragCoord { mut dsts } => {
                for d in &mut dsts {
                    if d.is_some_and(|v| !live_vreg[v.0 as usize]) {
                        *d = None;
                    }
                }
                MirOp::LoadFragCoord { dsts }
            }
            MirOp::TexSample {
                op,
                vertex_stage,
                texture_idx,
                sampler_idx,
                coord_x,
                coord_y,
                extra,
                mut dsts,
            } => {
                for d in &mut dsts {
                    if d.is_some_and(|v| !live_vreg[v.0 as usize]) {
                        *d = None;
                    }
                }
                MirOp::TexSample {
                    op,
                    vertex_stage,
                    texture_idx,
                    sampler_idx,
                    coord_x,
                    coord_y,
                    extra,
                    dsts,
                }
            }
            ref other => other.clone(),
        };
        out_ops.push(trimmed);
    }

    MirProg {
        ops: out_ops,
        next_vreg: prog.next_vreg,
        next_label: prog.next_label,
        uniform_reg_count: prog.uniform_reg_count,
        ubo_count: prog.ubo_count,
        uses_discard: prog.uses_discard,
        reads_fragcoord: prog.reads_fragcoord,
    }
}

fn visit_defs(op: &MirOp, mut f: impl FnMut(VReg)) {
    match *op {
        MirOp::Const { dst, .. }
        | MirOp::Mov { dst, .. }
        | MirOp::ReadPushUniform { dst, .. }
        | MirOp::Unary { dst, .. }
        | MirOp::Binary { dst, .. }
        | MirOp::Select { dst, .. }
        | MirOp::Deriv { dst, .. } => f(dst),
        MirOp::LoadUboVec4 { dsts, .. }
        | MirOp::LoadAttrVec4 { dsts, .. }
        | MirOp::LoadVaryVec4 { dsts, .. }
        | MirOp::LoadFragCoord { dsts }
        | MirOp::TexSample { dsts, .. } => {
            for d in dsts.into_iter().flatten() {
                f(d);
            }
        }
        MirOp::Label(_)
        | MirOp::StoreVaryVec4 { .. }
        | MirOp::Jump(_)
        | MirOp::BranchIf { .. }
        | MirOp::Discard
        | MirOp::FragWriteOut { .. } => {}
    }
}

fn visit_uses(op: &MirOp, mut f: impl FnMut(VReg)) {
    match *op {
        MirOp::Mov { src, .. } | MirOp::Unary { src, .. } | MirOp::Deriv { src, .. } => f(src),
        MirOp::Binary { a, b, .. } => {
            f(a);
            f(b);
        }
        MirOp::Select { cond, a, b, .. } => {
            f(cond);
            f(a);
            f(b);
        }
        MirOp::StoreVaryVec4 { srcs, .. } | MirOp::FragWriteOut { rgba: srcs } => {
            for s in srcs.into_iter().flatten() {
                f(s);
            }
        }
        MirOp::TexSample { coord_x, coord_y, extra, .. } => {
            f(coord_x);
            f(coord_y);
            if let Some(e) = extra {
                f(e);
            }
        }
        MirOp::BranchIf { cond, .. } => f(cond),
        MirOp::Label(_)
        | MirOp::Const { .. }
        | MirOp::ReadPushUniform { .. }
        | MirOp::LoadUboVec4 { .. }
        | MirOp::LoadAttrVec4 { .. }
        | MirOp::LoadVaryVec4 { .. }
        | MirOp::LoadFragCoord { .. }
        | MirOp::Jump(_)
        | MirOp::Discard => {}
    }
}
