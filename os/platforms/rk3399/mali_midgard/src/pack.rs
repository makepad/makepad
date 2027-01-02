//! Midgard virtual-register MIR, liveness-based 128-half-lane register allocator
//! (`r0.h0..r15.h7` = 64 × 32-bit or 128 × 16-bit scalar lanes), and 128-bit VLIW bundle
//! packer with branch-offset resolution and lookahead `next_tag` chaining.

use crate::isa::*;
pub use crate::opt::{sethi_ullman_order, sink_pure_defs};

/// A scalar virtual register produced by [`crate::lower`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VReg(pub u32);

/// Precision of a MIR virtual register or varying slot (`F32` = 32-bit, `F16` = IEEE-754 binary16).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MirPrecision {
    #[default]
    F32 = 0,
    F16 = 1,
}

/// Physical scalar lane `(reg 0..=15, lane 0..=3 for F32 or 0..=7 for F16, prec)` inside
/// Midgard's 16 × 128-bit work registers (`r0..r15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysLane {
    pub reg: u8,
    pub lane: u8,
    pub prec: MirPrecision,
}

impl PhysLane {
    #[inline]
    pub const fn from_slot(slot: u8) -> Self {
        Self::from_f32_slot(slot)
    }
    #[inline]
    pub const fn from_f32_slot(slot: u8) -> Self {
        Self { reg: slot / 4, lane: slot % 4, prec: MirPrecision::F32 }
    }
    #[inline]
    pub const fn from_f16_slot(slot: u8) -> Self {
        Self { reg: slot / 8, lane: slot % 8, prec: MirPrecision::F16 }
    }
    #[inline]
    pub const fn to_slot(self) -> u8 {
        self.reg * 4 + (self.lane & 3)
    }
    /// Starting 16-bit half-lane index in `0..128` (`F32` occupies `half_slot` and `half_slot + 1`).
    #[inline]
    pub const fn half_slot(self) -> u8 {
        match self.prec {
            MirPrecision::F32 => self.reg * 8 + self.lane * 2,
            MirPrecision::F16 => self.reg * 8 + self.lane,
        }
    }
    /// 128-bit occupancy mask over `r0.h0..r15.h7` (`2` bits for `F32`, `1` bit for `F16`).
    #[inline]
    pub const fn half_mask(self) -> u128 {
        match self.prec {
            MirPrecision::F32 => 0b11u128 << (self.reg * 8 + self.lane * 2),
            MirPrecision::F16 => 1u128 << (self.reg * 8 + self.lane),
        }
    }
    /// Intra-half 4-lane index (`0..=3`): `lane` for `F32`, `lane & 3` for `F16`.
    #[inline]
    pub const fn lane4(self) -> u8 {
        self.lane & 3
    }
    /// Whether this `F16` lane resides in the upper 64-bit half `hr(2*reg + 1)` (`h4..h7`).
    #[inline]
    pub const fn is_upper_half(self) -> bool {
        matches!(self.prec, MirPrecision::F16) && self.lane >= 4
    }
    /// 64-bit half-register index `0..32` (`2*reg` = low half, `2*reg + 1` = high half).
    #[inline]
    pub const fn half_reg(self) -> u8 {
        self.reg * 2 + (self.is_upper_half() as u8)
    }
    /// Half-lane coordinates `(lane4, is_upper)` when reading this value as a 16-bit operand
    /// (for `F32` all-0/all-1 bitmasks, reads its low 16-bit halfword at `lane * 2`).
    #[inline]
    pub const fn f16_lane_as_half(self) -> (u8, bool) {
        match self.prec {
            MirPrecision::F16 => (self.lane & 3, self.lane >= 4),
            MirPrecision::F32 => {
                let l16 = self.lane * 2;
                (l16 & 3, l16 >= 4)
            }
        }
    }
}

/// Control-flow label identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Label(pub u32);

/// Second operand of the multiplier or adder in `a * b + c`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FmaSrc {
    Reg(VReg),
    Imm(u32),
}

impl FmaSrc {
    pub(crate) fn reg(self) -> Option<VReg> {
        match self {
            Self::Reg(v) => Some(v),
            Self::Imm(_) => None,
        }
    }

    pub(crate) fn map(self, f: impl FnOnce(VReg) -> VReg) -> Self {
        match self {
            Self::Reg(v) => Self::Reg(f(v)),
            Self::Imm(_) => self,
        }
    }
}

/// Stage-level Midgard MIR instruction operating on scalar virtual registers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirOp {
    /// Label target (zero bytes emitted).
    Label(Label),
    /// Load a constant into `dst` (packed via inline 128-bit constant `r26`).
    Const { dst: VReg, bits: u32 },
    /// Move `src` to `dst` (bit-exact when precisions match; widens/narrows across `F32 <-> F16`).
    Mov { dst: VReg, src: VReg },
    /// Read a push uniform scalar (`vec4_idx` in `0..8`, `lane` in `0..4`) from `r23 - vec4_idx`.
    ReadPushUniform { dst: VReg, vec4_idx: u8, lane: u8 },
    /// Load a 128-bit vec4 from UBO `ubo_idx` at `byte_offset` into `dsts` (`None` lanes skipped).
    LoadUboVec4 { dsts: [Option<VReg>; 4], ubo_idx: u16, byte_offset: u16 },
    /// Load a vertex/instance attribute vec4 (`attr_index`) into `dsts`.
    LoadAttrVec4 { dsts: [Option<VReg>; 4], attr_index: u16 },
    /// Load & interpolate a fragment varying vec4 (`vary_index`) into `dsts`.
    LoadVaryVec4 { dsts: [Option<VReg>; 4], vary_index: u16, interp: VaryInterp, prec: MirPrecision },
    /// Load `gl_FragCoord` (`xyzw`) into `dsts`.
    LoadFragCoord { dsts: [Option<VReg>; 4] },
    /// Store up to 4 scalar lanes to varying slot `vary_index` (`0` = `gl_Position`, `1..` = generic).
    StoreVaryVec4 { srcs: [Option<VReg>; 4], vary_index: u16, prec: MirPrecision },
    /// Unary ALU op (`dst = op(src)`).
    Unary { op: AluOp, dst: VReg, src: VReg, mod1: SrcMod, outmod: OutMod },
    /// Binary ALU op (`dst = op(a, b)`).
    Binary { op: AluOp, dst: VReg, a: VReg, b: VReg, mod_a: SrcMod, mod_b: SrcMod, outmod: OutMod },
    /// Binary ALU op with inline constant RHS (`dst = op(a, imm_bits)` via `r26`).
    BinaryImm { op: AluOp, dst: VReg, a: VReg, mod_a: SrcMod, imm_bits: u32, outmod: OutMod },
    /// 1-cycle hardware fused multiply-add (`dst = outmod(a * b + c)` via `VMUL -> r24 -> VADD`).
    Fma {
        dst: VReg,
        a: VReg,
        b: FmaSrc,
        mod_a: SrcMod,
        mod_b: SrcMod,
        c: FmaSrc,
        mod_c: SrcMod,
        outmod: OutMod,
    },
    /// Conditional select (`dst = (cond != 0) ? a : b`, lowered via bitwise mask ops).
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

/// How vertex fetch expands one packed 32-bit word of a vertex or instance record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PackedFormat {
    /// `unpack2f16`: two half floats.
    Rg16F = 0,
    /// `unpack4u8`: four normalized bytes.
    Rgba8Unorm = 1,
}

/// An attribute of its own for one packed word, after the records' plain `f32` attributes.
///
/// The word never passes through a float register as raw bits: a pair such as `(x, 0.0)` is a
/// denormal `f32` and an opaque colour can be a NaN, which float hardware need not preserve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackedAttribute {
    /// Record the word is in: 0 = vertex, 1 = instance.
    pub stream: u8,
    /// Word offset inside the record.
    pub word: u16,
    pub format: PackedFormat,
}

/// Complete MIR function ready for register allocation and VLIW packing.
#[derive(Clone, Debug, Default)]
pub struct MirProg {
    pub ops: Vec<MirOp>,
    pub next_vreg: u32,
    pub next_label: u32,
    /// Per-`VReg` precision table (`MirPrecision::F32` default when shorter than `next_vreg`).
    pub vreg_prec: Vec<MirPrecision>,
    /// Number of push-uniform vec4 registers used (`0..=8`).
    pub uniform_reg_count: u8,
    /// Number of UBOs referenced (`0` or `1`).
    pub ubo_count: u8,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    /// Vertex stage: attributes that vertex fetch unpacks.
    pub packed_attributes: Vec<PackedAttribute>,
}

impl MirProg {
    pub fn vreg(&mut self) -> VReg {
        self.vreg_with_prec(MirPrecision::F32)
    }
    pub fn vreg_with_prec(&mut self, prec: MirPrecision) -> VReg {
        let idx = self.next_vreg as usize;
        if self.vreg_prec.len() < idx {
            self.vreg_prec.resize(idx, MirPrecision::F32);
        }
        if self.vreg_prec.len() == idx {
            self.vreg_prec.push(prec);
        } else {
            self.vreg_prec[idx] = prec;
        }
        let v = VReg(self.next_vreg);
        self.next_vreg += 1;
        v
    }
    #[inline]
    pub fn prec(&self, v: VReg) -> MirPrecision {
        self.vreg_prec.get(v.0 as usize).copied().unwrap_or(MirPrecision::F32)
    }
    #[inline]
    pub fn set_prec(&mut self, v: VReg, prec: MirPrecision) {
        let idx = v.0 as usize;
        if self.vreg_prec.len() <= idx {
            self.vreg_prec.resize(idx + 1, MirPrecision::F32);
        }
        self.vreg_prec[idx] = prec;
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
    pub ldst_bundle_count: usize,
    pub peak_live_lanes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RematPolicy {
    /// Keep every `Load*Vec4` intact (only remat `Const` & `PushUniform`): enables full 4-wide
    /// vector loads, LDST pairing, and 4-wide SIMD matrix/vector ops!
    KeepAllLoads,
    /// Keep loads with any lane used 2+ times; remat single-use loads to trim register pressure.
    KeepMultiUseLoads,
    /// Rematerialize at first use in each block to avoid carrying input lanes across branches.
    PerBlock,
    /// Rematerialize every load at each use (lowest register pressure fallback).
    RematAllLoads,
}

impl PackedStage {
    fn prefer(a: Self, b: Self) -> Self {
        let tier = |r: u8| if r <= 4 { 0u8 } else if r <= 8 { 1 } else { 2 };
        let ta = tier(a.work_reg_count);
        let tb = tier(b.work_reg_count);
        if ta == tb {
            let cost = |s: &PackedStage| (s.bundle_count, s.code_bytes.len(), s.work_reg_count);
            if cost(&a) <= cost(&b) { a } else { b }
        } else {
            let (compact, wide) = if ta < tb { (a, b) } else { (b, a) };
            // The break-even point can fall between two whole bundles.
            // Give the last bundle to the variant that reloads fewer inputs.
            let target = compact.bundle_count * 7;
            let fewer_loads = wide.ldst_bundle_count < compact.ldst_bundle_count;
            let saves = wide.bundle_count <= if fewer_loads { target.div_ceil(10) } else { target / 10 };
            let extra_loads = compact.ldst_bundle_count > wide.ldst_bundle_count * usize::from(reg::WORK_MAX);
            if (wide.work_reg_count <= 8 && saves) || (extra_loads && wide.bundle_count < compact.bundle_count) {
                wide
            } else {
                compact
            }
        }
    }
}

/// Allocate `VReg`s onto Midgard's 64 scalar work lanes (`r0.x..r15.w`) and pack `prog` into
/// verified 128-bit-aligned Midgard VLIW machine code.
///
/// Score the 4, 8 and 16 work-register budgets against the cost of reloading inputs.
pub fn pack_program(prog: &MirProg) -> Result<PackedStage, String> {
    let simp1 = crate::opt::simplify_mir(prog, 32, true);
    let mut dce1 = dce_mir(&simp1);
    crate::opt::lower_selects(&mut dce1, 4);
    let simp2 = crate::opt::simplify_mir(&dce1, 32, true);
    let cleaned = dce_mir(&simp2);

    let mut best: Option<PackedStage> = None;
    let mut last_err: Option<String> = None;
    for policy in [RematPolicy::KeepAllLoads, RematPolicy::KeepMultiUseLoads,
                   RematPolicy::PerBlock, RematPolicy::RematAllLoads] {
        match pack_program_with_policy(&cleaned, policy, true) {
            Ok(stage) => {
                best = Some(match best {
                    Some(prev) => PackedStage::prefer(prev, stage),
                    None => stage,
                });
            }
            Err(e) => last_err = Some(e),
        }
    }
    // Keep staging room available when possible. A full work file leaves
    // nowhere to pack a varying, coordinate or writeout.
    let full = usize::from(reg::WORK_MAX) * 4;
    if let Some(stage) = best {
        if stage.peak_live_lanes < full { return Ok(stage); }
        best = Some(stage);
    }

    // Try minimum pressure without CSE and vector select grouping.
    let low1 = crate::opt::simplify_mir(prog, 0, false);
    let mut low_dce1 = dce_mir(&low1);
    crate::opt::lower_selects(&mut low_dce1, 1);
    let low2 = crate::opt::simplify_mir(&low_dce1, 0, false);
    let low_cleaned = dce_mir(&low2);
    let low = pack_program_with_policy(&low_cleaned, RematPolicy::RematAllLoads, true)
        .or_else(|_| pack_program_with_policy(&low_cleaned, RematPolicy::RematAllLoads, false));
    match (best, low) {
        (Some(_), Ok(low)) if low.peak_live_lanes < full => Ok(low),
        (Some(stage), _) => Ok(stage),
        (None, res) => res.map_err(|e| last_err.unwrap_or(e)),
    }
}

fn pack_program_with_policy(
    cleaned: &MirProg,
    policy: RematPolicy,
    enable_fma: bool,
) -> Result<PackedStage, String> {
    use crate::opt::{order_defs, DefOrder};
    let mut optimized = optimize_mir(cleaned, policy);
    let split = policy == RematPolicy::PerBlock;
    order_defs(&mut optimized, DefOrder::Sink, split);
    order_defs(&mut optimized, DefOrder::Local, split);
    if enable_fma {
        crate::opt::fuse_outmod_and_fma(&mut optimized);
    }
    // After scheduling the uses, the per-block policy can rejoin their lanes
    // without extending an input across either side of a branch.
    let simp = crate::opt::simplify_mir(&optimized, 0, split);
    let mut final_prog = dce_mir(&simp);
    let allocation = match allocate_lanes(&final_prog) {
        Ok(allocation) => allocation,
        Err(err) if policy == RematPolicy::RematAllLoads => {
            if order_defs(&mut final_prog, DefOrder::Uniform, false) == 0 { return Err(err); }
            allocate_lanes(&final_prog)?
        }
        Err(err) => return Err(err),
    };
    let peak_live_lanes = allocation.peak();
    let Allocation { map: mut alloc_map, regs: alloc_regs, first, last, mut live_at } = allocation;
    let prog = &final_prog;
    let mut max_work_reg = alloc_regs.saturating_sub(1);

    // A writeout bundle must not read `r0`. When the color sits in `r0` alone, renumber `r0` and
    // `r1` so that the bundle can still take it directly.
    let color_in_r0 = prog.ops.iter().any(|op| {
        matches!(op, MirOp::FragWriteOut { rgba } if rgba.iter().flatten().all(|v| alloc_map[v.0 as usize].reg == 0))
    });
    if color_in_r0 {
        for lane in alloc_map.iter_mut().filter(|lane| lane.reg <= 1) {
            lane.reg ^= 1;
        }
        for mask in &mut live_at {
            *mask = (*mask & !0xffff) | ((*mask & 0xff) << 8) | ((*mask >> 8) & 0xff);
        }
        max_work_reg = max_work_reg.max(1);
    }

    let mut raw_bundles: Vec<RawItem> = Vec::with_capacity(prog.ops.len() + 4);
    let phys = |v: VReg| -> PhysLane { alloc_map[v.0 as usize] };

    // Pick a persistent 128-bit work register (`r0..r15`) free at `op_idx` for LDST/TEX/writeout
    // staging. `r27` lasts one bundle and an arithmetic unit that reads it faults (`0x53`), so it
    // is written whole in the bundle before the store (`docs/hw-specs/rk3399-mali-t860-midgard.md`
    // section 6.2).
    let pick_scratch = |max_wr: &mut u8, op_idx: usize| -> Result<u8, String> {
        let mut lanes = live_at[op_idx];
        let mut busy = 0u16;
        while lanes != 0 {
            let r = lanes.trailing_zeros() / 8;
            busy |= 1u16 << r;
            lanes &= !(0xFFu128 << (8 * r));
        }
        let avail = !busy;
        if avail != 0 {
            let r = avail.trailing_zeros() as u8;
            if r < reg::WORK_MAX {
                *max_wr = (*max_wr).max(r);
                return Ok(r);
            }
        }
        Err(format!(
            "Midgard register pressure: no free scratch work register at op {op_idx} (busy={busy:#06x})"
        ))
    };

    // A half-register is sufficient for a 16-bit varying.
    let pick_scratch_half = |max_wr: &mut u8, op_idx: usize| -> Option<(u8, bool)> {
        let busy_h16 = live_at[op_idx];
        for hr in 0..(reg::WORK_MAX * 2) {
            if ((busy_h16 >> (hr * 4)) & 0xF) == 0 {
                let r = hr / 2;
                *max_wr = (*max_wr).max(r);
                return Some((r, (hr & 1) != 0));
            }
        }
        None
    };

    // A select can still stage its intermediates when no whole register is free.
    let pick_free_lanes = |max_wr: &mut u8, op_idx: usize, count: usize| -> Result<Vec<PhysLane>, String> {
        let busy_slots = live_at[op_idx];
        let mut out = Vec::with_capacity(count);
        for s in 0..64u8 {
            if (busy_slots & (0b11u128 << (s * 2))) == 0 {
                let pl = PhysLane::from_f32_slot(s);
                *max_wr = (*max_wr).max(pl.reg);
                out.push(pl);
                if out.len() == count {
                    return Ok(out);
                }
            }
        }
        Err(format!(
            "Midgard register pressure: need {count} free 32-bit scalar lanes at op {op_idx} (busy_h16={busy_slots:#034x})"
        ))
    };

    // Emit a 32-bit vector LDST load directly into each destination physical register grouped by
    // `d.reg`, using Midgard's per-lane `mask4` + `swizzle` (zero scratch register, zero extra ALU
    // unpack bundles; distinct destination registers pair via `LdstBundle::pair`).
    let emit_ldst_load = |raw_bundles: &mut Vec<RawItem>,
                          dsts: [Option<VReg>; 4],
                          mk_word: &dyn Fn(u8, u8, Swizzle) -> LdstWord| {
        let mut groups: [(u8, u8, [u8; 4]); 4] = [(u8::MAX, 0, [0; 4]); 4];
        let mut group_count = 0usize;
        for (src_lane, dst) in dsts.into_iter().enumerate() {
            let Some(v) = dst else { continue };
            let d = alloc_map[v.0 as usize];
            debug_assert_eq!(d.prec, MirPrecision::F32, "32-bit LDST load requires F32 destination");
            let mut found = None;
            for (gi, g) in groups[..group_count].iter().enumerate() {
                if g.0 == d.reg {
                    found = Some(gi);
                    break;
                }
            }
            let gi = match found {
                Some(i) => i,
                None => {
                    let i = group_count;
                    groups[i] = (d.reg, 0, [src_lane as u8; 4]);
                    group_count += 1;
                    i
                }
            };
            groups[gi].1 |= 1u8 << d.lane;
            groups[gi].2[d.lane as usize] = src_lane as u8;
        }
        for &(reg_id, mask4, lanes) in &groups[..group_count] {
            let swiz = Swizzle::lanes(lanes[0], lanes[1], lanes[2], lanes[3]);
            raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                mk_word(reg_id, mask4, swiz),
            ))));
        }
    };

    for (op_idx, op) in prog.ops.iter().enumerate() {
        match *op {
            MirOp::Label(lbl) => raw_bundles.push(RawItem::Label(lbl)),
            MirOp::Const { dst, bits } => {
                let d = phys(dst);
                if d.prec == MirPrecision::F16 {
                    let h = f32_to_f16(f32::from_bits(bits));
                    let alu = VectorAlu {
                        unit: AluUnit::Vmul,
                        op: AluOp::Fmov,
                        reg_mode: RegMode::Bits16,
                        dest_override: DestOverride::None,
                        dst: d.reg,
                        src1: reg::UNUSED,
                        src2: reg::INLINE_CONST,
                        has_inline_const: true,
                        mask: WriteMask(1u8 << d.lane),
                        swizzle1: Swizzle::XYZW,
                        swizzle2: Swizzle::XXXX,
                        mod1: SrcMod::NONE,
                        mod2: SrcMod { rep_low: d.is_upper_half(), ..SrcMod::NONE },
                        outmod: OutMod::None,
                    };
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        alu,
                        Some([u32::from(h), 0, 0, 0]),
                    ))));
                } else {
                    let alu = VectorAlu {
                        unit: AluUnit::Vmul,
                        op: AluOp::Fmov,
                        reg_mode: RegMode::Bits32,
                        dest_override: DestOverride::None,
                        dst: d.reg,
                        src1: reg::UNUSED,
                        src2: reg::INLINE_CONST,
                        has_inline_const: true,
                        mask: WriteMask::single_lane(d.lane),
                        swizzle1: Swizzle::XYZW,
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
            }
            MirOp::Mov { dst, src } => {
                let (d, s) = (phys(dst), phys(src));
                if d != s {
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        mov_phys(d, s),
                        None,
                    ))));
                }
            }
            MirOp::ReadPushUniform { dst, vec4_idx, lane } => {
                let d = phys(dst);
                let ureg = reg::push_uniform(vec4_idx);
                let alu = if d.prec == MirPrecision::F16 {
                    VectorAlu {
                        unit: AluUnit::Vmul,
                        op: AluOp::Fmov,
                        reg_mode: RegMode::Bits32,
                        dest_override: dest_ov(d),
                        dst: d.reg,
                        src1: reg::UNUSED,
                        src2: ureg,
                        has_inline_const: false,
                        mask: WriteMask::single_lane(d.lane4()),
                        swizzle1: Swizzle::XYZW,
                        swizzle2: Swizzle::splat(lane),
                        mod1: SrcMod::NONE,
                        mod2: SrcMod::NONE,
                        outmod: OutMod::None,
                    }
                } else {
                    mov_lane(d.reg, d.lane, ureg, lane)
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(alu, None))));
            }
            MirOp::LoadUboVec4 { dsts, ubo_idx, byte_offset } => {
                emit_ldst_load(&mut raw_bundles, dsts, &|r, mask4, swiz| {
                    let mut w = LdstWord::ld_ubo(r, ubo_idx, byte_offset);
                    w.mask4 = mask4;
                    w.swizzle = swiz;
                    w
                });
            }
            MirOp::LoadAttrVec4 { dsts, attr_index } => {
                emit_ldst_load(&mut raw_bundles, dsts, &|r, mask4, swiz| {
                    let mut w = LdstWord::ld_attr(r, attr_index, mask4);
                    w.swizzle = swiz;
                    w
                });
            }
            MirOp::LoadVaryVec4 { dsts, vary_index, interp, prec } => {
                if prec == MirPrecision::F32 {
                    emit_ldst_load(&mut raw_bundles, dsts, &|r, mask4, swiz| {
                        let mut w = LdstWord::ld_vary(r, vary_index, mask4, interp);
                        w.swizzle = swiz;
                        w
                    });
                } else {
                    // `LD_VARY_16` writes 32-bit words (`0x3` = `r.lo`, `0xC` = `r.hi`, swiz `0x44`)
                    // with lane `l` landing directly at intra-half lane `l` of `hr`.
                    let mut target_hr: Option<u8> = None;
                    let mut direct_ok = true;
                    let mut own_h16 = 0u128;
                    for (src_lane, dst) in dsts.into_iter().enumerate() {
                        let Some(v) = dst else { continue };
                        let d = phys(v);
                        own_h16 |= d.half_mask();
                        if d.prec != MirPrecision::F16 || d.lane4() != src_lane as u8 {
                            direct_ok = false;
                            break;
                        }
                        match target_hr {
                            None => target_hr = Some(d.half_reg()),
                            Some(hr) if hr != d.half_reg() => {
                                direct_ok = false;
                                break;
                            }
                            _ => {}
                        }
                    }
                    if let (true, Some(hr)) = (direct_ok, target_hr) {
                        let r = hr / 2;
                        let upper = (hr & 1) != 0;
                        let mut word_mask4 = 0u8;
                        if dsts[0].is_some() || dsts[1].is_some() {
                            word_mask4 |= 1u8 << (if upper { 2 } else { 0 });
                        }
                        if dsts[2].is_some() || dsts[3].is_some() {
                            word_mask4 |= 1u8 << (if upper { 3 } else { 1 });
                        }
                        let written_h16 = u128::from(expand_mask4_to_h16(word_mask4)) << (r * 8);
                        let clobber = written_h16 & !own_h16;
                        if (live_at[op_idx] & clobber) == 0 {
                            raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                                LdstWord::ld_vary_16(r, vary_index, word_mask4, interp),
                            ))));
                            continue;
                        }
                    }
                    if own_h16 != 0 {
                        // Fallback when destinations were scattered or a buddy lane is live:
                        // stage `LD_VARY_16` into a free half-reg and unpack lane-by-lane.
                        let (sr, su) = if let Some(hr) = pick_scratch_half(&mut max_work_reg, op_idx) {
                            hr
                        } else {
                            (pick_scratch(&mut max_work_reg, op_idx)?, false)
                        };
                        let mut word_mask4 = 0u8;
                        if dsts[0].is_some() || dsts[1].is_some() {
                            word_mask4 |= 1u8 << (if su { 2 } else { 0 });
                        }
                        if dsts[2].is_some() || dsts[3].is_some() {
                            word_mask4 |= 1u8 << (if su { 3 } else { 1 });
                        }
                        raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                            LdstWord::ld_vary_16(sr, vary_index, word_mask4, interp),
                        ))));
                        for (src_lane, dst) in dsts.into_iter().enumerate() {
                            let Some(v) = dst else { continue };
                            let d = phys(v);
                            let s = PhysLane {
                                reg: sr,
                                lane: (if su { 4 } else { 0 }) + src_lane as u8,
                                prec: MirPrecision::F16,
                            };
                            if d != s {
                                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                                    mov_phys(d, s),
                                    None,
                                ))));
                            }
                        }
                    }
                }
            }
            MirOp::LoadFragCoord { dsts } => {
                emit_ldst_load(&mut raw_bundles, dsts, &|r, mask4, swiz| {
                    let mut w = LdstWord::ld_frag_coord(r, mask4);
                    w.swizzle = swiz;
                    w
                });
            }
            MirOp::StoreVaryVec4 { srcs, vary_index, prec } => {
                let mask4 = mask4_of(&srcs);
                if mask4 != 0 && prec == MirPrecision::F16 {
                    let mut st_mask4 = 0u8;
                    if srcs[0].is_some() || srcs[1].is_some() {
                        st_mask4 |= 0x1;
                    }
                    if srcs[2].is_some() || srcs[3].is_some() {
                        st_mask4 |= 0x2;
                    }
                    // Fast path A: all active sources are `F16` in the same 64-bit half-reg.
                    let mut single_hr: Option<u8> = None;
                    let mut all_same_f16_hr = true;
                    let mut swiz_lanes = [0u8; 4];
                    for (lane, s) in srcs.into_iter().enumerate() {
                        if let Some(v) = s {
                            let p = phys(v);
                            if p.prec != MirPrecision::F16 {
                                all_same_f16_hr = false;
                                break;
                            }
                            let hr = p.half_reg();
                            match single_hr {
                                None => single_hr = Some(hr),
                                Some(prev) if prev != hr => {
                                    all_same_f16_hr = false;
                                    break;
                                }
                                _ => {}
                            }
                            swiz_lanes[lane] = p.lane4();
                        }
                    }
                    // Fast path B: all active sources are `F32` in the same 128-bit work reg.
                    let mut single_f32_reg: Option<u8> = None;
                    let mut all_same_f32 = !all_same_f16_hr;
                    let mut f32_swiz_lanes = [0u8; 4];
                    if all_same_f32 {
                        for (lane, s) in srcs.into_iter().enumerate() {
                            if let Some(v) = s {
                                let p = phys(v);
                                if p.prec != MirPrecision::F32 {
                                    all_same_f32 = false;
                                    break;
                                }
                                match single_f32_reg {
                                    None => single_f32_reg = Some(p.reg),
                                    Some(r) if r != p.reg => {
                                        all_same_f32 = false;
                                        break;
                                    }
                                    _ => {}
                                }
                                f32_swiz_lanes[lane] = p.lane;
                            }
                        }
                    }

                    if let (true, Some(hr)) = (all_same_f16_hr, single_hr) {
                        let swiz = Swizzle::lanes(swiz_lanes[0], swiz_lanes[1], swiz_lanes[2], swiz_lanes[3]);
                        let mov = VectorAlu {
                            unit: AluUnit::Vmul,
                            op: AluOp::Fmov,
                            reg_mode: RegMode::Bits16,
                            dest_override: DestOverride::None,
                            dst: reg::LDST_DATA,
                            src1: reg::UNUSED,
                            src2: hr / 2,
                            has_inline_const: false,
                            mask: WriteMask(0x0F),
                            swizzle1: Swizzle::XYZW,
                            swizzle2: swiz,
                            mod1: SrcMod::NONE,
                            mod2: SrcMod { rep_high: (hr & 1) != 0, ..SrcMod::NONE },
                            outmod: OutMod::None,
                        };
                        raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(mov, None))));
                        raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                            LdstWord::st_vary_16(reg::LDST_DATA, vary_index, st_mask4),
                        ))));
                    } else if let (true, Some(src_reg)) = (all_same_f32, single_f32_reg) {
                        let swiz = Swizzle::lanes(f32_swiz_lanes[0], f32_swiz_lanes[1], f32_swiz_lanes[2], f32_swiz_lanes[3]);
                        let mut mov = mov_vec4(reg::LDST_DATA, src_reg, swiz);
                        mov.dest_override = DestOverride::Lower;
                        raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(mov, None))));
                        raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                            LdstWord::st_vary_16(reg::LDST_DATA, vary_index, st_mask4),
                        ))));
                    } else if let Some((sr, su)) = pick_scratch_half(&mut max_work_reg, op_idx) {
                        emit_pack_f16_half(&mut raw_bundles, sr, su, srcs, &alloc_map);
                        let mov = VectorAlu {
                            unit: AluUnit::Vmul,
                            op: AluOp::Fmov,
                            reg_mode: RegMode::Bits16,
                            dest_override: DestOverride::None,
                            dst: reg::LDST_DATA,
                            src1: reg::UNUSED,
                            src2: sr,
                            has_inline_const: false,
                            mask: WriteMask(0x0F),
                            swizzle1: Swizzle::XYZW,
                            swizzle2: Swizzle::XYZW,
                            mod1: SrcMod::NONE,
                            mod2: SrcMod { rep_high: su, ..SrcMod::NONE },
                            outmod: OutMod::None,
                        };
                        raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(mov, None))));
                        raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                            LdstWord::st_vary_16(reg::LDST_DATA, vary_index, st_mask4),
                        ))));
                    } else {
                        // Extreme register pressure fallback: widen per-lane into `r27` + masked
                        // `ST_VARY_32` (hardware format-converts `f32 -> *16F` per `AttributeMeta`).
                        for (lane, src) in srcs.into_iter().enumerate() {
                            if let Some(v) = src {
                                let s = phys(v);
                                let mut mov = mov_vec4(reg::LDST_DATA, s.reg, Swizzle::splat(s.lane4()));
                                mov.mod2 = src_widen_mod(SrcMod::NONE, s);
                                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(mov, None))));
                                raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                                    LdstWord::st_vary(reg::LDST_DATA, vary_index, 1u8 << lane),
                                ))));
                            }
                        }
                    }
                } else if mask4 != 0 {
                    // Fast path: when all active source lanes are `F32` in one work register,
                    // swizzle directly into `r27` in 1 bundle (0 scratch regs, 0 unpack movs!).
                    let mut single_reg: Option<u8> = None;
                    let mut all_same_f32 = true;
                    let mut swiz_lanes = [0u8; 4];
                    for (lane, s) in srcs.into_iter().enumerate() {
                        if let Some(v) = s {
                            let p = phys(v);
                            if p.prec != MirPrecision::F32 {
                                all_same_f32 = false;
                                break;
                            }
                            match single_reg {
                                None => single_reg = Some(p.reg),
                                Some(r) if r != p.reg => {
                                    all_same_f32 = false;
                                    break;
                                }
                                _ => {}
                            }
                            swiz_lanes[lane] = p.lane;
                        }
                    }
                    if let (true, Some(src_reg)) = (all_same_f32, single_reg) {
                        let swiz = Swizzle::lanes(swiz_lanes[0], swiz_lanes[1], swiz_lanes[2], swiz_lanes[3]);
                        raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                            mov_vec4(reg::LDST_DATA, src_reg, swiz),
                            None,
                        ))));
                        raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                            LdstWord::st_vary(reg::LDST_DATA, vary_index, mask4),
                        ))));
                    } else if let Ok(scratch) = pick_scratch(&mut max_work_reg, op_idx) {
                        // `r27` lasts one bundle: assemble the lanes in `scratch`, then move all of
                        // them to `r27` in the bundle before the store.
                        emit_pack_reg(&mut raw_bundles, scratch, srcs, &alloc_map);
                        raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                            mov_vec4(reg::LDST_DATA, scratch, Swizzle::XYZW),
                            None,
                        ))));
                        raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                            LdstWord::st_vary(reg::LDST_DATA, vary_index, mask4),
                        ))));
                    } else {
                        // Extreme register pressure fallback: emit one single-lane `r27` load +
                        // masked `ST_VARY_32` per active lane (0 scratch work registers needed).
                        for (lane, src) in srcs.into_iter().enumerate() {
                            if let Some(v) = src {
                                let s = phys(v);
                                let mut mov = mov_vec4(reg::LDST_DATA, s.reg, Swizzle::splat(s.lane4()));
                                mov.mod2 = src_widen_mod(SrcMod::NONE, s);
                                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(mov, None))));
                                raw_bundles.push(RawItem::Bundle(Bundle::Ldst(LdstBundle::single(
                                    LdstWord::st_vary(reg::LDST_DATA, vary_index, 1u8 << lane),
                                ))));
                            }
                        }
                    }
                }
            }
            MirOp::Unary { op, dst, src, mod1, outmod } => {
                // Operand placement (`docs/hw-specs/rk3399-mali-t860-midgard.md` section 7.2):
                // - the two moves read source 2;
                // - `Inot` is `~(a & b)`, so both sources name the operand;
                // - every other operation reads source 1. The lookup unit gets the operand in both
                //   sources, and 32-bit lanes only.
                let (d, s) = (phys(dst), phys(src));
                let unit = op.preferred_unit();
                let pure_f16 = d.prec == MirPrecision::F16
                    && op.supports_f16()
                    && (s.prec == MirPrecision::F16 || op == AluOp::Inot);
                let (reg_mode, dest_override, mask, sp, sm) = if pure_f16 {
                    let (sl4, s_up) = s.f16_lane_as_half();
                    (
                        RegMode::Bits16,
                        DestOverride::None,
                        WriteMask(1u8 << d.lane),
                        Swizzle::splat(sl4),
                        src_f16_mod(mod1, d.is_upper_half(), s_up),
                    )
                } else {
                    (
                        RegMode::Bits32,
                        dest_ov(d),
                        WriteMask::single_lane(d.lane4()),
                        Swizzle::splat(s.lane4()),
                        src_widen_mod(mod1, s),
                    )
                };
                let (src1, swizzle1, mod_1, src2, swizzle2, mod_2) = if op.is_flipped_unary() {
                    (reg::UNUSED, Swizzle::XYZW, SrcMod::NONE, s.reg, sp, sm)
                } else if op == AluOp::Inot || unit == AluUnit::Vlut {
                    (s.reg, sp, sm, s.reg, sp, sm)
                } else {
                    (s.reg, sp, sm, reg::UNUSED, Swizzle::XYZW, SrcMod::NONE)
                };
                let alu = VectorAlu {
                    unit,
                    op,
                    reg_mode,
                    dest_override,
                    dst: d.reg,
                    src1,
                    src2,
                    has_inline_const: false,
                    mask,
                    swizzle1,
                    swizzle2,
                    mod1: mod_1,
                    mod2: mod_2,
                    outmod,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(alu, None))));
            }
            MirOp::Binary { op, dst, a, b, mod_a, mod_b, outmod } => {
                let (d, pa, pb) = (phys(dst), phys(a), phys(b));
                let pure_f16 = d.prec == MirPrecision::F16
                    && op.supports_f16()
                    && ((pa.prec == MirPrecision::F16 && pb.prec == MirPrecision::F16)
                        || (matches!(op, AluOp::Iand | AluOp::Ior | AluOp::Ixor)
                            && (pa.prec == MirPrecision::F16 || pb.prec == MirPrecision::F16)));
                let alu = if pure_f16 {
                    let du = d.is_upper_half();
                    let (la4, a_up) = pa.f16_lane_as_half();
                    let (lb4, b_up) = pb.f16_lane_as_half();
                    VectorAlu {
                        unit: op.preferred_unit(),
                        op,
                        reg_mode: RegMode::Bits16,
                        dest_override: DestOverride::None,
                        dst: d.reg,
                        src1: pa.reg,
                        src2: pb.reg,
                        has_inline_const: false,
                        mask: WriteMask(1u8 << d.lane),
                        swizzle1: Swizzle::splat(la4),
                        swizzle2: Swizzle::splat(lb4),
                        mod1: src_f16_mod(mod_a, du, a_up),
                        mod2: src_f16_mod(mod_b, du, b_up),
                        outmod,
                    }
                } else {
                    VectorAlu {
                        unit: op.preferred_unit(),
                        op,
                        reg_mode: RegMode::Bits32,
                        dest_override: dest_ov(d),
                        dst: d.reg,
                        src1: pa.reg,
                        src2: pb.reg,
                        has_inline_const: false,
                        mask: WriteMask::single_lane(d.lane4()),
                        swizzle1: Swizzle::splat(pa.lane4()),
                        swizzle2: Swizzle::splat(pb.lane4()),
                        mod1: src_widen_mod(mod_a, pa),
                        mod2: src_widen_mod(mod_b, pb),
                        outmod,
                    }
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(alu, None))));
            }
            MirOp::BinaryImm { op, dst, a, mod_a, imm_bits, outmod } => {
                let (d, pa) = (phys(dst), phys(a));
                // Half literals are stored widened in MIR, including the
                // selected value in a bitwise mask operation. A comparison's
                // full-word mask supplies identical bits in either half.
                let mask = matches!(op, AluOp::Iand | AluOp::Ior | AluOp::Ixor);
                if d.prec == MirPrecision::F16 && op.supports_f16() && (pa.prec == MirPrecision::F16 || mask) {
                    let imm16 = f32_to_f16(f32::from_bits(imm_bits));
                    let du = d.is_upper_half();
                    let (lane, upper) = pa.f16_lane_as_half();
                    let alu = VectorAlu {
                        unit: op.preferred_unit(),
                        op,
                        reg_mode: RegMode::Bits16,
                        dest_override: DestOverride::None,
                        dst: d.reg,
                        src1: pa.reg,
                        src2: reg::INLINE_CONST,
                        has_inline_const: true,
                        mask: WriteMask(1u8 << d.lane),
                        swizzle1: Swizzle::splat(lane),
                        swizzle2: Swizzle::XXXX,
                        mod1: src_f16_mod(mod_a, du, upper),
                        mod2: SrcMod { rep_low: du, ..SrcMod::NONE },
                        outmod,
                    };
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        alu,
                        Some([u32::from(imm16), 0, 0, 0]),
                    ))));
                } else {
                    let alu = VectorAlu {
                        unit: op.preferred_unit(),
                        op,
                        reg_mode: RegMode::Bits32,
                        dest_override: dest_ov(d),
                        dst: d.reg,
                        src1: pa.reg,
                        src2: reg::INLINE_CONST,
                        has_inline_const: true,
                        mask: WriteMask::single_lane(d.lane4()),
                        swizzle1: Swizzle::splat(pa.lane4()),
                        swizzle2: Swizzle::XXXX,
                        mod1: src_widen_mod(mod_a, pa),
                        mod2: SrcMod::NONE,
                        outmod,
                    };
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        alu,
                        Some([imm_bits, 0, 0, 0]),
                    ))));
                }
            }
            MirOp::Fma { dst, a, b, mod_a, mod_b, c, mod_c, outmod } => {
                // Forward the product in r24. Both units can read from
                // the same r26, using separate lanes for distinct literals.
                let (d, pa) = (phys(dst), phys(a));
                let half = d.prec == MirPrecision::F16 && pa.prec == MirPrecision::F16
                    && [b, c].into_iter().filter_map(FmaSrc::reg).all(|v| phys(v).prec == MirPrecision::F16);
                let (reg_mode, mask) = if half {
                    (RegMode::Bits16, WriteMask(1u8 << d.lane))
                } else {
                    (RegMode::Bits32, WriteMask::single_lane(d.lane4()))
                };
                let source_mod = |m, lane: PhysLane| {
                    if half { src_f16_mod(m, d.is_upper_half(), lane.is_upper_half()) }
                    else { src_widen_mod(m, lane) }
                };
                let mut inline_const = None;
                let mut rhs = |src: FmaSrc, m: SrcMod, lane: u8| match src {
                    FmaSrc::Reg(v) => {
                        let p = phys(v);
                        (p.reg, Swizzle::splat(p.lane4()), source_mod(m, p))
                    }
                    FmaSrc::Imm(bits) => {
                        let values = inline_const.get_or_insert([0; 4]);
                        if half {
                            set_const_h16(values, lane as usize, f32_to_f16(f32::from_bits(bits)));
                        } else {
                            values[lane as usize] = bits;
                        }
                        let m = SrcMod { abs: m.abs, neg: m.neg, rep_low: half && d.is_upper_half(), ..SrcMod::NONE };
                        (reg::INLINE_CONST, Swizzle::splat(lane), m)
                    }
                };
                let (src2, swizzle2, mod2) = rhs(b, mod_b, 0);
                let vmul = VectorAlu {
                    unit: AluUnit::Vmul,
                    op: AluOp::Fmul,
                    reg_mode,
                    dest_override: DestOverride::None,
                    dst: reg::PIPE_VMUL,
                    src1: pa.reg,
                    src2,
                    has_inline_const: src2 == reg::INLINE_CONST,
                    mask,
                    swizzle1: Swizzle::splat(pa.lane4()),
                    swizzle2,
                    mod1: source_mod(mod_a, pa),
                    mod2,
                    outmod: OutMod::None,
                };
                let distinct = matches!(b, FmaSrc::Imm(_)) && b != c;
                let (src2, swizzle2, mod2) = rhs(c, mod_c, u8::from(distinct));
                let vadd = VectorAlu {
                    unit: AluUnit::Vadd,
                    op: AluOp::Fadd,
                    reg_mode,
                    dest_override: if half { DestOverride::None } else { dest_ov(d) },
                    dst: d.reg,
                    src1: reg::PIPE_VMUL,
                    src2,
                    has_inline_const: src2 == reg::INLINE_CONST,
                    mask,
                    swizzle1: Swizzle::splat(d.lane4()),
                    swizzle2,
                    mod1: SrcMod::NONE,
                    mod2,
                    outmod,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle {
                    vmul: Some(vmul),
                    vadd: Some(vadd),
                    vlut: None,
                    branch: None,
                    inline_const,
                })));
            }
            MirOp::Select { dst, cond, a, b } => {
                // Fallback branchless select (normally lowered earlier by `opt::lower_selects`).
                let (d, pc, pa, pb) = (phys(dst), phys(cond), phys(a), phys(b));
                let (s0, s1) = if let Ok(s) = pick_scratch(&mut max_work_reg, op_idx) {
                    (
                        PhysLane { reg: s, lane: 0, prec: MirPrecision::F32 },
                        PhysLane { reg: s, lane: 1, prec: MirPrecision::F32 },
                    )
                } else {
                    let lanes = pick_free_lanes(&mut max_work_reg, op_idx, 2)?;
                    (lanes[0], lanes[1])
                };
                let mk_cmp = |op: AluOp, dst_pl: PhysLane| VectorAlu {
                    unit: AluUnit::Vadd,
                    op,
                    reg_mode: RegMode::Bits32,
                    dest_override: DestOverride::None,
                    dst: dst_pl.reg,
                    src1: pc.reg,
                    src2: reg::INLINE_CONST,
                    has_inline_const: true,
                    mask: WriteMask::single_lane(dst_pl.lane),
                    swizzle1: Swizzle::splat(pc.lane),
                    swizzle2: Swizzle::XXXX,
                    mod1: SrcMod::NONE,
                    mod2: SrcMod::NONE,
                    outmod: OutMod::None,
                };
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                    mk_cmp(AluOp::Ine, s0),
                    Some([0, 0, 0, 0]),
                ))));
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                    mk_cmp(AluOp::Ieq, s1),
                    Some([0, 0, 0, 0]),
                ))));
                if d.prec == MirPrecision::F16 && pa.prec == MirPrecision::F16 && pb.prec == MirPrecision::F16 {
                    let (s0_l4, s0_up) = s0.f16_lane_as_half();
                    let (s1_l4, s1_up) = s1.f16_lane_as_half();
                    let s0_h = PhysLane { reg: s0.reg, lane: s0.lane * 2, prec: MirPrecision::F16 };
                    let s1_h = PhysLane { reg: s1.reg, lane: s1.lane * 2, prec: MirPrecision::F16 };
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        VectorAlu {
                            unit: AluUnit::Vadd,
                            op: AluOp::Iand,
                            reg_mode: RegMode::Bits16,
                            dest_override: DestOverride::None,
                            dst: s0_h.reg,
                            src1: s0_h.reg,
                            src2: pa.reg,
                            has_inline_const: false,
                            mask: WriteMask(1u8 << s0_h.lane),
                            swizzle1: Swizzle::splat(s0_l4),
                            swizzle2: Swizzle::splat(pa.lane4()),
                            mod1: SrcMod::NONE,
                            mod2: src_f16_mod(SrcMod::NONE, s0_up, pa.is_upper_half()),
                            outmod: OutMod::None,
                        },
                        None,
                    ))));
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        VectorAlu {
                            unit: AluUnit::Vadd,
                            op: AluOp::Iand,
                            reg_mode: RegMode::Bits16,
                            dest_override: DestOverride::None,
                            dst: s1_h.reg,
                            src1: s1_h.reg,
                            src2: pb.reg,
                            has_inline_const: false,
                            mask: WriteMask(1u8 << s1_h.lane),
                            swizzle1: Swizzle::splat(s1_l4),
                            swizzle2: Swizzle::splat(pb.lane4()),
                            mod1: SrcMod::NONE,
                            mod2: src_f16_mod(SrcMod::NONE, s1_up, pb.is_upper_half()),
                            outmod: OutMod::None,
                        },
                        None,
                    ))));
                    let du = d.is_upper_half();
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        VectorAlu {
                            unit: AluUnit::Vadd,
                            op: AluOp::Ior,
                            reg_mode: RegMode::Bits16,
                            dest_override: DestOverride::None,
                            dst: d.reg,
                            src1: s0_h.reg,
                            src2: s1_h.reg,
                            has_inline_const: false,
                            mask: WriteMask(1u8 << d.lane),
                            swizzle1: Swizzle::splat(s0_l4),
                            swizzle2: Swizzle::splat(s1_l4),
                            mod1: src_f16_mod(SrcMod::NONE, du, s0_up),
                            mod2: src_f16_mod(SrcMod::NONE, du, s1_up),
                            outmod: OutMod::None,
                        },
                        None,
                    ))));
                } else {
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        VectorAlu {
                            unit: AluUnit::Vadd,
                            op: AluOp::Iand,
                            reg_mode: RegMode::Bits32,
                            dest_override: DestOverride::None,
                            dst: s0.reg,
                            src1: s0.reg,
                            src2: pa.reg,
                            has_inline_const: false,
                            mask: WriteMask::single_lane(s0.lane),
                            swizzle1: Swizzle::splat(s0.lane),
                            swizzle2: Swizzle::splat(pa.lane4()),
                            mod1: SrcMod::NONE,
                            mod2: SrcMod::NONE,
                            outmod: OutMod::None,
                        },
                        None,
                    ))));
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        VectorAlu {
                            unit: AluUnit::Vadd,
                            op: AluOp::Iand,
                            reg_mode: RegMode::Bits32,
                            dest_override: DestOverride::None,
                            dst: s1.reg,
                            src1: s1.reg,
                            src2: pb.reg,
                            has_inline_const: false,
                            mask: WriteMask::single_lane(s1.lane),
                            swizzle1: Swizzle::splat(s1.lane),
                            swizzle2: Swizzle::splat(pb.lane4()),
                            mod1: SrcMod::NONE,
                            mod2: SrcMod::NONE,
                            outmod: OutMod::None,
                        },
                        None,
                    ))));
                    raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                        VectorAlu {
                            unit: AluUnit::Vadd,
                            op: AluOp::Iadd,
                            reg_mode: RegMode::Bits32,
                            dest_override: DestOverride::None,
                            dst: d.reg,
                            src1: s0.reg,
                            src2: s1.reg,
                            has_inline_const: false,
                            mask: WriteMask::single_lane(d.lane4()),
                            swizzle1: Swizzle::splat(s0.lane),
                            swizzle2: Swizzle::splat(s1.lane),
                            mod1: SrcMod::NONE,
                            mod2: SrcMod::NONE,
                            outmod: OutMod::None,
                        },
                        None,
                    ))));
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
            } => {
                // A plain 2D sample consumes only xy. Fill the unused pair with the same
                // swizzle so r28 is fully defined without a second move of inline zero.
                let in_srcs = if op == TexOp::Sample2dImplicit && extra.is_none() {
                    [coord_x, coord_y, coord_x, coord_y].map(Some)
                } else {
                    [Some(coord_x), Some(coord_y), extra, None]
                };
                emit_pack_reg(&mut raw_bundles, reg::TEX_IO_0, in_srcs, &alloc_map);
                let mask4 = 0xF;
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
                // Derivative on the texture pipeline (`docs/hw-specs/rk3399-mali-t860-midgard.md`
                // section 7.5).
                let (pd, ps) = (phys(dst), phys(src));
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
                    VectorAlu {
                        unit: AluUnit::Vmul,
                        op: AluOp::Fmov,
                        reg_mode: RegMode::Bits32,
                        dest_override: DestOverride::None,
                        dst: reg::TEX_IO_0,
                        src1: reg::UNUSED,
                        src2: ps.reg,
                        has_inline_const: false,
                        mask: WriteMask::XYZW,
                        swizzle1: Swizzle::XYZW,
                        swizzle2: Swizzle::splat(ps.lane4()),
                        mod1: SrcMod::NONE,
                        mod2: src_widen_mod(SrcMod::NONE, ps),
                        outmod: OutMod::None,
                    },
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
                let dst_mov = mov_phys(
                    pd,
                    PhysLane { reg: reg::TEX_IO_0, lane: 0, prec: MirPrecision::F32 },
                );
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(dst_mov, None))));
            }
            MirOp::Jump(target) => {
                raw_bundles.push(RawItem::Branch {
                    cond: BranchCond::Always, target, alu: AluBundle::empty(),
                });
            }
            MirOp::BranchIf { cond, jump_if_zero, target } => {
                // A scalar comparison emits one VADD with splatted inputs. When its
                // entire lifetime ends here it can set all of r31 directly (§7.4).
                let k = cond.0 as usize;
                let direct = jump_if_zero && op_idx > 0 && first[k] == op_idx - 1 && last[k] == op_idx
                    && prog.prec(cond) == MirPrecision::F32
                    && matches!(prog.ops[op_idx - 1],
                        MirOp::Binary { op, dst, .. } | MirOp::BinaryImm { op, dst, .. }
                        if dst == cond && op.is_comparison());
                let alu = if direct {
                    let Some(RawItem::Bundle(Bundle::Alu(mut alu))) = raw_bundles.pop() else { unreachable!() };
                    let cmp = alu.vadd.as_mut().unwrap();
                    cmp.dst = reg::SELECT;
                    cmp.mask = WriteMask::XYZW;
                    alu
                } else {
                    let pc = phys(cond);
                    AluBundle::single(VectorAlu {
                        unit: AluUnit::Vadd,
                        op: if jump_if_zero { AluOp::Ine } else { AluOp::Ieq },
                        reg_mode: RegMode::Bits32,
                        dest_override: DestOverride::None,
                        dst: reg::SELECT,
                        src1: pc.reg,
                        src2: reg::INLINE_CONST,
                        has_inline_const: true,
                        mask: WriteMask::XYZW,
                        swizzle1: Swizzle::splat(pc.lane),
                        swizzle2: Swizzle::XXXX,
                        mod1: SrcMod::NONE,
                        mod2: SrcMod::NONE,
                        outmod: OutMod::None,
                    }, Some([0; 4]))
                };
                raw_bundles.push(RawItem::Branch { cond: BranchCond::IfFalse, target, alu });
            }
            MirOp::Discard => {
                let mut b = AluBundle::empty();
                b.branch = Some(BranchExtended::discard(BranchCond::Always));
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(b)));
            }
            MirOp::FragWriteOut { rgba } => {
                // Fast path 1 (all 4 F32 in one work reg) & Fast path 2 (all 4 F16 in one half-reg):
                // swizzle RGBA -> BGRA directly into `r0` inside the writeout bundle (1 bundle total!).
                if let [Some(vr), Some(vg), Some(vb), Some(va)] = rgba {
                    let (pr, pg, pb, pa) = (phys(vr), phys(vg), phys(vb), phys(va));
                    if pr.prec == MirPrecision::F32
                        && pg.prec == MirPrecision::F32
                        && pb.prec == MirPrecision::F32
                        && pa.prec == MirPrecision::F32
                        && pr.reg != 0
                        && pr.reg == pg.reg
                        && pr.reg == pb.reg
                        && pr.reg == pa.reg
                    {
                        raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::writeout_from(
                            pr.reg,
                            Swizzle::lanes(pb.lane, pg.lane, pr.lane, pa.lane),
                        ))));
                        continue;
                    }
                    if pr.prec == MirPrecision::F16
                        && pg.prec == MirPrecision::F16
                        && pb.prec == MirPrecision::F16
                        && pa.prec == MirPrecision::F16
                        && pr.reg != 0
                        && pr.half_reg() == pg.half_reg()
                        && pr.half_reg() == pb.half_reg()
                        && pr.half_reg() == pa.half_reg()
                    {
                        raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::writeout_from_f16(
                            pr.reg,
                            pr.is_upper_half(),
                            Swizzle::lanes(pb.lane4(), pg.lane4(), pr.lane4(), pa.lane4()),
                        ))));
                        continue;
                    }
                }
                // General path: gather the color in a staging register other than `r0`. The shader
                // ends here, so only the color's own registers matter. Prefer an unused register,
                // then one of the color's: `emit_pack_reg` gathers in place unless `F16` lanes
                // there would be widened over each other.
                let (mut color, mut f16_color) = (1u16, 0u16);
                for p in rgba.into_iter().flatten().map(phys) {
                    color |= 1 << p.reg;
                    f16_color |= u16::from(p.prec == MirPrecision::F16) << p.reg;
                }
                let outside = |mask: u16| (1..=max_work_reg).find(|r| mask & (1 << r) == 0);
                let stage_reg = outside(color)
                    .or_else(|| outside(f16_color))
                    .unwrap_or_else(|| color.trailing_ones() as u8);
                max_work_reg = max_work_reg.max(stage_reg);
                emit_pack_reg(&mut raw_bundles, stage_reg, rgba, &alloc_map);
                raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::writeout_from(stage_reg, Swizzle::BGRA))));
            }
        }
    }
    let work_reg_count = (max_work_reg + 1).clamp(1, reg::WORK_MAX);

    // Local Midgard VLIW coalescing: pair independent LDST loads (2 ops/bundle) and pack
    // independent VMUL + VADD + VLUT ALU ops + multi-lane inline constants into shared bundles!
    prune_reloads(&mut raw_bundles);
    let alu_coalesced = coalesce_raw_bundles(raw_bundles, false);
    let scheduled = list_schedule(alu_coalesced);
    let mut raw_bundles = coalesce_raw_bundles(scheduled, true);

    // Ensure non-empty program (e.g., trivial empty vertex shader).
    if !raw_bundles.iter().any(|r| !matches!(r, RawItem::Label(_))) {
        raw_bundles.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(
            mov_lane(0, 0, 0, 0),
            None,
        ))));
    }

    // Pass 1: compute quadword offset and tag of every emitted bundle and resolve label positions.
    let mut label_qw: Vec<Option<(usize, BundleTag)>> = vec![None; prog.next_label as usize];
    let mut finalized = Vec::with_capacity(raw_bundles.len());
    let mut fixups = Vec::new();
    let mut cur_qw = 0usize;
    let mut pending_labels: Vec<Label> = Vec::new();

    for item in raw_bundles {
        let bundle = match item {
            RawItem::Label(lbl) => {
                pending_labels.push(lbl);
                continue;
            }
            RawItem::Bundle(b) => b,
            RawItem::Branch { cond, target, mut alu } => {
                // The inline payload, if any, is part of the branch's size and tag.
                alu.branch = Some(BranchExtended {
                    op: BranchOp::Jump, cond, dest_tag: BundleTag::Invalid, offset: 0,
                });
                fixups.push((finalized.len(), cur_qw + alu.quadwords(), target));
                Bundle::Alu(alu)
            }
        };
        for lbl in pending_labels.drain(..) {
            label_qw[lbl.0 as usize] = Some((cur_qw, bundle.tag()));
        }
        cur_qw += bundle.quadwords();
        finalized.push(bundle);
    }
    // Any trailing label resolves to a clean trailing NOP/exit bundle.
    if !pending_labels.is_empty() {
        let nop = Bundle::Alu(AluBundle::single(mov_lane(reg::UNUSED, 0, 0, 0), None));
        for lbl in pending_labels {
            label_qw[lbl.0 as usize] = Some((cur_qw, nop.tag()));
        }
        finalized.push(nop);
    }

    // Pass 2: the signed displacement counts from the end of the branch bundle.
    for (index, base_qw, target) in fixups {
        let (dst_qw, dst_tag) = label_qw.get(target.0 as usize).copied().flatten()
            .ok_or_else(|| format!("unresolved branch label {:?}", target))?;
        let Bundle::Alu(alu) = &mut finalized[index] else { unreachable!() };
        let branch = alu.branch.as_mut().unwrap();
        branch.dest_tag = dst_tag;
        branch.offset = (dst_qw as isize - base_qw as isize) as i32;
    }

    // Pass 3: chain lookahead `next_tag` across all bundles and terminate with `END_OF_SHADER`.
    let first_tag = finalized[0].tag();
    let mut code_bytes = Vec::with_capacity(finalized.len() * 16);
    let mut ldst_bundle_count = 0;
    for i in 0..finalized.len() {
        ldst_bundle_count += usize::from(matches!(finalized[i], Bundle::Ldst(_)));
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
        peak_live_lanes,
        code_bytes,
        first_tag,
        work_reg_count,
        uniform_reg_count: prog.uniform_reg_count.min(reg::UNIFORM_MAX_REGS),
        ubo_count: prog.ubo_count,
        uses_discard: prog.uses_discard,
        reads_fragcoord: prog.reads_fragcoord,
        bundle_count: finalized.len(),
        ldst_bundle_count,
    })
}

enum RawItem {
    Label(Label),
    Bundle(Bundle),
    Branch { cond: BranchCond, target: Label, alu: AluBundle },
}

#[inline]
const fn expand_mask4_to_h16(mask4: u8) -> u8 {
    let mut m = 0u8;
    if mask4 & 1 != 0 { m |= 0x03; }
    if mask4 & 2 != 0 { m |= 0x0C; }
    if mask4 & 4 != 0 { m |= 0x30; }
    if mask4 & 8 != 0 { m |= 0xC0; }
    m
}

#[inline]
const fn src_f16_mod(base: SrcMod, dst_upper: bool, src_upper: bool) -> SrcMod {
    SrcMod {
        abs: base.abs,
        neg: base.neg,
        half: false,
        rep_low: dst_upper && !src_upper,
        rep_high: !dst_upper && src_upper,
    }
}

#[inline]
const fn src_widen_mod(base: SrcMod, s: PhysLane) -> SrcMod {
    if matches!(s.prec, MirPrecision::F16) {
        SrcMod::widen(base.abs, base.neg, s.is_upper_half())
    } else {
        SrcMod { abs: base.abs, neg: base.neg, half: false, rep_low: false, rep_high: false }
    }
}

#[inline]
const fn dest_ov(d: PhysLane) -> DestOverride {
    if matches!(d.prec, MirPrecision::F16) {
        if d.is_upper_half() { DestOverride::Upper } else { DestOverride::Lower }
    } else {
        DestOverride::None
    }
}

fn is_safe_coalesce_alu(a: &VectorAlu, forwards_mul: bool) -> bool {
    if a.dst >= reg::WORK_MAX && !(forwards_mul && a.unit == AluUnit::Vmul && a.dst == reg::PIPE_VMUL) {
        return false;
    }
    let ok_src = |r: u8| r < 24 || r == reg::UNUSED || r == reg::INLINE_CONST;
    ok_src(a.src1) && ok_src(a.src2)
}

/// 8-bit mask of 16-bit half-lanes (`h0..h7`) written by `a` to `a.dst`.
fn alu_write_h16(a: &VectorAlu) -> u8 {
    match a.reg_mode {
        RegMode::Bits16 => a.mask.0,
        RegMode::Bits32 => match a.dest_override {
            DestOverride::None => expand_mask4_to_h16(a.mask.to_mask4()),
            DestOverride::Lower => a.mask.to_mask4(),
            DestOverride::Upper => a.mask.to_mask4() << 4,
        },
        RegMode::Bits8 | RegMode::Bits64 => 0xFF,
    }
}

/// 8-bit mask of 16-bit half-lanes (`h0..h7`) read from one source operand of `a`.
fn alu_src_read_h16(a: &VectorAlu, swiz: Swizzle, m: SrcMod) -> u8 {
    match a.reg_mode {
        RegMode::Bits16 => {
            let mut h = 0u8;
            for out_l in 0..8u8 {
                if (a.mask.0 >> out_l) & 1 == 0 {
                    continue;
                }
                let src_half = if m.rep_low {
                    0u8
                } else if m.rep_high {
                    1u8
                } else {
                    out_l >> 2
                };
                let src_l4 = swiz.lane(out_l & 3);
                h |= 1u8 << (src_half * 4 + src_l4);
            }
            h
        }
        RegMode::Bits32 => {
            let dmask4 = a.mask.to_mask4();
            let mut h = 0u8;
            for out_l in 0..4u8 {
                if (dmask4 >> out_l) & 1 == 0 {
                    continue;
                }
                let sl = swiz.lane(out_l);
                if m.half {
                    let src_half = u8::from(m.widen_upper());
                    h |= 1u8 << (src_half * 4 + sl);
                } else {
                    h |= 0b11u8 << (sl * 2);
                }
            }
            h
        }
        RegMode::Bits8 | RegMode::Bits64 => 0xFF,
    }
}

fn alu_read_lanes_h16(a: &VectorAlu) -> [(u8, u8); 2] {
    let collect = |r: u8, swiz: Swizzle, m: SrcMod| -> (u8, u8) {
        if r >= reg::WORK_MAX {
            return (u8::MAX, 0);
        }
        (r, alu_src_read_h16(a, swiz, m))
    };
    [
        collect(a.src1, a.swizzle1, a.mod1),
        collect(a.src2, a.swizzle2, a.mod2),
    ]
}

fn lanes_overlap(a: (u8, u8), b: (u8, u8)) -> bool {
    a.0 != u8::MAX && a.0 == b.0 && (a.1 & b.1) != 0
}

fn merge_swizzle(ex: Swizzle, ex_mask4: u8, nb: Swizzle, nb_mask4: u8) -> Swizzle {
    let mut lanes = [0u8; 4];
    for i in 0..4u8 {
        if (nb_mask4 >> i) & 1 != 0 {
            lanes[i as usize] = nb.lane(i);
        } else {
            let _ = ex_mask4;
            lanes[i as usize] = ex.lane(i);
        }
    }
    Swizzle::lanes(lanes[0], lanes[1], lanes[2], lanes[3])
}

/// Merge a non-constant source operand of two disjoint `Bits16` ops (`ex` and `nb`),
/// unifying intra-half swizzles and `(rep_low, rep_high)` replication flags.
fn try_merge_src16(
    ex_mask: u8,
    ex_swiz: Swizzle,
    ex_mod: SrcMod,
    nb_mask: u8,
    nb_swiz: Swizzle,
    nb_mod: SrcMod,
) -> Option<(Swizzle, SrcMod)> {
    if ex_mod.float_bits() != nb_mod.float_bits() {
        return None;
    }
    let mut sw_lanes: [Option<u8>; 4] = [None; 4];
    let mut lo_half: Option<u8> = None;
    let mut hi_half: Option<u8> = None;

    let mut visit_src = |mask: u8, swiz: Swizzle, m: SrcMod| -> Option<()> {
        for out_l in 0..8u8 {
            if (mask >> out_l) & 1 == 0 {
                continue;
            }
            let l4 = (out_l & 3) as usize;
            let sl = swiz.lane(out_l & 3);
            if let Some(prev) = sw_lanes[l4] {
                if prev != sl {
                    return None;
                }
            } else {
                sw_lanes[l4] = Some(sl);
            }
            let src_half = if m.rep_low {
                0u8
            } else if m.rep_high {
                1u8
            } else {
                out_l >> 2
            };
            let slot = if out_l < 4 { &mut lo_half } else { &mut hi_half };
            if let Some(prev_h) = *slot {
                if prev_h != src_half {
                    return None;
                }
            } else {
                *slot = Some(src_half);
            }
        }
        Some(())
    };

    visit_src(ex_mask, ex_swiz, ex_mod)?;
    visit_src(nb_mask, nb_swiz, nb_mod)?;

    let (rep_low, rep_high) = match (lo_half, hi_half) {
        (Some(1), Some(0)) => return None, // cross-half swap impossible in a single Bits16 op
        (Some(0), Some(0)) | (None, Some(0)) => (true, false),
        (Some(1), Some(1)) | (Some(1), None) => (false, true),
        _ => (false, false),
    };
    let sw = Swizzle::lanes(
        sw_lanes[0].unwrap_or(0),
        sw_lanes[1].unwrap_or(1),
        sw_lanes[2].unwrap_or(2),
        sw_lanes[3].unwrap_or(3),
    );
    let merged_mod = SrcMod {
        abs: ex_mod.abs,
        neg: ex_mod.neg,
        half: false,
        rep_low,
        rep_high,
    };
    Some((sw, merged_mod))
}

#[inline]
fn get_const_h16(c: &[u32; 4], h: usize) -> u16 {
    ((c[h / 2] >> ((h & 1) * 16)) & 0xFFFF) as u16
}

#[inline]
fn set_const_h16(c: &mut [u32; 4], h: usize, val: u16) {
    let shift = (h & 1) * 16;
    c[h / 2] = (c[h / 2] & !(0xFFFFu32 << shift)) | (u32::from(val) << shift);
}

fn op_const_used_h16(op: &VectorAlu) -> u8 {
    if !op.has_inline_const {
        return 0;
    }
    let mut used = 0u8;
    if op.src1 == reg::INLINE_CONST {
        used |= alu_src_read_h16(op, op.swizzle1, op.mod1);
    }
    if op.src2 == reg::INLINE_CONST {
        used |= alu_src_read_h16(op, op.swizzle2, op.mod2);
    }
    used
}

fn collect_const16_req(op: &VectorAlu, c: &[u32; 4], req: &mut [Option<u16>; 8]) {
    for out_l in 0..8usize {
        if (op.mask.0 >> out_l) & 1 == 0 {
            continue;
        }
        let src_half = if op.mod2.rep_low {
            0usize
        } else if op.mod2.rep_high {
            1usize
        } else {
            out_l >> 2
        };
        let h_idx = src_half * 4 + op.swizzle2.lane((out_l & 3) as u8) as usize;
        req[out_l] = Some(get_const_h16(c, h_idx));
    }
}

/// Place up to 8 required `u16` inline constants `req[0..8]` into `r26` without disturbing
/// half-slots already claimed by other ops in `other_used_h16`.
fn place_const16_lanes(
    base_const: Option<[u32; 4]>,
    other_used_h16: u8,
    req: &[Option<u16>; 8],
    float_bits: u8,
) -> Option<(Swizzle, SrcMod, [u32; 4])> {
    if other_used_h16 != 0 && base_const.is_none() {
        return None;
    }
    let mut clean_base = [0u32; 4];
    if let Some(bc) = base_const {
        for h in 0..8usize {
            if (other_used_h16 >> h) & 1 != 0 {
                set_const_h16(&mut clean_base, h, get_const_h16(&bc, h));
            }
        }
    }
    let any_lo = req[0..4].iter().any(|x| x.is_some());
    let any_hi = req[4..8].iter().any(|x| x.is_some());
    let halves_agree = (0..4).all(|l| match (req[l], req[l + 4]) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    });

    let mk_mod = |rep_low: bool, rep_high: bool| SrcMod {
        abs: float_bits & 1 != 0,
        neg: float_bits & 2 != 0,
        half: false,
        rep_low,
        rep_high,
    };

    // Mode 1: all active lanes read from `lo` half `0..4` (`rep_low` if any high lane active).
    if halves_agree {
        let mut constants = clean_base;
        let mut used = other_used_h16;
        let mut sw = [0u8, 1, 2, 3];
        let mut ok = true;
        for l in 0..4usize {
            let Some(val) = req[l].or(req[l + 4]) else { continue };
            let found = (0..4usize)
                .find(|&k| ((used >> k) & 1 != 0) && get_const_h16(&constants, k) == val)
                .or_else(|| (0..4usize).find(|&k| (used >> k) & 1 == 0));
            if let Some(k) = found {
                set_const_h16(&mut constants, k, val);
                used |= 1u8 << k;
                sw[l] = k as u8;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            return Some((
                Swizzle::lanes(sw[0], sw[1], sw[2], sw[3]),
                mk_mod(any_hi, false),
                constants,
            ));
        }
    }

    // Mode 2: all active lanes read from `hi` half `4..8` (`rep_high` if any low lane active).
    if halves_agree {
        let mut constants = clean_base;
        let mut used = other_used_h16;
        let mut sw = [0u8, 1, 2, 3];
        let mut ok = true;
        for l in 0..4usize {
            let Some(val) = req[l].or(req[l + 4]) else { continue };
            let found = (0..4usize)
                .find(|&k| ((used >> (4 + k)) & 1 != 0) && get_const_h16(&constants, 4 + k) == val)
                .or_else(|| (0..4usize).find(|&k| (used >> (4 + k)) & 1 == 0));
            if let Some(k) = found {
                set_const_h16(&mut constants, 4 + k, val);
                used |= 1u8 << (4 + k);
                sw[l] = k as u8;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            return Some((
                Swizzle::lanes(sw[0], sw[1], sw[2], sw[3]),
                mk_mod(false, any_lo),
                constants,
            ));
        }
    }

    // Mode 3: full 8-wide independent `lo` (`k`) + `hi` (`4 + k`) with `rep = (false, false)`.
    let mut constants = clean_base;
    let mut used = other_used_h16;
    let mut sw = [0u8, 1, 2, 3];
    // Allocate paired `(lo, hi)` constraints first so single-sided lanes cannot steal their columns.
    for l in 0..4usize {
        if let (Some(v_lo), Some(v_hi)) = (req[l], req[l + 4]) {
            let matches = |k: usize| {
                let lo_ok = ((used >> k) & 1 == 0) || get_const_h16(&constants, k) == v_lo;
                let hi_ok = ((used >> (4 + k)) & 1 == 0) || get_const_h16(&constants, 4 + k) == v_hi;
                lo_ok && hi_ok
            };
            let k = (0..4usize)
                .find(|&k| {
                    matches(k)
                        && (((used >> k) & 1 != 0 && get_const_h16(&constants, k) == v_lo)
                            || ((used >> (4 + k)) & 1 != 0 && get_const_h16(&constants, 4 + k) == v_hi))
                })
                .or_else(|| (0..4usize).find(|&k| matches(k)))?;
            set_const_h16(&mut constants, k, v_lo);
            set_const_h16(&mut constants, 4 + k, v_hi);
            used |= (1u8 << k) | (1u8 << (4 + k));
            sw[l] = k as u8;
        }
    }
    for l in 0..4usize {
        match (req[l], req[l + 4]) {
            (Some(v_lo), None) => {
                let k = (0..4usize)
                    .find(|&k| ((used >> k) & 1 != 0) && get_const_h16(&constants, k) == v_lo)
                    .or_else(|| (0..4usize).find(|&k| (used >> k) & 1 == 0))?;
                set_const_h16(&mut constants, k, v_lo);
                used |= 1u8 << k;
                sw[l] = k as u8;
            }
            (None, Some(v_hi)) => {
                let k = (0..4usize)
                    .find(|&k| ((used >> (4 + k)) & 1 != 0) && get_const_h16(&constants, 4 + k) == v_hi)
                    .or_else(|| (0..4usize).find(|&k| (used >> (4 + k)) & 1 == 0))?;
                set_const_h16(&mut constants, 4 + k, v_hi);
                used |= 1u8 << (4 + k);
                sw[l] = k as u8;
            }
            _ => {}
        }
    }
    Some((
        Swizzle::lanes(sw[0], sw[1], sw[2], sw[3]),
        mk_mod(false, false),
        constants,
    ))
}

fn remap_inline_const_lanes(
    dst_const: Option<[u32; 4]>,
    used_h16: u8,
    op: &mut VectorAlu,
    next_const: Option<[u32; 4]>,
) -> Option<Option<[u32; 4]>> {
    if !op.has_inline_const {
        return (op.src1 != reg::INLINE_CONST && op.src2 != reg::INLINE_CONST).then_some(dst_const);
    }
    if op.src1 == reg::INLINE_CONST
        || op.src2 != reg::INLINE_CONST
        || (used_h16 != 0 && dst_const.is_none())
    {
        return None;
    }
    let nc = next_const?;
    if op.reg_mode == RegMode::Bits16 {
        let mut req = [None; 8];
        collect_const16_req(op, &nc, &mut req);
        let (sw, m2, constants) = place_const16_lanes(dst_const, used_h16, &req, op.mod2.float_bits())?;
        op.swizzle2 = sw;
        op.mod2 = m2;
        return Some(Some(constants));
    }
    if op.mod2.half {
        return None;
    }
    let mut constants = dst_const.unwrap_or([0; 4]);
    let mut used = used_h16;
    let mut lanes = [op.swizzle2.lane(0), op.swizzle2.lane(1), op.swizzle2.lane(2), op.swizzle2.lane(3)];
    for (l, lane) in lanes.iter_mut().enumerate() {
        if op.mask.to_mask4() & (1 << l) == 0 {
            continue;
        }
        let bits = nc[*lane as usize];
        let k = (0..4usize)
            .find(|&k| ((used >> (k * 2)) & 0b11) == 0b11 && constants[k] == bits)
            .or_else(|| (0..4usize).find(|&k| ((used >> (k * 2)) & 0b11) == 0))?;
        constants[k] = bits;
        used |= 0b11u8 << (k * 2);
        *lane = k as u8;
    }
    op.swizzle2 = Swizzle::lanes(lanes[0], lanes[1], lanes[2], lanes[3]);
    Some(Some(constants))
}

fn try_merge_vec_op(
    ex: &VectorAlu,
    op_b: &VectorAlu,
    dst_const: Option<[u32; 4]>,
    next_const: Option<[u32; 4]>,
    all_used_h16: u8,
    other_used_h16: u8,
) -> Option<(VectorAlu, Option<[u32; 4]>)> {
    if ex.op != op_b.op
        || ex.reg_mode != op_b.reg_mode
        || ex.dest_override != op_b.dest_override
        || ex.dst != op_b.dst
        || (ex.mask.0 & op_b.mask.0) != 0
        || ex.outmod != op_b.outmod
        || ex.src1 != op_b.src1
        || ex.src2 != op_b.src2
        || ex.has_inline_const != op_b.has_inline_const
    {
        return None;
    }
    if ex.reg_mode == RegMode::Bits16 {
        let (sw1, m1) = if ex.src1 == reg::UNUSED {
            (Swizzle::XYZW, SrcMod::NONE)
        } else if ex.src1 == reg::INLINE_CONST {
            return None;
        } else {
            try_merge_src16(ex.mask.0, ex.swizzle1, ex.mod1, op_b.mask.0, op_b.swizzle1, op_b.mod1)?
        };
        let (sw2, m2, merged_const) = if ex.has_inline_const {
            if ex.src2 != reg::INLINE_CONST || ex.mod2.float_bits() != op_b.mod2.float_bits() {
                return None;
            }
            let dc = dst_const?;
            let nc = next_const?;
            let mut req = [None; 8];
            collect_const16_req(ex, &dc, &mut req);
            collect_const16_req(op_b, &nc, &mut req);
            let (sw, m, c) = place_const16_lanes(dst_const, other_used_h16, &req, ex.mod2.float_bits())?;
            (sw, m, Some(c))
        } else if ex.src2 == reg::UNUSED {
            (Swizzle::XYZW, SrcMod::NONE, dst_const)
        } else {
            let (sw, m) = try_merge_src16(ex.mask.0, ex.swizzle2, ex.mod2, op_b.mask.0, op_b.swizzle2, op_b.mod2)?;
            (sw, m, dst_const)
        };
        let mut merged = *ex;
        merged.mask = WriteMask(ex.mask.0 | op_b.mask.0);
        merged.swizzle1 = sw1;
        merged.mod1 = m1;
        merged.swizzle2 = sw2;
        merged.mod2 = m2;
        Some((merged, merged_const))
    } else {
        if ex.mod1 != op_b.mod1 || ex.mod2 != op_b.mod2 {
            return None;
        }
        let mut nb = *op_b;
        let merged_const = remap_inline_const_lanes(dst_const, all_used_h16, &mut nb, next_const)?;
        let ex_mask4 = ex.mask.to_mask4();
        let nb_mask4 = nb.mask.to_mask4();
        let mut merged = *ex;
        merged.mask = WriteMask(ex.mask.0 | nb.mask.0);
        merged.swizzle1 = merge_swizzle(ex.swizzle1, ex_mask4, nb.swizzle1, nb_mask4);
        merged.swizzle2 = merge_swizzle(ex.swizzle2, ex_mask4, nb.swizzle2, nb_mask4);
        Some((merged, merged_const))
    }
}

fn try_merge_fma_simd(dst: &mut AluBundle, next: &AluBundle) -> bool {
    if dst.vlut.is_some() || next.vlut.is_some() || dst.branch.is_some() || next.branch.is_some() {
        return false;
    }
    let (Some(dm), Some(da), Some(nm), Some(na)) = (dst.vmul, dst.vadd, next.vmul, next.vadd) else {
        return false;
    };
    if dm.dst != reg::PIPE_VMUL || da.src1 != reg::PIPE_VMUL || da.dst >= reg::WORK_MAX
        || dm.reg_mode != da.reg_mode || dm.mask != da.mask || nm.mask != na.mask
    {
        return false;
    }
    // Half-lane-exact hazard checks between `dst`'s write and `next`'s reads and vice versa.
    let dw = (da.dst, alu_write_h16(&da));
    let nw = (na.dst, alu_write_h16(&na));
    for r in alu_read_lanes_h16(&nm).into_iter().chain(alu_read_lanes_h16(&na)) {
        if lanes_overlap(dw, r) {
            return false;
        }
    }
    for r in alu_read_lanes_h16(&dm).into_iter().chain(alu_read_lanes_h16(&da)) {
        if lanes_overlap(nw, r) {
            return false;
        }
    }

    // Place both sets of literals in r26. While packing the multiplier
    // preserve lanes still in use by the adder, then reserve the result.
    let add_used = op_const_used_h16(&da);
    let used = op_const_used_h16(&dm) | add_used;
    let Some((dm, values)) = try_merge_vec_op(&dm, &nm, dst.inline_const, next.inline_const, used, add_used) else {
        return false;
    };
    let mul_used = op_const_used_h16(&dm);
    let Some((da, merged_const)) = try_merge_vec_op(&da, &na, values, next.inline_const, mul_used | add_used, mul_used) else {
        return false;
    };

    let mut trial = dst.clone();
    trial.vmul = Some(dm);
    trial.vadd = Some(da);
    trial.inline_const = merged_const;
    if trial.quadwords() > 4 {
        return false;
    }
    *dst = trial;
    true
}

fn try_merge_alu_bundle(dst: &mut AluBundle, next: &AluBundle) -> bool {
    if dst.branch.is_some() || next.branch.is_some() {
        return false;
    }
    // 0. Try 4-wide (`Bits32`) or 8-wide (`Bits16`) SIMD packing of paired hardware FMA bundles!
    if try_merge_fma_simd(dst, next) {
        return true;
    }
    let single = |bundle: &AluBundle| {
        let mut ops = [bundle.vmul, bundle.vadd, bundle.vlut].into_iter().flatten();
        let op = ops.next()?;
        ops.next().is_none().then_some(op)
    };
    if let Some(op) = single(next) {
        return try_add_alu(dst, op, next.inline_const);
    }
    // A ready instruction may precede an already packed group. In either
    // order require independence in both directions before changing slots.
    let Some(op) = single(dst) else { return false };
    let mut trial = next.clone();
    if !try_add_alu(&mut trial, op, dst.inline_const) {
        return false;
    }
    *dst = trial;
    true
}

fn try_add_alu(dst: &mut AluBundle, mut op_b: VectorAlu, constants: Option<[u32; 4]>) -> bool {
    if !is_safe_coalesce_alu(&op_b, false) {
        return false;
    }
    // A multiply forwarded to the adder is private to this bundle. VLUT
    // can still use its own slot if it touches neither side of the pair.
    let forwards_mul = op_b.unit == AluUnit::Vlut
        && dst.vadd.is_some_and(|a| a.src1 == reg::PIPE_VMUL && a.op == AluOp::Fadd);

    // Check half-lane-exact RAW, WAW, and WAR hazard freedom against every op already in `dst`.
    let b_write = (op_b.dst, alu_write_h16(&op_b));
    let b_reads = alu_read_lanes_h16(&op_b);
    let mut all_used_h16 = 0u8;
    for existing in [dst.vmul, dst.vadd, dst.vlut].into_iter().flatten() {
        if !is_safe_coalesce_alu(&existing, forwards_mul) {
            return false;
        }
        let a_write = (existing.dst, alu_write_h16(&existing));
        let a_reads = alu_read_lanes_h16(&existing);
        if lanes_overlap(a_write, b_write)
            || lanes_overlap(a_write, b_reads[0])
            || lanes_overlap(a_write, b_reads[1])
            || lanes_overlap(a_reads[0], b_write)
            || lanes_overlap(a_reads[1], b_write)
        {
            return false;
        }
        all_used_h16 |= op_const_used_h16(&existing);
    }

    // 1. First try 4-wide (`Bits32`) or 8-wide (`Bits16`) SIMD vector packing into an existing
    //    matching `vmul` or `vadd` slot!
    if let Some(ex) = dst.vmul {
        let other_used = dst.vadd.map_or(0, |a| op_const_used_h16(&a))
            | dst.vlut.map_or(0, |a| op_const_used_h16(&a));
        if let Some((merged, merged_const)) =
            try_merge_vec_op(&ex, &op_b, dst.inline_const, constants, all_used_h16, other_used)
        {
            let mut trial = dst.clone();
            trial.vmul = Some(merged);
            trial.inline_const = merged_const;
            if trial.quadwords() <= 4 {
                *dst = trial;
                return true;
            }
        }
    }
    if let Some(ex) = dst.vadd {
        let other_used = dst.vmul.map_or(0, |a| op_const_used_h16(&a))
            | dst.vlut.map_or(0, |a| op_const_used_h16(&a));
        if let Some((merged, merged_const)) =
            try_merge_vec_op(&ex, &op_b, dst.inline_const, constants, all_used_h16, other_used)
        {
            let mut trial = dst.clone();
            trial.vadd = Some(merged);
            trial.inline_const = merged_const;
            if trial.quadwords() <= 4 {
                *dst = trial;
                return true;
            }
        }
    }

    // 2. Otherwise choose an available execution unit in `dst` (`Fmov` can run on VMUL or VADD).
    let target_unit = if op_b.op == AluOp::Fmov {
        if dst.vmul.is_none() {
            AluUnit::Vmul
        } else if dst.vadd.is_none() {
            AluUnit::Vadd
        } else {
            return false;
        }
    } else {
        match op_b.unit {
            AluUnit::Vmul | AluUnit::Smul if dst.vmul.is_none() => AluUnit::Vmul,
            AluUnit::Vadd | AluUnit::Sadd if dst.vadd.is_none() => AluUnit::Vadd,
            AluUnit::Vlut if dst.vlut.is_none() => AluUnit::Vlut,
            _ => return false,
        }
    };

    let Some(merged_const) =
        remap_inline_const_lanes(dst.inline_const, all_used_h16, &mut op_b, constants)
    else {
        return false;
    };

    op_b.unit = target_unit;
    let mut trial = dst.clone();
    match target_unit {
        AluUnit::Vmul | AluUnit::Smul => trial.vmul = Some(op_b),
        AluUnit::Vadd | AluUnit::Sadd => trial.vadd = Some(op_b),
        AluUnit::Vlut => trial.vlut = Some(op_b),
    }
    trial.inline_const = merged_const;
    if trial.quadwords() > 4 {
        return false;
    }
    *dst = trial;
    true
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LaneMask {
    /// 16 work registers × 8 × 16-bit half-lanes = 128 bits.
    work: u128,
    /// Special registers `r24..=r31` × 8 × 16-bit half-lanes = 64 bits (`r26..=r31` tracked).
    special: u64,
}

impl LaneMask {
    fn insert_h16(&mut self, r: u8, mask8: u8) {
        if mask8 == 0 {
            return;
        }
        match r {
            0..=15 => self.work |= u128::from(mask8) << (8 * r),
            26..=31 => self.special |= u64::from(mask8) << (8 * (r - 24)),
            _ => {}
        }
    }

    fn insert_f32(&mut self, r: u8, mask4: u8) {
        self.insert_h16(r, expand_mask4_to_h16(mask4));
    }

    fn visit(self, mut f: impl FnMut(usize)) {
        let mut w = self.work;
        while w != 0 {
            f(w.trailing_zeros() as usize);
            w &= w - 1;
        }
        let mut s = self.special;
        while s != 0 {
            f(128 + s.trailing_zeros() as usize);
            s &= s - 1;
        }
    }
}

fn alu_masks(a: &AluBundle) -> (LaneMask, LaneMask) {
    let (mut reads, mut writes) = (LaneMask::default(), LaneMask::default());
    for op in [a.vmul, a.vadd, a.vlut].into_iter().flatten() {
        writes.insert_h16(op.dst, alu_write_h16(&op));
        if op.src1 != reg::INLINE_CONST {
            reads.insert_h16(op.src1, alu_src_read_h16(&op, op.swizzle1, op.mod1));
        }
        if op.src2 != reg::INLINE_CONST {
            reads.insert_h16(op.src2, alu_src_read_h16(&op, op.swizzle2, op.mod2));
        }
    }
    (reads, writes)
}

fn ldst_masks(w: LdstWord) -> (LaneMask, LaneMask) {
    let (mut reads, mut writes) = (LaneMask::default(), LaneMask::default());
    match w.op {
        LdstOp::Nop => {}
        LdstOp::StVary32 | LdstOp::StVary16 => {
            for lane in 0..4 {
                if w.mask4 & (1 << lane) != 0 {
                    reads.insert_f32(w.reg, 1 << w.swizzle.lane(lane));
                }
            }
        }
        _ => writes.insert_f32(w.reg, w.mask4),
    }
    (reads, writes)
}

fn work_load(w: LdstWord) -> bool {
    w.reg < reg::WORK_MAX && !matches!(w.op, LdstOp::Nop | LdstOp::StVary32 | LdstOp::StVary16)
}

/// Prove that every fragment written has alpha exactly 1.0. Trace the required
/// work-register words backwards through plain moves. At a control-flow split
/// both successors must hold. Unknown producers or loops keep blending enabled.
pub fn opaque_writeouts(code: &[(usize, BundleTag, Bundle)]) -> bool {
    let mut entry = vec![0u64; code.len()];
    let mut needed = 0u64;
    let mut wrote = false;
    for (i, &(off, tag, ref bundle)) in code.iter().enumerate().rev() {
        match bundle {
            Bundle::Tex(_) => {} // Texture results are outside the work registers.
            Bundle::Ldst(ld) => for w in [ld.op0, ld.op1] {
                if work_load(w) && needed & (u64::from(w.mask4) << (4 * w.reg)) != 0 { return false; }
            }
            Bundle::Alu(a) => {
                if let Some(b) = a.branch {
                    match b.op {
                        BranchOp::WriteOut => {
                            // A retry must reproduce the same r0 from an unchanged source.
                            let Some(mov) = a.vmul else { return false };
                            if !tag.is_writeout() || b.cond != BranchCond::Always || b.dest_tag != tag
                                || b.offset != -(a.quadwords() as i32) || mov.dst != 0 || mov.src2 == 0
                                || mov.mask != WriteMask(0xbf) || a.vadd.is_some() || a.vlut.is_some() {
                                return false;
                            }
                            wrote = true;
                            needed = 1 << 3;
                        }
                        BranchOp::Discard => {
                            if b.cond == BranchCond::Always { needed = 0; }
                        }
                        BranchOp::Jump => {
                            let Some(dest) = (off + tag.byte_len()).checked_add_signed(b.offset as isize * 16) else { return false };
                            let Ok(j) = code.binary_search_by_key(&dest, |b| b.0) else { return false };
                            if j <= i || code[j].1 != b.dest_tag { return false; }
                            if b.cond == BranchCond::Always { needed = 0; }
                            needed |= entry[j];
                        }
                    }
                }
                let mut writes = 0;
                let mut reads = 0;
                for op in [a.vmul, a.vadd, a.vlut].into_iter().flatten() {
                    if op.dst >= reg::WORK_MAX { continue; }
                    let shift = 4 * op.dst;
                    let mask = WriteMask(alu_write_h16(&op)).to_mask4();
                    let relevant = needed & (u64::from(mask) << shift);
                    if relevant == 0 { continue; }
                    if op.op != AluOp::Fmov || op.reg_mode != RegMode::Bits32 || op.dest_override != DestOverride::None
                        || op.mod2 != SrcMod::NONE || op.outmod != OutMod::None || writes & relevant != 0
                        || (!a.is_writeout() && op.mask.0 != expand_mask4_to_h16(mask)) {
                        return false;
                    }
                    writes |= relevant;
                    for lane in 0..4 {
                        if relevant & (1 << (shift + lane)) == 0 { continue; }
                        let src = op.swizzle2.lane(lane);
                        if op.src2 < reg::WORK_MAX {
                            reads |= 1 << (4 * op.src2 + src);
                        } else if op.src2 != reg::INLINE_CONST
                            || a.inline_const.is_none_or(|c| c[src as usize] != 1.0f32.to_bits()) {
                            return false;
                        }
                    }
                }
                // Independent units all read the state before this bundle.
                needed = (needed & !writes) | reads;
            }
        }
        entry[i] = needed;
    }
    wrote && needed == 0
}

/// Rematerialization can put the same input word back into an untouched lane.
/// Track exact contents before scheduling, when each load still has its own bundle.
fn prune_reloads(raw: &mut Vec<RawItem>) {
    let mut known = [[None; 4]; reg::WORK_MAX as usize];
    raw.retain_mut(|item| {
        match item {
            RawItem::Bundle(Bundle::Ldst(l)) if work_load(l.op0) && l.op1.op == LdstOp::Nop => {
                let w = &mut l.op0;
                for lane in 0..4 {
                    if w.mask4 & (1 << lane) == 0 { continue; }
                    let key = (w.op, w.index, w.offset, w.interp, w.swizzle.lane(lane));
                    if known[w.reg as usize][lane as usize].replace(key) == Some(key) {
                        w.mask4 &= !(1 << lane);
                    }
                }
                return w.mask4 != 0;
            }
            RawItem::Bundle(Bundle::Alu(a)) if a.branch.is_none() => {
                for op in [a.vmul, a.vadd, a.vlut].into_iter().flatten() {
                    let Some(words) = known.get_mut(op.dst as usize) else { continue };
                    let written = alu_write_h16(&op);
                    for (i, word) in words.iter_mut().enumerate() {
                        if written & (3 << (2 * i)) != 0 { *word = None; }
                    }
                }
            }
            RawItem::Bundle(Bundle::Tex(_)) => {}
            _ => known.fill([None; 4]),
        }
        true
    });
}

/// Independent destinations can use the two load slots. For the same destination,
/// combine disjoint words of the same source into one masked, swizzled load (§7.3).
fn merge_loads(a: &LdstBundle, b: &LdstBundle) -> Option<LdstBundle> {
    let next = b.op0;
    if b.op1.op != LdstOp::Nop || !work_load(next) || !work_load(a.op0)
        || (a.op1.op != LdstOp::Nop && !work_load(a.op1)) {
        return None;
    }
    let mut joined = *a;
    let w = if a.op0.reg == next.reg {
        &mut joined.op0
    } else if a.op1.op == LdstOp::Nop {
        return Some(LdstBundle::pair(a.op0, next));
    } else {
        &mut joined.op1
    };
    if w.mask4 & next.mask4 != 0
        || *w != (LdstWord { mask4: w.mask4, swizzle: w.swizzle, ..next }) {
        return None;
    }
    w.swizzle = merge_swizzle(w.swizzle, w.mask4, next.swizzle, next.mask4);
    w.mask4 |= next.mask4;
    Some(joined)
}

enum SchedPayload {
    Single(Bundle),
    FusedStVary { prep_r27: AluBundle, store: LdstBundle },
}

struct SchedNode {
    payload: SchedPayload,
    reads: LaneMask,
    writes: LaneMask,
    barrier: bool,
}

impl SchedNode {
    fn new(payload: SchedPayload) -> Self {
        // `r26` (bits 16..24) and `r27` (bits 24..32) in `LaneMask::special` are 1-bundle pipeline regs.
        const PIPE_R26_R27_MASK: u64 = 0xFFFF_0000;
        let (reads, writes, barrier) = match &payload {
            SchedPayload::FusedStVary { prep_r27, .. } => {
                let (mut r, mut w) = alu_masks(prep_r27);
                r.insert_f32(reg::LDST_DATA, 15);
                w.insert_f32(reg::LDST_DATA, 15);
                (r, w, prep_r27.branch.is_some())
            }
            SchedPayload::Single(Bundle::Alu(a)) => {
                let (r, w) = alu_masks(a);
                (r, w, a.branch.is_some() || w.special & PIPE_R26_R27_MASK != 0)
            }
            SchedPayload::Single(Bundle::Ldst(l)) => {
                let (mut r, mut w) = ldst_masks(l.op0);
                let (r1, w1) = ldst_masks(l.op1);
                r.work |= r1.work;
                r.special |= r1.special;
                w.work |= w1.work;
                w.special |= w1.special;
                let is_store = matches!(l.op0.op, LdstOp::StVary32 | LdstOp::StVary16)
                    || matches!(l.op1.op, LdstOp::StVary32 | LdstOp::StVary16);
                (r, w, is_store || w.special & PIPE_R26_R27_MASK != 0)
            }
            SchedPayload::Single(Bundle::Tex(t)) => {
                let (mut r, mut w) = (LaneMask::default(), LaneMask::default());
                r.insert_f32(t.in_reg, 15);
                w.insert_f32(t.out_reg, 15);
                (r, w, false)
            }
        };
        Self { payload, reads, writes, barrier }
    }

    fn emit(self, out: &mut Vec<RawItem>) {
        match self.payload {
            SchedPayload::Single(b) => out.push(RawItem::Bundle(b)),
            SchedPayload::FusedStVary { prep_r27, store } => {
                out.push(RawItem::Bundle(Bundle::Alu(prep_r27)));
                out.push(RawItem::Bundle(Bundle::Ldst(store)));
            }
        }
    }
}

fn schedule_window(window: &mut Vec<SchedNode>, out: &mut Vec<RawItem>) {
    if window.len() < 2 {
        for node in window.drain(..) { node.emit(out); }
        return;
    }
    let n = window.len();
    let mut succ = vec![Vec::new(); n];
    let mut incoming = vec![0usize; n];
    let mut writer = [None; 192];
    let mut readers: [Vec<usize>; 192] = core::array::from_fn(|_| Vec::new());
    let mut linked = vec![usize::MAX; n];
    for (i, node) in window.iter().enumerate() {
        let mut edge = |from: usize| {
            if linked[from] != i {
                linked[from] = i;
                succ[from].push(i);
                incoming[i] += 1;
            }
        };
        node.reads.visit(|l| { if let Some(w) = writer[l] { edge(w); } });
        node.writes.visit(|l| {
            if let Some(w) = writer[l].replace(i) { edge(w); }
            for r in readers[l].drain(..) { edge(r); }
        });
        node.reads.visit(|l| { if writer[l] != Some(i) { readers[l].push(i); } });
    }
    let mut height = vec![1; n];
    for i in (0..n).rev() {
        height[i] = 1 + succ[i].iter().map(|&s| height[s]).max().unwrap_or(0);
    }

    // Among ready nodes prefer one that fills the current bundle, then the
    // longest path to the exit. Original order breaks equal priority ties.
    let mut nodes: Vec<_> = window.drain(..).map(Some).collect();
    let mut ready: Vec<usize> = (0..n).filter(|&i| incoming[i] == 0).collect();
    let mut open: Option<Bundle> = None;
    while !ready.is_empty() {
        let mut best = 0;
        let mut best_key = None;
        let mut merged = None;
        for (slot, &i) in ready.iter().enumerate() {
            let trial = match (&open, &nodes[i].as_ref().unwrap().payload) {
                (Some(Bundle::Alu(prev)), SchedPayload::Single(Bundle::Alu(a))) => {
                    let mut joined = prev.clone();
                    try_merge_alu_bundle(&mut joined, a).then_some(Bundle::Alu(joined))
                }
                (Some(Bundle::Ldst(prev)), SchedPayload::Single(Bundle::Ldst(l))) =>
                    merge_loads(prev, l).map(Bundle::Ldst),
                _ => None,
            };
            let key = (trial.is_some(), height[i], core::cmp::Reverse(i));
            if best_key.is_none_or(|k| key > k) {
                best = slot;
                best_key = Some(key);
                merged = trial;
            }
        }
        let i = ready.swap_remove(best);
        let node = nodes[i].take().unwrap();
        open = merged.or_else(|| match &node.payload {
            SchedPayload::Single(b) => Some(b.clone()),
            _ => None,
        });
        node.emit(out);
        for &s in &succ[i] {
            incoming[s] -= 1;
            if incoming[s] == 0 { ready.push(s); }
        }
    }
}

fn list_schedule(raw: Vec<RawItem>) -> Vec<RawItem> {
    let mut out = Vec::with_capacity(raw.len());
    let mut window = Vec::new();
    let mut iter = raw.into_iter().peekable();
    while let Some(item) = iter.next() {
        let RawItem::Bundle(b) = item else {
            schedule_window(&mut window, &mut out);
            out.push(item);
            continue;
        };
        let payload = match b {
            Bundle::Alu(a) if [a.vmul, a.vadd, a.vlut].into_iter().flatten().any(|op| op.dst == reg::LDST_DATA)
                && matches!(iter.peek(), Some(RawItem::Bundle(Bundle::Ldst(l))) if
                    matches!(l.op0.op, LdstOp::StVary32 | LdstOp::StVary16)
                    && l.op0.reg == reg::LDST_DATA && l.op1.op == LdstOp::Nop) => {
                let Some(RawItem::Bundle(Bundle::Ldst(store))) = iter.next() else { unreachable!() };
                SchedPayload::FusedStVary { prep_r27: a, store }
            }
            _ => SchedPayload::Single(b),
        };
        let node = SchedNode::new(payload);
        if node.barrier {
            schedule_window(&mut window, &mut out);
            node.emit(&mut out);
        } else { window.push(node); }
    }
    schedule_window(&mut window, &mut out);
    out
}

fn coalesce_raw_bundles(raw: Vec<RawItem>, pair_ldst: bool) -> Vec<RawItem> {
    let mut out: Vec<RawItem> = Vec::with_capacity(raw.len());
    for item in raw {
        match item {
            RawItem::Bundle(Bundle::Ldst(next_ls)) if pair_ldst => {
                if let Some(RawItem::Bundle(Bundle::Ldst(prev_ls))) = out.last_mut() {
                    if let Some(joined) = merge_loads(prev_ls, &next_ls) {
                        *prev_ls = joined;
                        continue;
                    }
                }
                out.push(RawItem::Bundle(Bundle::Ldst(next_ls)));
            }
            RawItem::Bundle(Bundle::Alu(next_alu)) => {
                if let Some(RawItem::Bundle(Bundle::Alu(prev_alu))) = out.last_mut() {
                    if try_merge_alu_bundle(prev_alu, &next_alu) {
                        continue;
                    }
                }
                out.push(RawItem::Bundle(Bundle::Alu(next_alu)));
            }
            other => out.push(other),
        }
    }
    out
}

fn mov_phys(d: PhysLane, s: PhysLane) -> VectorAlu {
    match (d.prec, s.prec) {
        (MirPrecision::F32, MirPrecision::F32) => mov_lane(d.reg, d.lane, s.reg, s.lane),
        (MirPrecision::F16, MirPrecision::F16) => VectorAlu {
            unit: AluUnit::Vmul,
            op: AluOp::Fmov,
            reg_mode: RegMode::Bits16,
            dest_override: DestOverride::None,
            dst: d.reg,
            src1: reg::UNUSED,
            src2: s.reg,
            has_inline_const: false,
            mask: WriteMask(1u8 << d.lane),
            swizzle1: Swizzle::XYZW,
            swizzle2: Swizzle::splat(s.lane4()),
            mod1: SrcMod::NONE,
            mod2: src_f16_mod(SrcMod::NONE, d.is_upper_half(), s.is_upper_half()),
            outmod: OutMod::None,
        },
        (MirPrecision::F32, MirPrecision::F16) => VectorAlu {
            unit: AluUnit::Vmul,
            op: AluOp::Fmov,
            reg_mode: RegMode::Bits32,
            dest_override: DestOverride::None,
            dst: d.reg,
            src1: reg::UNUSED,
            src2: s.reg,
            has_inline_const: false,
            mask: WriteMask::single_lane(d.lane),
            swizzle1: Swizzle::XYZW,
            swizzle2: Swizzle::splat(s.lane4()),
            mod1: SrcMod::NONE,
            mod2: SrcMod::widen(false, false, s.is_upper_half()),
            outmod: OutMod::None,
        },
        (MirPrecision::F16, MirPrecision::F32) => VectorAlu {
            unit: AluUnit::Vmul,
            op: AluOp::Fmov,
            reg_mode: RegMode::Bits32,
            dest_override: dest_ov(d),
            dst: d.reg,
            src1: reg::UNUSED,
            src2: s.reg,
            has_inline_const: false,
            mask: WriteMask::single_lane(d.lane4()),
            swizzle1: Swizzle::XYZW,
            swizzle2: Swizzle::splat(s.lane),
            mod1: SrcMod::NONE,
            mod2: SrcMod::NONE,
            outmod: OutMod::None,
        },
    }
}

fn mov_lane(dst_reg: u8, dst_lane: u8, src_reg: u8, src_lane: u8) -> VectorAlu {
    VectorAlu {
        unit: AluUnit::Vmul,
        op: AluOp::Fmov,
        reg_mode: RegMode::Bits32,
        dest_override: DestOverride::None,
        dst: dst_reg,
        src1: reg::UNUSED,
        src2: src_reg,
        has_inline_const: false,
        mask: WriteMask::single_lane(dst_lane),
        swizzle1: Swizzle::XYZW,
        swizzle2: Swizzle::splat(src_lane),
        mod1: SrcMod::NONE,
        mod2: SrcMod::NONE,
        outmod: OutMod::None,
    }
}

fn mov_vec4(dst_reg: u8, src_reg: u8, swiz: Swizzle) -> VectorAlu {
    VectorAlu {
        unit: AluUnit::Vmul,
        op: AluOp::Fmov,
        reg_mode: RegMode::Bits32,
        dest_override: DestOverride::None,
        dst: dst_reg,
        src1: reg::UNUSED,
        src2: src_reg,
        has_inline_const: false,
        mask: WriteMask::XYZW,
        swizzle1: Swizzle::XYZW,
        swizzle2: swiz,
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

/// Group 32-bit lane copies sharing a register, `mod2`, and `dest_override` into a masked vector move.
fn move_lanes_ext(
    out: &mut Vec<RawItem>,
    dst: u8,
    dest_override: DestOverride,
    src: u8,
    mod2: SrcMod,
    pairs: &[(u8, u8)],
) {
    let mut sw = [0; 4];
    let mut mask = WriteMask::NONE;
    for &(d, s) in pairs {
        mask.0 |= WriteMask::single_lane(d).0;
        sw[d as usize] = s;
    }
    let mut op = mov_vec4(dst, src, Swizzle::lanes(sw[0], sw[1], sw[2], sw[3]));
    op.mask = mask;
    op.dest_override = dest_override;
    op.mod2 = mod2;
    let zero = src == reg::INLINE_CONST;
    op.has_inline_const = zero;
    out.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(op, zero.then_some([0; 4])))));
}

/// Unpack 32-bit `src_reg` (e.g. `TEX_IO_0`) into `dsts`, narrowing `F16` targets for free via `DestOverride`.
fn emit_unpack_reg(out: &mut Vec<RawItem>, src_reg: u8, dsts: [Option<VReg>; 4], map: &[PhysLane]) {
    let mut left = mask4_of(&dsts);
    while left != 0 {
        let first_p = map[dsts[left.trailing_zeros() as usize].unwrap().0 as usize];
        let key = (first_p.reg, dest_ov(first_p));
        let mut pairs = [(0u8, 0u8); 4];
        let mut count = 0usize;
        for (src, v) in dsts.iter().enumerate() {
            if let Some(p) = v
                .map(|v| map[v.0 as usize])
                .filter(|p| (p.reg, dest_ov(*p)) == key)
            {
                pairs[count] = (p.lane4(), src as u8);
                count += 1;
                left &= !(1 << src);
            }
        }
        move_lanes_ext(out, key.0, key.1, src_reg, SrcMod::NONE, &pairs[..count]);
    }
}

/// Pack up to 4 sources (`F32` or `F16`, widening `F16` via `half=true`) into 32-bit `dst_reg`.
fn emit_pack_reg(out: &mut Vec<RawItem>, dst_reg: u8, srcs: [Option<VReg>; 4], map: &[PhysLane]) {
    let srcs = srcs.map(|v| {
        v.map_or(
            PhysLane { reg: reg::INLINE_CONST, lane: 0, prec: MirPrecision::F32 },
            |v| map[v.0 as usize],
        )
    });
    let mut left = 15u8;
    while left != 0 {
        // If `dst_reg` is also a 32-bit source, consume its old lanes first before overwriting.
        let pick_idx = (0..4)
            .find(|&l| left & (1 << l) != 0 && srcs[l].reg == dst_reg)
            .unwrap_or_else(|| left.trailing_zeros() as usize);
        let p0 = srcs[pick_idx];
        let key = (p0.reg, p0.prec, p0.is_upper_half());
        let mod2 = src_widen_mod(SrcMod::NONE, p0);
        let mut pairs = [(0u8, 0u8); 4];
        let mut count = 0usize;
        let snapshot = left;
        for (d, p) in srcs.iter().enumerate() {
            if snapshot & (1 << d) != 0 && (p.reg, p.prec, p.is_upper_half()) == key {
                left &= !(1 << d);
                if p.prec != MirPrecision::F32 || p.reg != dst_reg || p.lane as usize != d {
                    pairs[count] = (d as u8, p.lane4());
                    count += 1;
                }
            }
        }
        if count != 0 {
            move_lanes_ext(out, dst_reg, DestOverride::None, key.0, mod2, &pairs[..count]);
        }
    }
}

/// Pack up to 4 sources (`F16` or `F32`) into half-register `(dst_reg, dst_upper)` for `ST_VARY_16`.
fn emit_pack_f16_half(
    out: &mut Vec<RawItem>,
    dst_reg: u8,
    dst_upper: bool,
    srcs: [Option<VReg>; 4],
    map: &[PhysLane],
) {
    let base_lane = if dst_upper { 4u8 } else { 0u8 };
    for (l, opt) in srcs.into_iter().enumerate() {
        let d = PhysLane { reg: dst_reg, lane: base_lane + l as u8, prec: MirPrecision::F16 };
        if let Some(v) = opt {
            let s = map[v.0 as usize];
            if d != s {
                out.push(RawItem::Bundle(Bundle::Alu(AluBundle::single(mov_phys(d, s), None))));
            }
        }
    }
}

fn live_intervals<'a>(prog: &MirProg, ops: impl Iterator<Item = &'a MirOp> + Clone) -> (Vec<usize>, Vec<usize>, usize) {
    let n = prog.next_vreg as usize;
    let mut first = vec![usize::MAX; n];
    let mut last = vec![0usize; n];
    let mut label_pos = vec![0usize; prog.next_label as usize];

    for (idx, op) in ops.clone().enumerate() {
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
    for (idx, op) in ops.clone().enumerate() {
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

    (first, last, back_edges.len())
}

fn interval_peak_half_lanes(ops: usize, prog: &MirProg, first: &[usize], last: &[usize]) -> usize {
    let mut delta = vec![0isize; ops + 1];
    for (v, (&start, &end)) in first.iter().zip(last).enumerate() {
        if start != usize::MAX {
            let w: isize = if prog.prec(VReg(v as u32)) == MirPrecision::F16 { 1 } else { 2 };
            delta[start] += w;
            delta[end + 1] -= w;
        }
    }
    let mut live = 0isize;
    delta.into_iter().map(|d| { live += d; live }).max().unwrap_or(0) as usize
}

/// Inclusive peak of live half-lanes (`F16` = 1, `F32` = 2) over loop-extended intervals.
pub(crate) fn peak_half_lanes(prog: &MirProg) -> usize {
    let (first, last, _) = live_intervals(prog, prog.ops.iter());
    interval_peak_half_lanes(prog.ops.len(), prog, &first, &last)
}

/// Inclusive peak of loop-extended scalar intervals measured in 32-bit lane equivalents (`ceil(half_lanes / 2)`).
pub fn peak_live_lanes(prog: &MirProg) -> usize {
    peak_half_lanes(prog).div_ceil(2)
}

pub(crate) fn peak_in_order(prog: &MirProg, order: &[usize]) -> usize {
    let (first, last, _) = live_intervals(prog, order.iter().map(|&i| &prog.ops[i]));
    interval_peak_half_lanes(order.len(), prog, &first, &last)
}

pub(crate) fn alu_sig(prog: &MirProg, op: &MirOp) -> Option<(u32, VReg)> {
    let p = |v: VReg| prog.prec(v) as u32;
    match *op {
        MirOp::Unary { op: u, dst, src, mod1, outmod } => Some((
            ((u as u32) << 4)
                | ((mod1.float_bits() as u32) << 2)
                | (outmod as u32)
                | (p(dst) << 16)
                | (p(src) << 17),
            dst,
        )),
        MirOp::Binary { op: b, dst, a, b: rhs, mod_a, mod_b, outmod } => Some((
            0x1000
                | ((b as u32) << 4)
                | ((mod_a.float_bits() as u32) << 2)
                | (mod_b.float_bits() as u32)
                | ((outmod as u32) << 14)
                | (p(dst) << 16)
                | (p(a) << 17)
                | (p(rhs) << 18),
            dst,
        )),
        MirOp::BinaryImm { op: b, dst, a, mod_a, outmod, .. } => Some((
            0x2000
                | ((b as u32) << 4)
                | ((mod_a.float_bits() as u32) << 2)
                | (outmod as u32)
                | (p(dst) << 16)
                | (p(a) << 17),
            dst,
        )),
        MirOp::Fma { dst, a, b, mod_a, mod_b, mod_c, outmod, c } => {
            let imm_bits = u32::from(matches!(c, FmaSrc::Imm(_))) | (u32::from(matches!(b, FmaSrc::Imm(_))) << 1);
            Some((
                0x4000
                    | (imm_bits << 10)
                    | ((mod_a.float_bits() as u32) << 6)
                    | ((mod_b.float_bits() as u32) << 4)
                    | ((mod_c.float_bits() as u32) << 2)
                    | (outmod as u32)
                    | (p(dst) << 16)
                    | (p(a) << 17)
                    | (p(b.reg().unwrap_or(dst)) << 18)
                    | (p(c.reg().unwrap_or(dst)) << 19),
                dst,
            ))
        }
        _ => None,
    }
}

fn can_simd8_alu(prog: &MirProg, op: &MirOp) -> bool {
    let f16 = |v: VReg| prog.prec(v) == MirPrecision::F16;
    match *op {
        MirOp::Unary { op: u, dst, src, .. } => f16(dst) && u.supports_f16() && (f16(src) || u == AluOp::Inot),
        MirOp::Binary { op: b, dst, a, b: rhs, .. } => {
            f16(dst)
                && b.supports_f16()
                && ((f16(a) && f16(rhs))
                    || (matches!(b, AluOp::Iand | AluOp::Ior | AluOp::Ixor) && (f16(a) || f16(rhs))))
        }
        MirOp::BinaryImm { op: b, dst, a, .. } => f16(dst) && f16(a) && b.supports_f16(),
        MirOp::Fma { dst, a, b, c, .. } => {
            f16(dst) && f16(a) && [b, c].into_iter().filter_map(FmaSrc::reg).all(f16)
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupKind {
    /// 2..=4 `F32` lanes targeting the same 128-bit work reg `r`.
    Vec4F32 { need: u8 },
    /// 1..=4 `F16` lanes targeting the same 64-bit half-reg `hr` (`align32_mask != 0` for `LD_VARY_16`).
    HalfRegF16 { need: u8, align32_mask: u8 },
    /// 5..=8 `F16` lanes targeting the same 128-bit work reg `r` (`lo` + `hi` for 8-wide SIMD).
    Vec8F16 { need: u8 },
}

#[inline]
fn free_f32_lanes_in_reg(free_mask: u128, r: u8) -> u8 {
    let b = ((free_mask >> (r * 8)) & 0xFF) as u8;
    let mut m = 0u8;
    if (b & 0x03) == 0x03 { m |= 1; }
    if (b & 0x0C) == 0x0C { m |= 2; }
    if (b & 0x30) == 0x30 { m |= 4; }
    if (b & 0xC0) == 0xC0 { m |= 8; }
    m
}

#[inline]
fn any_free_f32_slot(free_mask: u128) -> Option<u8> {
    const EVEN_MASK: u128 = 0x5555_5555_5555_5555_5555_5555_5555_5555;
    let pairs = free_mask & (free_mask >> 1) & EVEN_MASK;
    if pairs == 0 {
        None
    } else {
        Some((pairs.trailing_zeros() / 2) as u8)
    }
}

#[inline]
fn pick_ungrouped_f16_slot(
    free_mask: u128,
    half_regs: u32,
    reserved_mask: u128,
    max_regs: u8,
) -> Option<u8> {
    if free_mask == 0 {
        return None;
    }
    const EVEN_MASK: u128 = 0x5555_5555_5555_5555_5555_5555_5555_5555;
    const ODD_MASK: u128 = 0xAAAA_AAAA_AAAA_AAAA_AAAA_AAAA_AAAA_AAAA;
    let try_from = |cand: u128| -> Option<u8> {
        if cand == 0 {
            return None;
        }
        // 1. Buddy-packing: fill a half-occupied 32-bit word first so `F32` aligned pairs never fragment!
        let buddy_even = cand & !(free_mask >> 1) & EVEN_MASK;
        let buddy_odd = cand & !(free_mask << 1) & ODD_MASK;
        let buddy = buddy_even | buddy_odd;
        if buddy != 0 {
            return Some(buddy.trailing_zeros() as u8);
        }
        // 2. Next prefer a 64-bit half-reg that already holds `F16` values (keeping `F32` regs intact).
        for hr in 0..(max_regs * 2) {
            if (half_regs >> hr) & 1 != 0 {
                let hmask = ((cand >> (hr * 4)) & 0xF) as u8;
                if hmask != 0 {
                    return Some(hr * 4 + hmask.trailing_zeros() as u8);
                }
            }
        }
        // 3. Fallback: lowest free half-lane in candidate set.
        Some(cand.trailing_zeros() as u8)
    };
    // Avoid stealing lanes from an open multi-lane affinity group unless register pressure forces it.
    try_from(free_mask & !reserved_mask).or_else(|| try_from(free_mask))
}

struct Allocation {
    map: Vec<PhysLane>,
    regs: u8,
    first: Vec<usize>,
    last: Vec<usize>,
    /// Occupied physical half-lanes including both inputs and outputs of each op.
    live_at: Vec<u128>,
}

impl Allocation {
    fn peak(&self) -> usize {
        self.live_at.iter().map(|m| m.count_ones() as usize).max().unwrap_or(0).div_ceil(2)
    }
}

/// Split lifetimes at definitions and unconditional transfers in an acyclic
/// program. All successors have been visited by the time a branch is reached.
/// Both arms still use the same physical lane for a value live at their join.
fn branch_ranges(prog: &MirProg) -> Vec<Vec<(usize, usize)>> {
    let mut ranges = vec![Vec::new(); prog.next_vreg as usize];
    let mut labels: Vec<Vec<usize>> = vec![Vec::new(); prog.next_label as usize];
    let mut ends = std::collections::BTreeMap::<usize, usize>::new();
    for (i, op) in prog.ops.iter().enumerate().rev() {
        if matches!(op, MirOp::Jump(_) | MirOp::Discard | MirOp::FragWriteOut { .. }) {
            for (v, end) in core::mem::take(&mut ends) {
                ranges[v].push((i + 1, end));
            }
        }
        match *op {
            MirOp::Label(l) => labels[l.0 as usize].extend(ends.keys().copied()),
            MirOp::BranchIf { target, .. } | MirOp::Jump(target) => {
                for &v in &labels[target.0 as usize] { ends.entry(v).or_insert(i); }
            }
            _ => {}
        }
        visit_defs(op, |v| {
            let k = v.0 as usize;
            ranges[k].push((i, ends.remove(&k).unwrap_or(i)));
        });
        visit_uses(op, |v| { ends.entry(v.0 as usize).or_insert(i); });
    }
    for (v, end) in ends { ranges[v].push((0, end)); }
    ranges
}

/// Linear-scan liveness allocator over Midgard's 128 × 16-bit half-lanes (`r0.h0..r15.h7`),
/// where `F32` values occupy aligned pairs `(2k, 2k+1)` and `F16` values occupy single half-lanes
/// with buddy-packing, 64-bit `hr` affinity, and 128-bit 8-wide `F16` SIMD affinity.
///
/// Handles loops conservatively by extending any value live across a backward branch to the
/// end of that loop so loop-carried variables are never clobbered.
fn allocate_lanes(prog: &MirProg) -> Result<Allocation, String> {
    let n = prog.next_vreg as usize;
    let (first, last, back_edges) = live_intervals(prog, prog.ops.iter());

    let mut vec_group = vec![u32::MAX; n];
    let mut pref_lane = vec![0u8; n];
    let mut group_kind: Vec<GroupKind> = Vec::new();

    let add_f32_group = |vec_group: &mut [u32],
                         pref_lane: &mut [u8],
                         group_kind: &mut Vec<GroupKind>,
                         lanes: [Option<VReg>; 4]| {
        let count = lanes.into_iter().flatten().count();
        if count < 2 {
            return;
        }
        if lanes
            .into_iter()
            .flatten()
            .any(|v| prog.prec(v) != MirPrecision::F32 || vec_group[v.0 as usize] != u32::MAX)
        {
            return;
        }
        let gid = group_kind.len() as u32;
        group_kind.push(GroupKind::Vec4F32 { need: count as u8 });
        for (l, opt) in lanes.into_iter().enumerate() {
            if let Some(v) = opt {
                vec_group[v.0 as usize] = gid;
                pref_lane[v.0 as usize] = l as u8;
            }
        }
    };

    let add_f16_hr_group = |vec_group: &mut [u32],
                            pref_lane: &mut [u8],
                            group_kind: &mut Vec<GroupKind>,
                            lanes: [Option<VReg>; 4],
                            align32_mask: u8| {
        let count = lanes.into_iter().flatten().count();
        if count == 0 || (align32_mask == 0 && count < 2) {
            return;
        }
        if lanes
            .into_iter()
            .flatten()
            .any(|v| prog.prec(v) != MirPrecision::F16 || vec_group[v.0 as usize] != u32::MAX)
        {
            return;
        }
        let need = if align32_mask != 0 {
            align32_mask.count_ones() as u8
        } else {
            count as u8
        };
        let gid = group_kind.len() as u32;
        group_kind.push(GroupKind::HalfRegF16 { need, align32_mask });
        for (l, opt) in lanes.into_iter().enumerate() {
            if let Some(v) = opt {
                vec_group[v.0 as usize] = gid;
                pref_lane[v.0 as usize] = l as u8;
            }
        }
    };

    // 1. Group load & texture destinations.
    for op in &prog.ops {
        match *op {
            MirOp::LoadUboVec4 { dsts, .. }
            | MirOp::LoadAttrVec4 { dsts, .. }
            | MirOp::LoadFragCoord { dsts } => {
                add_f32_group(&mut vec_group, &mut pref_lane, &mut group_kind, dsts);
            }
            MirOp::LoadVaryVec4 { dsts, prec: MirPrecision::F32, .. } => {
                add_f32_group(&mut vec_group, &mut pref_lane, &mut group_kind, dsts);
            }
            MirOp::LoadVaryVec4 { dsts, prec: MirPrecision::F16, .. } => {
                let mut align32_mask = 0u8;
                if dsts[0].is_some() || dsts[1].is_some() {
                    align32_mask |= 0x3;
                }
                if dsts[2].is_some() || dsts[3].is_some() {
                    align32_mask |= 0xC;
                }
                add_f16_hr_group(&mut vec_group, &mut pref_lane, &mut group_kind, dsts, align32_mask);
            }
            MirOp::TexSample { dsts, .. } => {
                if dsts.into_iter().flatten().all(|v| prog.prec(v) == MirPrecision::F16) {
                    add_f16_hr_group(&mut vec_group, &mut pref_lane, &mut group_kind, dsts, 0);
                } else {
                    add_f32_group(&mut vec_group, &mut pref_lane, &mut group_kind, dsts);
                }
            }
            _ => {}
        }
    }

    // 2. Group `StoreVaryVec4` / `FragWriteOut` sources before generic ALU runs so epilogue
    //    `ST_VARY_16` / `writeout_from_f16` packs all 4 output lanes into one half-reg (1 bundle!).
    for op in &prog.ops {
        match *op {
            MirOp::StoreVaryVec4 { srcs, .. } | MirOp::FragWriteOut { rgba: srcs } => {
                if srcs.into_iter().flatten().all(|v| prog.prec(v) == MirPrecision::F16) {
                    add_f16_hr_group(&mut vec_group, &mut pref_lane, &mut group_kind, srcs, 0);
                } else {
                    add_f32_group(&mut vec_group, &mut pref_lane, &mut group_kind, srcs);
                }
            }
            _ => {}
        }
    }

    // 3. Group consecutive independent runs of identical-signature SIMD ALU ops:
    //    - 2..=4 for `F32` (or narrowing `Bits32`),
    //    - 2..=4 (`HalfRegF16`) or 5..=8 (`Vec8F16`) for pure `Bits16` ops!
    let mut i = 0usize;
    while i < prog.ops.len() {
        if let Some((sig, d0)) = alu_sig(prog, &prog.ops[i]) {
            if vec_group[d0.0 as usize] == u32::MAX {
                let is_f16 = prog.prec(d0) == MirPrecision::F16;
                let max_k = if can_simd8_alu(prog, &prog.ops[i]) { 8usize } else { 4usize };
                let mut lanes = [None; 8];
                lanes[0] = Some(d0);
                let mut k = 1usize;
                while k < max_k && i + k < prog.ops.len() {
                    if let Some((s2, dk)) = alu_sig(prog, &prog.ops[i + k]) {
                        let mut reads_earlier = false;
                        visit_uses(&prog.ops[i + k], |u| {
                            if lanes[..k].iter().any(|&p| p == Some(u)) {
                                reads_earlier = true;
                            }
                        });
                        if s2 == sig
                            && !reads_earlier
                            && vec_group[dk.0 as usize] == u32::MAX
                            && !lanes[..k].iter().any(|&p| p == Some(dk))
                        {
                            lanes[k] = Some(dk);
                            k += 1;
                            continue;
                        }
                    }
                    break;
                }
                if k >= 2 {
                    let gid = group_kind.len() as u32;
                    let kind = if !is_f16 {
                        GroupKind::Vec4F32 { need: k as u8 }
                    } else if k >= 5 {
                        GroupKind::Vec8F16 { need: k as u8 }
                    } else {
                        GroupKind::HalfRegF16 { need: k as u8, align32_mask: 0 }
                    };
                    group_kind.push(kind);
                    for (l, opt) in lanes[..k].iter().enumerate() {
                        if let Some(v) = *opt {
                            vec_group[v.0 as usize] = gid;
                            pref_lane[v.0 as usize] = l as u8;
                        }
                    }
                    i += k;
                    continue;
                }
            }
        }
        i += 1;
    }

    // Build sorted list of live virtual registers.
    let mut order: Vec<usize> = (0..n).filter(|&k| first[k] != usize::MAX).collect();
    order.sort_by_key(|&k| (first[k], last[k]));
    let mut group_live_count = vec![0u8; group_kind.len()];
    for &v in &order {
        let g = vec_group[v];
        if g != u32::MAX {
            group_live_count[g as usize] += 1;
        }
    }

    let try_alloc = |max_regs: u8, split: &[Vec<(usize, usize)>]| {
        let max_h16 = usize::from(max_regs) * 8;
        let available = if max_h16 >= 128 { u128::MAX } else { (1u128 << max_h16) - 1 };
        let mut live_at = vec![0u128; prog.ops.len()];
        let mut half_regs = vec![0u32; prog.ops.len()];
        let mut retiring = vec![0u128; prog.ops.len()];
        let mut group_target: Vec<Option<u8>> = vec![None; group_kind.len()];
        let mut group_rem = group_live_count.clone();
        let mut hr_open = [0u16; 32];
        let mut reg_open = [0u16; 16];
        let mut reserved_mask = 0u128;
        let mut map = vec![PhysLane::from_f32_slot(0); n];
        let mut max_reg = 0u8;

        for &v in &order {
            // The register file bounds how many live spans cross an op.
            // Count source and destination endpoints separately.
            let prec = prog.prec(VReg(v as u32));
            let full = [(first[v], last[v])];
            let spans = split.get(v).map_or(full.as_slice(), Vec::as_slice);
            let mut free_mask = available;
            let mut half_busy = 0u32;
            for &(start, end) in spans {
                let mut initial = live_at[start];
                // One ALU bundle reads its sources before writing its
                // single result, including a product forwarded through r24.
                if let MirOp::Mov { dst, .. } | MirOp::Unary { dst, .. }
                     | MirOp::Binary { dst, .. } | MirOp::BinaryImm { dst, .. }
                     | MirOp::Fma { dst, .. } = prog.ops[start]
                {
                    if dst.0 as usize == v { initial &= !retiring[start]; }
                }
                free_mask &= !initial;
                for &mask in &live_at[start + 1..end + 1] { free_mask &= !mask; }
                if prec == MirPrecision::F16 {
                    for &mask in &half_regs[start..=end] { half_busy |= mask; }
                }
            }
            if free_mask == 0 {
                return None;
            }

            let gid = vec_group[v];
            let pl_phys = if prec == MirPrecision::F32 {
                let mut chosen: Option<u8> = None; // s32 in 0..64
                if gid != u32::MAX {
                    if let GroupKind::Vec4F32 { need } = group_kind[gid as usize] {
                        let pl = pref_lane[v] & 3;
                        if let Some(r) = group_target[gid as usize] {
                            let rmask = free_f32_lanes_in_reg(free_mask, r);
                            if (rmask & (1u8 << pl)) != 0 {
                                chosen = Some(r * 4 + pl);
                            } else if rmask != 0 {
                                chosen = Some(r * 4 + rmask.trailing_zeros() as u8);
                            }
                        } else {
                            let need = u32::from(need);
                            for r in 0..max_regs {
                                let rmask = free_f32_lanes_in_reg(free_mask, r);
                                if rmask.count_ones() >= need && (rmask & (1u8 << pl)) != 0 {
                                    chosen = Some(r * 4 + pl);
                                    break;
                                }
                            }
                            if chosen.is_none() {
                                for r in 0..max_regs {
                                    let rmask = free_f32_lanes_in_reg(free_mask, r);
                                    if rmask.count_ones() >= need {
                                        chosen = Some(r * 4 + rmask.trailing_zeros() as u8);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                let s32 = match chosen {
                    Some(s) => s,
                    None => any_free_f32_slot(free_mask & !reserved_mask)
                        .or_else(|| any_free_f32_slot(free_mask))?,
                };
                if gid != u32::MAX {
                    let g = gid as usize;
                    let newly_opened = group_target[g].is_none();
                    let target = *group_target[g].get_or_insert(s32 / 4);
                    group_rem[g] -= 1;
                    if newly_opened && group_rem[g] > 0 {
                        reg_open[target as usize] += 1;
                        reserved_mask |= 0xFFu128 << (target * 8);
                    } else if !newly_opened && group_rem[g] == 0 {
                        reg_open[target as usize] -= 1;
                        if reg_open[target as usize] == 0 {
                            let lo = target * 2;
                            if hr_open[lo as usize] == 0 {
                                reserved_mask &= !(0xFu128 << (lo * 4));
                            }
                            if hr_open[(lo + 1) as usize] == 0 {
                                reserved_mask &= !(0xFu128 << ((lo + 1) * 4));
                            }
                        }
                    }
                }
                PhysLane::from_f32_slot(s32)
            } else {
                let mut chosen: Option<u8> = None; // s16 in 0..128
                if gid != u32::MAX {
                    match group_kind[gid as usize] {
                        GroupKind::HalfRegF16 { need, align32_mask } => {
                            let pl = pref_lane[v] & 3;
                            if let Some(hr) = group_target[gid as usize] {
                                let hmask = ((free_mask >> (hr * 4)) & 0xF) as u8;
                                if (hmask & (1u8 << pl)) != 0 {
                                    chosen = Some(hr * 4 + pl);
                                } else if align32_mask == 0 && hmask != 0 {
                                    chosen = Some(hr * 4 + hmask.trailing_zeros() as u8);
                                }
                            } else {
                                let need = u32::from(need);
                                for hr in 0..(max_regs * 2) {
                                    let hmask = ((free_mask >> (hr * 4)) & 0xF) as u8;
                                    let ok = if align32_mask != 0 {
                                        (hmask & align32_mask) == align32_mask && (hmask & (1u8 << pl)) != 0
                                    } else {
                                        hmask.count_ones() >= need && (hmask & (1u8 << pl)) != 0
                                    };
                                    if ok {
                                        chosen = Some(hr * 4 + pl);
                                        break;
                                    }
                                }
                                if chosen.is_none() && align32_mask == 0 {
                                    for hr in 0..(max_regs * 2) {
                                        let hmask = ((free_mask >> (hr * 4)) & 0xF) as u8;
                                        if hmask.count_ones() >= need {
                                            chosen = Some(hr * 4 + hmask.trailing_zeros() as u8);
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        GroupKind::Vec8F16 { need } => {
                            let pl = pref_lane[v] & 7;
                            if let Some(r) = group_target[gid as usize] {
                                let rmask = ((free_mask >> (r * 8)) & 0xFF) as u8;
                                if (rmask & (1u8 << pl)) != 0 {
                                    chosen = Some(r * 8 + pl);
                                } else if rmask != 0 {
                                    chosen = Some(r * 8 + rmask.trailing_zeros() as u8);
                                }
                            } else {
                                let need = u32::from(need);
                                for r in 0..max_regs {
                                    let rmask = ((free_mask >> (r * 8)) & 0xFF) as u8;
                                    if rmask.count_ones() >= need && (rmask & (1u8 << pl)) != 0 {
                                        chosen = Some(r * 8 + pl);
                                        break;
                                    }
                                }
                                if chosen.is_none() {
                                    for r in 0..max_regs {
                                        let rmask = ((free_mask >> (r * 8)) & 0xFF) as u8;
                                        if rmask.count_ones() >= need {
                                            chosen = Some(r * 8 + rmask.trailing_zeros() as u8);
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        GroupKind::Vec4F32 { .. } => {}
                    }
                }
                let s16 = match chosen {
                    Some(s) => s,
                    None => pick_ungrouped_f16_slot(free_mask, half_busy, reserved_mask, max_regs)?,
                };
                if gid != u32::MAX {
                    let g = gid as usize;
                    let newly_opened = group_target[g].is_none();
                    let is_hr = matches!(group_kind[g], GroupKind::HalfRegF16 { .. });
                    let target = *group_target[g].get_or_insert(if is_hr { s16 / 4 } else { s16 / 8 });
                    group_rem[g] -= 1;
                    if newly_opened && group_rem[g] > 0 {
                        if is_hr {
                            hr_open[target as usize] += 1;
                            reserved_mask |= 0xFu128 << (target * 4);
                        } else {
                            reg_open[target as usize] += 1;
                            reserved_mask |= 0xFFu128 << (target * 8);
                        }
                    } else if !newly_opened && group_rem[g] == 0 {
                        if is_hr {
                            hr_open[target as usize] -= 1;
                            if hr_open[target as usize] == 0 && reg_open[(target / 2) as usize] == 0 {
                                reserved_mask &= !(0xFu128 << (target * 4));
                            }
                        } else {
                            reg_open[target as usize] -= 1;
                            if reg_open[target as usize] == 0 {
                                let lo = target * 2;
                                if hr_open[lo as usize] == 0 {
                                    reserved_mask &= !(0xFu128 << (lo * 4));
                                }
                                if hr_open[(lo + 1) as usize] == 0 {
                                    reserved_mask &= !(0xFu128 << ((lo + 1) * 4));
                                }
                            }
                        }
                    }
                }
                PhysLane::from_f16_slot(s16)
            };

            let mask = pl_phys.half_mask();
            for &(start, end) in spans {
                for busy in &mut live_at[start..=end] { *busy |= mask; }
                if start < end { retiring[end] |= mask; }
                if prec == MirPrecision::F16 {
                    let bit = 1u32 << pl_phys.half_reg();
                    for busy in &mut half_regs[start..=end] { *busy |= bit; }
                }
            }
            map[v] = pl_phys;
            max_reg = max_reg.max(pl_phys.reg);
        }

        let work_regs = (max_reg + 1).clamp(1, reg::WORK_MAX);
        Some((map, work_regs, live_at))
    };

    let (map, regs, live_at) = try_alloc(4, &[])
        .or_else(|| {
            let ranges = if back_edges == 0 && prog.ops.iter().any(|op| matches!(op, MirOp::BranchIf { .. })) {
                branch_ranges(prog)
            } else {
                Vec::new()
            };
            let compact = if ranges.is_empty() { None } else { try_alloc(4, &ranges) };
            compact.or_else(|| try_alloc(8, &ranges))
                .or_else(|| try_alloc(reg::WORK_MAX - 1, &ranges))
                .or_else(|| try_alloc(reg::WORK_MAX, &ranges))
        })
        .ok_or_else(|| {
            let peak_h = interval_peak_half_lanes(prog.ops.len(), prog, &first, &last);
            format!(
                "Midgard register pressure exceeded 128 live half-lanes (peak_h16={peak_h}, ops={}, back_edges={})",
                prog.ops.len(),
                back_edges,
            )
        })?;
    Ok(Allocation { map, regs, first, last, live_at })
}

fn visit_vregs(op: &MirOp, mut f: impl FnMut(VReg)) {
    match *op {
        MirOp::Label(_) | MirOp::Jump(_) | MirOp::Discard => {}
        MirOp::Const { dst, .. } | MirOp::ReadPushUniform { dst, .. } => f(dst),
        MirOp::Mov { dst, src }
        | MirOp::Unary { dst, src, .. }
        | MirOp::Deriv { dst, src, .. } => {
            f(src);
            f(dst);
        }
        MirOp::BinaryImm { dst, a, .. } => {
            f(a);
            f(dst);
        }
        MirOp::Fma { dst, a, b, c, .. } => {
            f(a);
            for src in [b, c].into_iter().filter_map(FmaSrc::reg) { f(src); }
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
pub(crate) fn dce_mir(prog: &MirProg) -> MirProg {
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
            MirOp::LoadVaryVec4 { mut dsts, vary_index, interp, prec } => {
                for d in &mut dsts {
                    if d.is_some_and(|v| !live_vreg[v.0 as usize]) {
                        *d = None;
                    }
                }
                MirOp::LoadVaryVec4 { dsts, vary_index, interp, prec }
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
        vreg_prec: prog.vreg_prec.clone(),
        uniform_reg_count: prog.uniform_reg_count,
        ubo_count: prog.ubo_count,
        uses_discard: prog.uses_discard,
        reads_fragcoord: prog.reads_fragcoord,
        packed_attributes: prog.packed_attributes.clone(),
    }
}

#[derive(Clone, Copy)]
enum Remat {
    Const(u32),
    PushUniform { vec4_idx: u8, lane: u8 },
    Ubo { ubo_idx: u16, byte_offset: u16, lane: usize },
    Attr { attr_index: u16, lane: usize },
    Vary { vary_index: u16, interp: VaryInterp, prec: MirPrecision, lane: usize },
    FragCoord { lane: usize },
}

use crate::opt::{fold_float_mod, is_commutative_alu, is_float_input_alu};

/// Copy-propagate single-def `Mov`s (precision-safe: never crosses `F32 <-> F16`), fold inline
/// constants directly into `BinaryImm`, and rematerialize pure single-def loads/constants right
/// before each use.
fn optimize_mir(prog: &MirProg, policy: RematPolicy) -> MirProg {
    let nv = prog.next_vreg as usize;
    let mut def_count = vec![0u32; nv];
    let mut first_def = vec![usize::MAX; nv];
    let mut first_use = vec![usize::MAX; nv];
    let mut first_cf = usize::MAX;

    for (idx, op) in prog.ops.iter().enumerate() {
        if first_cf == usize::MAX && matches!(op, MirOp::Label(_) | MirOp::Jump(_) | MirOp::BranchIf { .. }) {
            first_cf = idx;
        }
        visit_uses(op, |v| {
            let k = v.0 as usize;
            if idx < first_use[k] {
                first_use[k] = idx;
            }
        });
        visit_defs(op, |v| {
            let k = v.0 as usize;
            def_count[k] = def_count[k].saturating_add(1);
            if idx < first_def[k] {
                first_def[k] = idx;
            }
        });
    }

    // 1. Identify single-def same-precision copy aliases first so post-alias use counts are exact.
    let mut alias: Vec<Option<VReg>> = vec![None; nv];
    for op in &prog.ops {
        if let MirOp::Mov { dst, src } = *op {
            if def_count[dst.0 as usize] == 1
                && (def_count[src.0 as usize] == 1 || def_count[src.0 as usize] == 0)
                && dst != src
                && prog.prec(dst) == prog.prec(src)
            {
                alias[dst.0 as usize] = Some(src);
            }
        }
    }

    // Resolve transitive alias chains (guarded against any cycle).
    let resolve = |mut v: VReg| -> VReg {
        for _ in 0..32 {
            if let Some(next) = alias[v.0 as usize] {
                if next == v {
                    break;
                }
                v = next;
            } else {
                break;
            }
        }
        v
    };

    // Count real post-alias uses of each root vreg (ignoring skipped `Mov` aliases).
    let mut use_count = vec![0u32; nv];
    for op in &prog.ops {
        if let MirOp::Mov { dst, .. } = *op {
            if alias[dst.0 as usize].is_some() {
                continue;
            }
        }
        visit_uses(op, |v| {
            let root = resolve(v);
            use_count[root.0 as usize] = use_count[root.0 as usize].saturating_add(1);
        });
    }

    // 2. Identify rematerializable sources (`Const` & `PushUniform` always; memory/varying loads
    //    governed by `RematPolicy` so Tier 0 preserves whole 4-lane vector loads!).
    let mut remat: Vec<Option<Remat>> = vec![None; nv];
    let should_remat_vec4 = |dsts: [Option<VReg>; 4]| -> bool {
        match policy {
            RematPolicy::KeepAllLoads => false,
            RematPolicy::KeepMultiUseLoads => !dsts
                .into_iter()
                .flatten()
                .any(|v| def_count[v.0 as usize] == 1 && use_count[v.0 as usize] >= 2),
            RematPolicy::PerBlock | RematPolicy::RematAllLoads => true,
        }
    };

    for op in &prog.ops {
        match *op {
            MirOp::Const { dst, bits } if def_count[dst.0 as usize] == 1 => {
                remat[dst.0 as usize] = Some(Remat::Const(bits));
            }
            MirOp::ReadPushUniform { dst, vec4_idx, lane } if def_count[dst.0 as usize] == 1 => {
                remat[dst.0 as usize] = Some(Remat::PushUniform { vec4_idx, lane });
            }
            MirOp::LoadUboVec4 { dsts, ubo_idx, byte_offset } if should_remat_vec4(dsts) => {
                for (lane, d) in dsts.into_iter().enumerate() {
                    if let Some(v) = d {
                        if def_count[v.0 as usize] == 1 {
                            remat[v.0 as usize] = Some(Remat::Ubo { ubo_idx, byte_offset, lane });
                        }
                    }
                }
            }
            MirOp::LoadAttrVec4 { dsts, attr_index } if should_remat_vec4(dsts) => {
                for (lane, d) in dsts.into_iter().enumerate() {
                    if let Some(v) = d {
                        if def_count[v.0 as usize] == 1 {
                            remat[v.0 as usize] = Some(Remat::Attr { attr_index, lane });
                        }
                    }
                }
            }
            MirOp::LoadVaryVec4 { dsts, vary_index, interp, prec } if should_remat_vec4(dsts) => {
                for (lane, d) in dsts.into_iter().enumerate() {
                    if let Some(v) = d {
                        if def_count[v.0 as usize] == 1 {
                            remat[v.0 as usize] = Some(Remat::Vary { vary_index, interp, prec, lane });
                        }
                    }
                }
            }
            MirOp::LoadFragCoord { dsts } if should_remat_vec4(dsts) => {
                for (lane, d) in dsts.into_iter().enumerate() {
                    if let Some(v) = d {
                        if def_count[v.0 as usize] == 1 {
                            remat[v.0 as usize] = Some(Remat::FragCoord { lane });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Any vreg read with zero definitions gets zero-initialized as a rematerializable constant.
    for k in 0..nv {
        if def_count[k] == 0 && first_use[k] != usize::MAX {
            remat[k] = Some(Remat::Const(0));
        }
    }

    let mut out = MirProg {
        ops: Vec::with_capacity(prog.ops.len() + 32),
        next_vreg: prog.next_vreg,
        next_label: prog.next_label,
        vreg_prec: prog.vreg_prec.clone(),
        uniform_reg_count: prog.uniform_reg_count,
        ubo_count: prog.ubo_count,
        uses_discard: prog.uses_discard,
        reads_fragcoord: prog.reads_fragcoord,
        packed_attributes: prog.packed_attributes.clone(),
    };

    // Guard any non-remat vreg that is genuinely read before its first write.
    let mut needs_zero_before_cf: Vec<VReg> = Vec::new();
    for k in 0..nv {
        if first_use[k] == usize::MAX || remat[k].is_some() || alias[k].is_some() {
            continue;
        }
        if first_use[k] < first_def[k] {
            needs_zero_before_cf.push(VReg(k as u32));
        }
    }

    let mut emitted_cf_zeros = false;
    for (idx, op) in prog.ops.iter().enumerate() {
        if !emitted_cf_zeros && (idx == first_cf || (first_cf == usize::MAX && idx == 0)) {
            emitted_cf_zeros = true;
            for &v in &needs_zero_before_cf {
                out.ops.push(MirOp::Const { dst: v, bits: 0 });
            }
        }

        // Skip original pure definitions that are fully rematerialized or copy-propagated.
        let skip = match *op {
            MirOp::Const { dst, .. } | MirOp::ReadPushUniform { dst, .. } => {
                remat[dst.0 as usize].is_some()
            }
            MirOp::Mov { dst, .. } => alias[dst.0 as usize].is_some(),
            MirOp::LoadUboVec4 { dsts, .. }
            | MirOp::LoadAttrVec4 { dsts, .. }
            | MirOp::LoadVaryVec4 { dsts, .. }
            | MirOp::LoadFragCoord { dsts } => {
                dsts.into_iter().flatten().all(|d| remat[d.0 as usize].is_some())
            }
            _ => false,
        };
        if skip {
            continue;
        }

        // Rematerialize any pure operand right before this op, preserving `prec(root)`.
        let mut local_remat: Vec<(VReg, VReg)> = Vec::new();
        let mut rewrite = |v: VReg| -> VReg {
            let root = resolve(v);
            if let Some(r) = remat[root.0 as usize] {
                if let Some(&(_, fresh)) = local_remat.iter().find(|&&(orig, _)| orig == root) {
                    return fresh;
                }
                let fresh = out.vreg_with_prec(prog.prec(root));
                match r {
                    Remat::Const(bits) => out.ops.push(MirOp::Const { dst: fresh, bits }),
                    Remat::PushUniform { vec4_idx, lane } => {
                        out.ops.push(MirOp::ReadPushUniform { dst: fresh, vec4_idx, lane });
                    }
                    Remat::Ubo { ubo_idx, byte_offset, lane } => {
                        let mut dsts = [None; 4];
                        dsts[lane] = Some(fresh);
                        out.ops.push(MirOp::LoadUboVec4 { dsts, ubo_idx, byte_offset });
                    }
                    Remat::Attr { attr_index, lane } => {
                        let mut dsts = [None; 4];
                        dsts[lane] = Some(fresh);
                        out.ops.push(MirOp::LoadAttrVec4 { dsts, attr_index });
                    }
                    Remat::Vary { vary_index, interp, prec, lane } => {
                        let mut dsts = [None; 4];
                        dsts[lane] = Some(fresh);
                        out.ops.push(MirOp::LoadVaryVec4 { dsts, vary_index, interp, prec });
                    }
                    Remat::FragCoord { lane } => {
                        let mut dsts = [None; 4];
                        dsts[lane] = Some(fresh);
                        out.ops.push(MirOp::LoadFragCoord { dsts });
                    }
                }
                local_remat.push((root, fresh));
                fresh
            } else {
                root
            }
        };

        let rewritten = match *op {
            MirOp::Mov { dst, src } => MirOp::Mov { dst, src: rewrite(src) },
            MirOp::Unary { op: u, dst, src, mod1, outmod } => {
                MirOp::Unary { op: u, dst, src: rewrite(src), mod1, outmod }
            }
            MirOp::Binary { op: b, dst, a, b: rhs, mod_a, mod_b, outmod } => {
                // Fold single-def `Const` operands directly into Midgard's `r26` inline constant
                // (`BinaryImm`), never silently narrowing an `F32` const into a `Bits16` op!
                let ra = resolve(a);
                let rb = resolve(rhs);
                let can_fold_imm = |other: VReg, imm_v: VReg| -> bool {
                    !(prog.prec(dst) == MirPrecision::F16
                        && prog.prec(other) == MirPrecision::F16
                        && b.supports_f16()
                        && prog.prec(imm_v) == MirPrecision::F32)
                };
                if let Some(Remat::Const(bits)) = remat[rb.0 as usize] {
                    if can_fold_imm(ra, rb) && (mod_b == SrcMod::NONE || is_float_input_alu(b)) {
                        let imm_bits = if is_float_input_alu(b) { fold_float_mod(bits, mod_b) } else { bits };
                        let a_rew = rewrite(a);
                        MirOp::BinaryImm { op: b, dst, a: a_rew, mod_a, imm_bits, outmod }
                    } else {
                        let a_rew = rewrite(a);
                        let rhs_rew = rewrite(rhs);
                        MirOp::Binary { op: b, dst, a: a_rew, b: rhs_rew, mod_a, mod_b, outmod }
                    }
                } else if matches!(b, AluOp::Flt | AluOp::Fle)
                    && matches!(remat[ra.0 as usize], Some(Remat::Const(_)))
                {
                    // c < x and -x < -c agree even for signed zeros and unordered
                    // operands. Keep the constant on the inline side of the compare.
                    let Some(Remat::Const(bits)) = remat[ra.0 as usize] else { unreachable!() };
                    let imm_bits = fold_float_mod(bits, mod_a) ^ 0x8000_0000;
                    let mod_a = SrcMod { neg: !mod_b.neg, ..mod_b };
                    MirOp::BinaryImm { op: b, dst, a: rewrite(rhs), mod_a, imm_bits, outmod }
                } else if is_commutative_alu(b)
                    && can_fold_imm(rb, ra)
                    && matches!(remat[ra.0 as usize], Some(Remat::Const(_)))
                    && (mod_a == SrcMod::NONE || is_float_input_alu(b))
                {
                    let Some(Remat::Const(bits)) = remat[ra.0 as usize] else { unreachable!() };
                    let imm_bits = if is_float_input_alu(b) { fold_float_mod(bits, mod_a) } else { bits };
                    let rhs_rew = rewrite(rhs);
                    MirOp::BinaryImm { op: b, dst, a: rhs_rew, mod_a: mod_b, imm_bits, outmod }
                } else {
                    let a_rew = rewrite(a);
                    let rhs_rew = rewrite(rhs);
                    MirOp::Binary { op: b, dst, a: a_rew, b: rhs_rew, mod_a, mod_b, outmod }
                }
            }
            MirOp::BinaryImm { op: b, dst, a, mod_a, imm_bits, outmod } => {
                MirOp::BinaryImm { op: b, dst, a: rewrite(a), mod_a, imm_bits, outmod }
            }
            MirOp::Fma { dst, a, b, mod_a, mod_b, c, mod_c, outmod } => {
                let a = rewrite(a);
                let b = b.map(&mut rewrite);
                let c = c.map(&mut rewrite);
                MirOp::Fma { dst, a, b, mod_a, mod_b, c, mod_c, outmod }
            }
            MirOp::Select { dst, cond, a, b } => {
                let cond = rewrite(cond);
                let a = rewrite(a);
                let b = rewrite(b);
                MirOp::Select { dst, cond, a, b }
            }
            MirOp::Deriv { dy, dst, src } => MirOp::Deriv { dy, dst, src: rewrite(src) },
            MirOp::StoreVaryVec4 { mut srcs, vary_index, prec } => {
                for s in &mut srcs {
                    if let Some(v) = s {
                        *v = rewrite(*v);
                    }
                }
                MirOp::StoreVaryVec4 { srcs, vary_index, prec }
            }
            MirOp::FragWriteOut { mut rgba } => {
                for s in &mut rgba {
                    if let Some(v) = s {
                        *v = rewrite(*v);
                    }
                }
                MirOp::FragWriteOut { rgba }
            }
            MirOp::TexSample { op: to, vertex_stage, texture_idx, sampler_idx, coord_x, coord_y, extra, dsts } => {
                let coord_x = rewrite(coord_x);
                let coord_y = rewrite(coord_y);
                let extra = extra.map(&mut rewrite);
                MirOp::TexSample { op: to, vertex_stage, texture_idx, sampler_idx, coord_x, coord_y, extra, dsts }
            }
            MirOp::BranchIf { cond, jump_if_zero, target } => {
                MirOp::BranchIf { cond: rewrite(cond), jump_if_zero, target }
            }
            ref other => other.clone(),
        };
        out.ops.push(rewritten);
    }

    // Hoist StoreVaryVec4 at the epilogue up to right after the latest def of its sources when
    // there is no control flow in the vertex shader, freeing output varying lanes immediately!
    if first_cf == usize::MAX {
        let mut last_write = vec![0usize; out.next_vreg as usize];
        for (i, op) in out.ops.iter().enumerate() {
            visit_defs(op, |v| last_write[v.0 as usize] = i);
        }
        let mut stores: Vec<(usize, MirOp)> = Vec::new();
        let mut body: Vec<MirOp> = Vec::with_capacity(out.ops.len());
        let orig_ops = core::mem::take(&mut out.ops);
        for op in orig_ops {
            if let MirOp::StoreVaryVec4 { srcs, .. } = op {
                let pos = srcs.into_iter().flatten().map(|v| last_write[v.0 as usize]).max().unwrap_or(0);
                stores.push((pos, op));
            } else {
                body.push(op);
            }
        }
        if !stores.is_empty() {
            let mut merged = Vec::with_capacity(body.len() + stores.len());
            for (i, op) in body.into_iter().enumerate() {
                merged.push(op);
                let mut j = 0;
                while j < stores.len() {
                    if stores[j].0 == i {
                        merged.push(stores.remove(j).1);
                    } else {
                        j += 1;
                    }
                }
            }
            for (_, op) in stores {
                merged.push(op);
            }
            out.ops = merged;
        } else {
            out.ops = body;
        }
    }

    out
}

pub(crate) fn visit_defs(op: &MirOp, mut f: impl FnMut(VReg)) {
    match *op {
        MirOp::Const { dst, .. }
        | MirOp::Mov { dst, .. }
        | MirOp::ReadPushUniform { dst, .. }
        | MirOp::Unary { dst, .. }
        | MirOp::Binary { dst, .. }
        | MirOp::BinaryImm { dst, .. }
        | MirOp::Fma { dst, .. }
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

pub(crate) fn visit_uses(op: &MirOp, mut f: impl FnMut(VReg)) {
    match *op {
        MirOp::Mov { src, .. }
        | MirOp::Unary { src, .. }
        | MirOp::Deriv { src, .. } => f(src),
        MirOp::BinaryImm { a, .. } => f(a),
        MirOp::Binary { a, b, .. } => {
            f(a);
            f(b);
        }
        MirOp::Fma { a, b, c, .. } => {
            f(a);
            for src in [b, c].into_iter().filter_map(FmaSrc::reg) { f(src); }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn alu(op: AluOp, dst: u8, a: u8, b: u8, mask: WriteMask) -> VectorAlu {
        VectorAlu {
            unit: op.preferred_unit(), op, reg_mode: RegMode::Bits32,
            dest_override: DestOverride::None, dst, src1: a, src2: b, mask,
            has_inline_const: b == reg::INLINE_CONST,
            swizzle1: Swizzle::XYZW, swizzle2: Swizzle::XYZW,
            mod1: SrcMod::NONE, mod2: SrcMod::NONE, outmod: OutMod::None,
        }
    }

    fn alu16(op: AluOp, dst: u8, a: u8, b: u8, mask: u8) -> VectorAlu {
        VectorAlu {
            unit: op.preferred_unit(), op, reg_mode: RegMode::Bits16,
            dest_override: DestOverride::None, dst, src1: a, src2: b, mask: WriteMask(mask),
            has_inline_const: b == reg::INLINE_CONST,
            swizzle1: Swizzle::XYZW, swizzle2: Swizzle::XYZW,
            mod1: SrcMod::NONE, mod2: SrcMod::NONE, outmod: OutMod::None,
        }
    }

    #[test]
    fn both_forwarding_units_keep_their_literals_when_r26_fills() {
        let pair = |lane: u8, scale: u32, bias: u32| {
            let mask = WriteMask::single_lane(lane);
            let mut mul = alu(AluOp::Fmul, reg::PIPE_VMUL, 0, reg::INLINE_CONST, mask);
            let mut add = alu(AluOp::Fadd, 1, reg::PIPE_VMUL, reg::INLINE_CONST, mask);
            mul.swizzle2 = Swizzle::XXXX;
            add.swizzle2 = Swizzle::splat(1);
            AluBundle {
                vmul: Some(mul), vadd: Some(add), vlut: None, branch: None,
                inline_const: Some([scale, bias, 0, 0]),
            }
        };
        let mut group = pair(0, 11, 12);
        assert!(try_merge_alu_bundle(&mut group, &pair(1, 21, 22)));
        let full = group.clone();
        assert!(!try_merge_alu_bundle(&mut group, &pair(2, 22, 32)));
        assert_eq!(group, full);
        assert!(try_merge_alu_bundle(&mut group, &pair(2, 22, 11)));
        assert!(try_merge_alu_bundle(&mut group, &pair(3, 12, 21)));
        let values = group.inline_const.unwrap();
        let unpack = |op: VectorAlu| [0, 1, 2, 3].map(|i| values[op.swizzle2.lane(i) as usize]);
        assert_eq!(unpack(group.vmul.unwrap()), [11, 21, 22, 12]);
        assert_eq!(unpack(group.vadd.unwrap()), [12, 22, 11, 21]);
    }

    #[test]
    fn vlut_can_share_a_forwarded_multiply_and_add_in_either_order() {
        let pair = AluBundle {
            vmul: Some(alu(AluOp::Fmul, reg::PIPE_VMUL, 0, 1, WriteMask::X)),
            vadd: Some(alu(AluOp::Fadd, 2, reg::PIPE_VMUL, reg::INLINE_CONST, WriteMask::X)),
            vlut: None,
            inline_const: Some([7, 0, 0, 0]),
            branch: None,
        };
        for (src, dst, mask, ok) in [
            (3, 4, WriteMask::X, true),
            (2, 4, WriteMask::X, false),
            (3, 0, WriteMask::X, false),
            (3, 1, WriteMask::X, false),
            (3, 2, WriteMask::X, false),
            (2, 0, WriteMask::Y, true),
        ] {
            let lut = AluBundle::single(alu(AluOp::Frcp, dst, src, src, mask), None);
            for (first, second) in [(&pair, &lut), (&lut, &pair)] {
                let mut joined = first.clone();
                assert_eq!(try_merge_alu_bundle(&mut joined, second), ok);
                if ok {
                    assert_eq!(joined, AluBundle { vlut: lut.vlut, ..pair.clone() });
                    assert!(joined.quadwords() <= 4);
                } else {
                    assert_eq!(joined, *first);
                }
            }
        }
    }

    #[test]
    fn merge_remaps_inline_consts_per_active_lane() {
        let chunk = |mask, sw, constants| {
            let mut op = alu(AluOp::Fadd, 1, 0, reg::INLINE_CONST, mask);
            op.swizzle2 = sw;
            AluBundle::single(op, Some(constants))
        };
        let xy = chunk(WriteMask::XY, Swizzle::XYZW, [11, 22, 0, 0]);
        let zw = chunk(WriteMask(0xf0), Swizzle::XYZW, [0, 0, 22, 33]);
        let mut simd = xy.clone();
        assert!(try_merge_alu_bundle(&mut simd, &zw));
        assert_eq!(simd.inline_const, Some([11, 22, 33, 0]));
        assert_eq!(simd.vadd.unwrap().swizzle2, Swizzle::lanes(0, 1, 1, 2));
        let mut vliw = AluBundle::single(alu(AluOp::Fmul, 2, 0, 0, WriteMask::XY), None);
        assert!(try_merge_alu_bundle(&mut vliw, &zw));
        let sw = vliw.vadd.unwrap().swizzle2;
        let c = vliw.inline_const.unwrap();
        assert_eq!([c[sw.lane(2) as usize], c[sw.lane(3) as usize]], [22, 33]);
        let fma = |mut b: AluBundle| {
            let a = b.vadd.as_mut().unwrap();
            a.src1 = reg::PIPE_VMUL;
            b.vmul = Some(alu(AluOp::Fmul, reg::PIPE_VMUL, 2, 3, a.mask));
            b
        };
        let mut f = fma(xy);
        let g = fma(chunk(WriteMask(0xf0), Swizzle::lanes(0, 0, 0, 1), [33, 44, 0, 0]));
        assert!(try_merge_fma_simd(&mut f, &g));
        assert_eq!(f.inline_const, Some([11, 22, 33, 44]));
        assert_eq!(f.vadd.unwrap().swizzle2, Swizzle::XYZW);
        let mut full = chunk(WriteMask::XYZW, Swizzle::XYZW, [11, 22, 33, 44]);
        let before = full.clone();
        let mut extra = AluBundle::single(alu(AluOp::Fmul, 2, 0, reg::INLINE_CONST, WriteMask::X), Some([55, 0, 0, 0]));
        assert!(!try_merge_alu_bundle(&mut full, &extra));
        assert_eq!(full, before);
        extra.vmul.as_mut().unwrap().src1 = reg::INLINE_CONST;
        extra.inline_const = Some([11, 0, 0, 0]);
        assert!(!try_merge_alu_bundle(&mut full, &extra));
        assert_eq!(full, before);
    }

    fn single(a: VectorAlu) -> RawItem {
        RawItem::Bundle(Bundle::Alu(AluBundle::single(a, None)))
    }

    fn load(r: u8) -> RawItem {
        RawItem::Bundle(Bundle::Ldst(LdstBundle::single(LdstWord::ld_attr(r, r.into(), 15))))
    }

    #[test]
    fn opaque_alpha_must_be_one_on_every_path_and_after_every_lane_write() {
        let literal = |bits| {
            let v = mov_lane(3, 1, reg::INLINE_CONST, 2);
            Bundle::Alu(AluBundle::single(v, Some([0, 0, bits, 0])))
        };
        let one = literal(1.0f32.to_bits());
        let end = Bundle::Alu(AluBundle::writeout_from(3, Swizzle::lanes(2, 0, 3, 1)));
        let check = |items: &[Bundle]| {
            let mut off = 0;
            let code: Vec<_> = items.iter().map(|b| {
                let item = (off, b.tag(), b.clone());
                off += b.tag().byte_len();
                item
            }).collect();
            opaque_writeouts(&code)
        };
        let jump = |offset| Bundle::Alu(AluBundle {
            branch: Some(BranchExtended { op: BranchOp::Jump, cond: BranchCond::IfFalse, dest_tag: end.tag(), offset }),
            ..AluBundle::empty()
        });
        let skip = jump(one.quadwords() as i32);
        assert!(check(&[one.clone(), end.clone()]));
        assert!(check(&[one.clone(), skip.clone(), one.clone(), end.clone()]));
        assert!(!check(&[skip.clone(), one.clone(), end.clone()]));
        assert!(!check(&[one.clone(), skip, literal(0x3f7f_ffff), end.clone()]));
        assert!(!check(&[one.clone(), jump(-1), end.clone()]));
        let load = |mask| Bundle::Ldst(LdstBundle::single(LdstWord::ld_vary(3, 2, mask, VaryInterp::Flat)));
        assert!(check(&[one.clone(), load(0xd), end.clone()]));
        assert!(!check(&[one.clone(), load(2), end.clone()]));
        let mut half = mov_lane(3, 0, 4, 0);
        half.reg_mode = RegMode::Bits16;
        half.mask = WriteMask(1 << 3);
        assert!(!check(&[one.clone(), Bundle::Alu(AluBundle::single(half, None)), end.clone()]));
        let mut neg = mov_lane(3, 1, 3, 1);
        neg.mod2 = SrcMod::NEG;
        assert!(!check(&[one, Bundle::Alu(AluBundle::single(neg, None)), end]));
        assert!(!check(&[]));
    }

    #[test]
    fn register_tiers_account_for_the_cost_of_repeated_loads() {
        let stage = |r, bundles, loads| PackedStage {
            code_bytes: Vec::new(), first_tag: BundleTag::EndOfShader, work_reg_count: r,
            uniform_reg_count: 0, ubo_count: 0, uses_discard: false, reads_fragcoord: false,
            bundle_count: bundles, ldst_bundle_count: loads, peak_live_lanes: 0,
        };
        for (compact, wide, expected) in [
            (stage(4, 197, 43), stage(8, 138, 9), 8),
            (stage(4, 253, 63), stage(8, 178, 13), 8),
            (stage(4, 154, 16), stage(7, 130, 6), 4),
            (stage(4, 96, 64), stage(8, 98, 1), 4),
            (stage(8, 775, 95), stage(16, 500, 35), 8),
            (stage(8, 8000, 1000), stage(15, 7240, 7), 15),
        ] {
            assert_eq!(PackedStage::prefer(compact.clone(), wide.clone()).work_reg_count, expected);
            assert_eq!(PackedStage::prefer(wide, compact).work_reg_count, expected);
        }
    }

    #[test]
    fn split_inputs_load_each_vector_once_per_path() {
        let mut p = MirProg::default();
        let end = p.label();
        let [x, y, flag] = core::array::from_fn(|_| p.vreg());
        p.push(MirOp::LoadAttrVec4 {
            dsts: [Some(x), Some(y), None, None], attr_index: 1,
        });
        p.push(MirOp::LoadAttrVec4 {
            dsts: [Some(flag), None, None, None], attr_index: 2,
        });
        for i in 0..2 {
            let a = p.vreg();
            p.push(MirOp::Binary {
                op: AluOp::Fadd, dst: a, a: x, b: y, mod_a: SrcMod::NONE, mod_b: SrcMod::NONE, outmod: OutMod::None,
            });
            p.push(MirOp::StoreVaryVec4 {
                srcs: [x, a, y, x].map(Some), vary_index: i, prec: MirPrecision::F32,
            });
            if i == 0 { p.push(MirOp::BranchIf { cond: flag, jump_if_zero: true, target: end }); }
        }
        p.push(MirOp::Label(end));
        let stage = pack_program_with_policy(&p, RematPolicy::PerBlock, true).unwrap();
        let code = decode_stream(stage.first_tag, &stage.code_bytes).unwrap();
        let mut loads = [0; 2];
        let mut path = 0;
        for (_, _, bundle) in code {
            match bundle {
                Bundle::Alu(a) if a.branch.is_some() => path += 1,
                Bundle::Ldst(l) => for w in [l.op0, l.op1] {
                    if w.op == LdstOp::LdAttr32 && w.index == 1 {
                        assert_eq!(w.mask4.count_ones(), 2);
                        loads[path] += 1;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(loads, [1, 1]);
    }

    #[test]
    fn masked_loads_merge_only_for_compatible_sources() {
        let x = LdstWord::ld_vary(3, 5, 1, VaryInterp::Flat);
        let z = LdstWord { swizzle: Swizzle::YYYY, mask4: 4, ..x };
        let other = LdstWord::ld_ubo(4, 0, 16);
        let a = LdstBundle::single(x);
        let b = LdstBundle::single(z);
        let merged = merge_loads(&a, &b).unwrap();
        assert_eq!(merged.op0.mask4, 5);
        assert_eq!((merged.op0.swizzle.lane(0), merged.op0.swizzle.lane(2)), (0, 1));
        assert_eq!(merged.op1, LdstWord::nop());
        for pair in [LdstBundle::pair(x, other), LdstBundle::pair(other, x)] {
            let l = merge_loads(&pair, &b).unwrap();
            assert!([l.op0, l.op1].contains(&merged.op0));
            assert!([l.op0, l.op1].contains(&other));
        }
        for incompatible in [
            x, LdstWord { index: 4, ..z }, LdstWord { interp: VaryInterp::Perspective, ..z },
            LdstWord { op: LdstOp::LdVary16, ..z }, LdstWord::st_vary(reg::LDST_DATA, 1, 4),
        ] {
            assert!(merge_loads(&a, &LdstBundle::single(incompatible)).is_none());
        }
        let lo = LdstBundle::single(LdstWord { mask4: 3, ..other });
        let hi = LdstBundle::single(LdstWord { mask4: 12, offset: 32, ..other });
        assert!(merge_loads(&lo, &hi).is_none());
    }

    #[test]
    fn reloads_respect_half_writes_swizzles_and_control_flow() {
        let mut raw = vec![
            load(0), load(0), single(alu16(AluOp::Fadd, 0, 2, 3, 1 << 5)), load(0),
            RawItem::Bundle(Bundle::Ldst(LdstBundle::single(LdstWord {
                swizzle: Swizzle::lanes(0, 2, 2, 3), ..LdstWord::ld_attr(0, 0, 15)
            }))),
            load(0), RawItem::Label(Label(0)), load(0),
        ];
        prune_reloads(&mut raw);
        let masks: Vec<_> = raw.iter().filter_map(|item| match item {
            RawItem::Bundle(Bundle::Ldst(l)) => Some(l.op0.mask4),
            _ => None,
        }).collect();
        assert_eq!(masks, [15, 4, 2, 2, 15]);
    }

    #[test]
    fn list_scheduler_packs_vmul_vadd_and_ldst_pairs() {
        let raw = vec![load(0), single(alu(AluOp::Fmul, 2, 0, 0, WriteMask::XYZW)),
            load(1), single(alu(AluOp::Fadd, 3, 1, 1, WriteMask::XYZW))];
        let raw = coalesce_raw_bundles(list_schedule(coalesce_raw_bundles(raw, false)), true);
        assert!(matches!(&raw[..], [RawItem::Bundle(Bundle::Ldst(l)), RawItem::Bundle(Bundle::Alu(a))]
            if l.op0.reg != l.op1.reg && l.op1.op == LdstOp::LdAttr32 && a.vmul.is_some() && a.vadd.is_some()));
    }

    #[test]
    fn list_scheduler_preserves_raw_war_waw_hazards() {
        // A swizzled read of r0.y, followed by two writes to that lane. A distinct
        // read of r0.x can travel freely. Both the old and new y reach separate stores.
        let mut old = alu(AluOp::Fadd, 1, 0, 0, WriteMask::X);
        old.swizzle1 = Swizzle::splat(1);
        old.swizzle2 = Swizzle::splat(1);
        let raw = vec![
            load(0), single(old), single(alu(AluOp::Fmul, 0, 2, 3, WriteMask::Y)),
            single(alu(AluOp::Fadd, 4, 0, 0, WriteMask::Y)),
            single(alu(AluOp::Fadd, 0, 2, 3, WriteMask::Y)),
            single(alu(AluOp::Fmul, 5, 0, 0, WriteMask::X)),
            single(mov_vec4(reg::LDST_DATA, 1, Swizzle::XYZW)),
            RawItem::Bundle(Bundle::Ldst(LdstBundle::single(LdstWord::st_vary(27, 0, 15)))),
            single(mov_vec4(reg::LDST_DATA, 0, Swizzle::XYZW)),
            RawItem::Bundle(Bundle::Ldst(LdstBundle::single(LdstWord::st_vary(27, 1, 15)))),
        ];
        let run = |items: &[RawItem]| {
            let mut regs: [[f32; 4]; 32] = core::array::from_fn(|r| core::array::from_fn(|l| (4 * r + l + 1) as f32));
            let mut stored = Vec::new();
            let mut valid = false;
            for item in items {
                match item {
                    RawItem::Bundle(Bundle::Ldst(l)) => {
                        for w in [l.op0, l.op1] {
                            match w.op {
                                LdstOp::LdAttr32 => regs[w.reg as usize] = [3., 7., 11., 13.],
                                LdstOp::StVary32 => {
                                    assert!(valid, "store missed its r27 producer");
                                    stored.push((w.index, regs[27].map(f32::to_bits)));
                                }
                                LdstOp::Nop => {}
                                _ => unreachable!(),
                            }
                        }
                        valid = false;
                    }
                    RawItem::Bundle(Bundle::Alu(a)) => {
                        let pre = regs;
                        valid = false;
                        for op in [a.vmul, a.vadd, a.vlut].into_iter().flatten() {
                            valid |= op.dst == reg::LDST_DATA;
                            for i in 0..4 {
                                if op.mask.to_mask4() & (1 << i) == 0 { continue; }
                                let x = pre[op.src1 as usize][op.swizzle1.lane(i) as usize];
                                let y = pre[op.src2 as usize][op.swizzle2.lane(i) as usize];
                                regs[op.dst as usize][i as usize] = match op.op {
                                    AluOp::Fmov => y, AluOp::Fmul => x * y, AluOp::Fadd => x + y,
                                    _ => unreachable!(),
                                };
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            }
            (regs.map(|r| r.map(f32::to_bits)), stored)
        };
        let reference = run(&raw);
        let scheduled = coalesce_raw_bundles(list_schedule(coalesce_raw_bundles(raw, false)), true);
        assert_eq!(run(&scheduled), reference);
    }

    #[test]
    fn only_a_dying_source_can_supply_the_destination_of_one_alu_bundle() {
        for prec in [MirPrecision::F32, MirPrecision::F16] {
            for later_use in [false, true] {
                let mut p = MirProg::default();
                let count = if prec == MirPrecision::F32 { 16 } else { 32 };
                let mut values: Vec<_> = (0..count).map(|i| {
                    let v = p.vreg_with_prec(prec);
                    p.push(MirOp::Const { dst: v, bits: (i as f32).to_bits() });
                    v
                }).collect();
                let input = values[0];
                let dst = p.vreg_with_prec(prec);
                p.push(MirOp::BinaryImm {
                    op: AluOp::Fadd, dst, a: input, mod_a: SrcMod::NONE,
                    imm_bits: 0.5f32.to_bits(), outmod: OutMod::None,
                });
                values[0] = dst;
                if later_use { values.push(input); }
                for part in values.chunks(4) {
                    p.push(MirOp::StoreVaryVec4 {
                        srcs: core::array::from_fn(|i| part.get(i).copied()), vary_index: 1, prec,
                    });
                }
                let alloc = allocate_lanes(&p).unwrap();
                assert_eq!(alloc.regs, if later_use { 5 } else { 4 });
                assert_eq!(alloc.map[input.0 as usize] == alloc.map[dst.0 as usize], !later_use);
                let width = if prec == MirPrecision::F32 { 2 } else { 1 };
                assert_eq!(alloc.live_at[count].count_ones(), 32 + u32::from(later_use) * width);
            }
        }
    }

    #[test]
    fn exclusive_arms_share_lanes_but_the_join_preserves_live_inputs() {
        let mut p = MirProg::default();
        let other = p.label();
        let join = p.label();
        let cond = p.vreg();
        let carry = p.vreg();
        p.push(MirOp::LoadAttrVec4 { dsts: [Some(cond), Some(carry), None, None], attr_index: 0 });
        p.push(MirOp::BranchIf { cond, jump_if_zero: true, target: other });
        let result: [_; 4] = core::array::from_fn(|_| p.vreg());
        for v in result { p.push(MirOp::Const { dst: v, bits: 0 }); }
        p.push(MirOp::Jump(join));
        p.push(MirOp::Label(other));
        let temp: [_; 15] = core::array::from_fn(|_| {
            let v = p.vreg();
            p.push(MirOp::Const { dst: v, bits: 1.0f32.to_bits() });
            v
        });
        for part in temp.chunks(4) {
            p.push(MirOp::StoreVaryVec4 {
                srcs: core::array::from_fn(|i| part.get(i).copied()), vary_index: 1, prec: MirPrecision::F32,
            });
        }
        for v in result { p.push(MirOp::Const { dst: v, bits: 2.0f32.to_bits() }); }
        p.push(MirOp::Label(join));
        p.push(MirOp::StoreVaryVec4 { srcs: result.map(Some), vary_index: 2, prec: MirPrecision::F32 });
        p.push(MirOp::StoreVaryVec4 {
            srcs: [Some(carry), None, None, None], vary_index: 3, prec: MirPrecision::F32,
        });
        let Allocation { map, regs, .. } = allocate_lanes(&p).unwrap();
        assert_eq!(regs, 4);
        let occupied = |values: &[VReg]| {
            let mut used = map[carry.0 as usize].half_mask();
            for v in values {
                let lanes = map[v.0 as usize].half_mask();
                assert_eq!(used & lanes, 0);
                used |= lanes;
            }
            used
        };
        assert_eq!(occupied(&temp).count_ones(), 32);
        assert_eq!(occupied(&result).count_ones(), 10);
    }

    #[test]
    fn allocates_128_f16_half_lanes_without_fragmenting_f32_pairs() {
        // Part 1: 128 simultaneously live F16 scalars must allocate cleanly into all 16 work regs
        // with zero overlapping half-lanes.
        let mut p128 = MirProg::default();
        let mut f16_vs = Vec::with_capacity(128);
        for i in 0..128u32 {
            let v = p128.vreg_with_prec(MirPrecision::F16);
            p128.push(MirOp::Const { dst: v, bits: (i as f32 * 0.25).to_bits() });
            f16_vs.push(v);
        }
        // Consume every vreg at the end via StoreVaryVec4 so all 128 intervals overlap simultaneously
        // with exact peak = 128 half-lanes (100% of Mali-T860's 16-reg work file!).
        for chunk in f16_vs.chunks(4) {
            p128.push(MirOp::StoreVaryVec4 {
                srcs: [Some(chunk[0]), Some(chunk[1]), Some(chunk[2]), Some(chunk[3])],
                vary_index: 1,
                prec: MirPrecision::F16,
            });
        }
        let Allocation { map: map128, regs: regs128, .. } = allocate_lanes(&p128).expect("128 live F16 half-lanes must fit in 16 regs");
        assert_eq!(regs128, 16);
        let mut used128 = 0u128;
        for &v in &f16_vs {
            let m = map128[v.0 as usize].half_mask();
            assert_eq!(used128 & m, 0, "duplicate F16 half-lane assigned");
            used128 |= m;
        }
        assert_eq!(used128, u128::MAX);

        // Part 2: Interleaved ungrouped F16 + F32 scalars (`64 F16 + 32 F32 = 128` half-lanes!)
        // prove buddy-packing prevents stranding half-occupied 32-bit slots.
        let mut pmix = MirProg::default();
        let mut h_vals = Vec::with_capacity(64);
        let mut f_vals = Vec::with_capacity(32);
        for i in 0..32u32 {
            let h0 = pmix.vreg_with_prec(MirPrecision::F16);
            pmix.push(MirOp::Const { dst: h0, bits: (i as f32).to_bits() });
            h_vals.push(h0);
            let f0 = pmix.vreg();
            pmix.push(MirOp::Const { dst: f0, bits: (i as f32 + 100.0).to_bits() });
            f_vals.push(f0);
            let h1 = pmix.vreg_with_prec(MirPrecision::F16);
            pmix.push(MirOp::Const { dst: h1, bits: (i as f32 + 0.5).to_bits() });
            h_vals.push(h1);
        }
        // Keep all 64 F16 + 32 F32 live simultaneously by consuming them via StoreVaryVec4s.
        for chunk in h_vals.chunks(4) {
            pmix.push(MirOp::StoreVaryVec4 {
                srcs: [Some(chunk[0]), Some(chunk[1]), Some(chunk[2]), Some(chunk[3])],
                vary_index: 1,
                prec: MirPrecision::F16,
            });
        }
        for chunk in f_vals.chunks(4) {
            pmix.push(MirOp::StoreVaryVec4 {
                srcs: [Some(chunk[0]), Some(chunk[1]), Some(chunk[2]), Some(chunk[3])],
                vary_index: 2,
                prec: MirPrecision::F32,
            });
        }
        let Allocation { map: map_mix, regs: regs_mix, .. } =
            allocate_lanes(&pmix).expect("64 F16 + 32 F32 interleaved must pack into 16 regs without fragmentation");
        assert_eq!(regs_mix, 16);
        let mut used_mix = 0u128;
        for &v in h_vals.iter().chain(f_vals.iter()) {
            let pl = map_mix[v.0 as usize];
            let m = pl.half_mask();
            assert_eq!(used_mix & m, 0, "overlapping mixed F16/F32 allocation");
            if pl.prec == MirPrecision::F32 {
                assert_eq!(pl.half_slot() % 2, 0, "F32 lane must be 32-bit aligned");
            }
            used_mix |= m;
        }
        assert_eq!(used_mix, u128::MAX);

        // Part 3: 32 live F16 scalars fit inside Mali's <= 4 work-reg (256 threads/core) tier!
        let mut p32 = MirProg::default();
        let mut s32 = Vec::with_capacity(32);
        for i in 0..32u32 {
            let v = p32.vreg_with_prec(MirPrecision::F16);
            p32.push(MirOp::Const { dst: v, bits: (i as f32 * 0.125).to_bits() });
            s32.push(v);
        }
        for chunk in s32.chunks(4) {
            p32.push(MirOp::StoreVaryVec4 {
                srcs: [Some(chunk[0]), Some(chunk[1]), Some(chunk[2]), Some(chunk[3])],
                vary_index: 1,
                prec: MirPrecision::F16,
            });
        }
        let Allocation { regs: regs32, .. } = allocate_lanes(&p32).expect("32 live F16 must fit in 4 work regs");
        assert_eq!(regs32, 4);
    }

    #[test]
    fn merges_8_wide_f16_simd_and_fma_with_8_inline_consts() {
        let vals = [0.125f32, 0.25, 0.375, 0.5, 0.625, 0.75, 0.875, 1.0];
        let h16s: [u16; 8] = vals.map(f32_to_f16);

        // 1. 8 single-lane Bits16 Fadd ops with 8 distinct f16 inline constants -> 1 8-wide op!
        let mk_add16 = |lane: u8| {
            let mut op = alu16(AluOp::Fadd, 1, 0, reg::INLINE_CONST, 1u8 << lane);
            op.swizzle1 = Swizzle::splat(lane & 3);
            op.swizzle2 = Swizzle::XXXX;
            op.mod2.rep_low = lane >= 4;
            AluBundle::single(op, Some([u32::from(h16s[lane as usize]), 0, 0, 0]))
        };
        let mut simd = mk_add16(0);
        for l in 1..8u8 {
            assert!(try_merge_alu_bundle(&mut simd, &mk_add16(l)), "failed merging lane {l}");
        }
        let vadd = simd.vadd.expect("merged vadd");
        assert_eq!(vadd.reg_mode, RegMode::Bits16);
        assert_eq!(vadd.mask, WriteMask(0xFF));
        assert!(!vadd.mod1.rep_low && !vadd.mod1.rep_high);
        assert!(!vadd.mod2.rep_low && !vadd.mod2.rep_high);
        assert_eq!(vadd.swizzle1, Swizzle::XYZW);
        let c = simd.inline_const.expect("r26 quadword");
        for l in 0..8usize {
            let idx = (l & 4) + vadd.swizzle2.lane((l & 3) as u8) as usize;
            assert_eq!(get_const_h16(&c, idx), h16s[l], "const mismatch on lane {l}");
        }

        // 2. 8 single-lane 1-cycle Bits16 FMAs with 8 distinct f16 inline constants -> 1 8-wide FMA!
        let mk_fma16 = |lane: u8| {
            let mut vm = alu16(AluOp::Fmul, reg::PIPE_VMUL, 0, 3, 1u8 << lane);
            vm.swizzle1 = Swizzle::splat(lane & 3);
            vm.swizzle2 = Swizzle::splat(lane & 3);
            let mut va = alu16(AluOp::Fadd, 2, reg::PIPE_VMUL, reg::INLINE_CONST, 1u8 << lane);
            va.swizzle1 = Swizzle::splat(lane & 3);
            va.swizzle2 = Swizzle::XXXX;
            va.mod2.rep_low = lane >= 4;
            AluBundle {
                vmul: Some(vm),
                vadd: Some(va),
                vlut: None,
                branch: None,
                inline_const: Some([u32::from(h16s[lane as usize]), 0, 0, 0]),
            }
        };
        let mut fma = mk_fma16(0);
        for l in 1..8u8 {
            assert!(try_merge_fma_simd(&mut fma, &mk_fma16(l)), "failed merging FMA lane {l}");
        }
        let fm = fma.vmul.unwrap();
        let fa = fma.vadd.unwrap();
        assert_eq!(fm.mask, WriteMask(0xFF));
        assert_eq!(fa.mask, WriteMask(0xFF));
        assert_eq!(fm.swizzle1, Swizzle::XYZW);
        assert_eq!(fa.swizzle1, Swizzle::XYZW);
        let fc = fma.inline_const.unwrap();
        for l in 0..8usize {
            let idx = (l & 4) + fa.swizzle2.lane((l & 3) as u8) as usize;
            assert_eq!(get_const_h16(&fc, idx), h16s[l], "FMA const mismatch on lane {l}");
        }

        // 3. Mixed Bits32 VMUL (2×f32 consts in r26[0..2]) + 4-wide Bits16 VADD (4×f16 consts in r26[2..4])
        //    must pack into ONE shared r26 quadword via `rep_high = true`!
        let mut mixed = AluBundle::single(
            alu(AluOp::Fmul, 4, 0, reg::INLINE_CONST, WriteMask::XY),
            Some([1.5f32.to_bits(), 2.5f32.to_bits(), 0, 0]),
        );
        let mut add4_lo = alu16(AluOp::Fadd, 5, 1, reg::INLINE_CONST, 0x0F);
        add4_lo.swizzle1 = Swizzle::XYZW;
        add4_lo.swizzle2 = Swizzle::XYZW;
        let add4_bundle = AluBundle::single(
            add4_lo,
            Some([
                u32::from(h16s[0]) | (u32::from(h16s[1]) << 16),
                u32::from(h16s[2]) | (u32::from(h16s[3]) << 16),
                0,
                0,
            ]),
        );
        assert!(try_merge_alu_bundle(&mut mixed, &add4_bundle), "Bits32 + Bits16 must share r26");
        assert!(mixed.vmul.is_some() && mixed.vadd.is_some());
        let mc = mixed.inline_const.unwrap();
        assert_eq!(mc[0], 1.5f32.to_bits());
        assert_eq!(mc[1], 2.5f32.to_bits());
        let mv = mixed.vadd.unwrap();
        assert!(mv.mod2.rep_high && !mv.mod2.rep_low);
        for l in 0..4usize {
            let idx = 4 + mv.swizzle2.lane(l as u8) as usize;
            assert_eq!(get_const_h16(&mc, idx), h16s[l]);
        }
    }

    #[test]
    fn list_scheduler_preserves_lo_hi_half_hazards_in_same_work_reg() {
        // A move widening r0.h5 may co-issue with a write to r0.h1, but depends on a write to r0.h5.
        let widen = mov_phys(PhysLane::from_f32_slot(4), PhysLane::from_f16_slot(5));
        let widen = AluBundle::single(widen, None);
        for (lane, independent) in [(1, true), (5, false)] {
            let write = alu16(AluOp::Fadd, 0, 2, 2, 1 << lane);
            let mut producer = AluBundle::single(write, None);
            assert_eq!(try_merge_alu_bundle(&mut producer, &widen), independent, "write to r0.h{lane}");
        }

        // Exercises RAW, WAR, and WAW hazards between `r0.lo` (`h0..h3`) and `r0.hi` (`h4..h7`)
        // in the SAME 128-bit work reg `r0`, plus independent lo/hi bundling and `StVary16` fusion!
        let mut read_hi_to_r1_lo = alu16(AluOp::Fadd, 1, 0, 0, 0x0F);
        read_hi_to_r1_lo.mod1.rep_high = true;
        read_hi_to_r1_lo.mod2.rep_high = true;

        let write_r0_hi = alu16(AluOp::Fmul, 0, 2, 2, 0xF0); // overwrites r0.hi ONLY (WAR after read_hi)
        let write_r0_lo = alu16(AluOp::Fadd, 0, 3, 3, 0x0F); // overwrites r0.lo ONLY (independent of r0.hi!)

        let mut read_new_hi_to_r4_lo = alu16(AluOp::Fadd, 4, 0, 1, 0x0F); // RAW on new r0.hi + r1.lo
        read_new_hi_to_r4_lo.mod1.rep_high = true;

        // Also test narrowing `DestOverride::Upper` writing `r0.hi` after `read_new_hi_to_r4_lo`!
        let mut narrow_r0_hi = alu(AluOp::Fmov, 0, reg::UNUSED, 5, WriteMask::XYZW);
        narrow_r0_hi.dest_override = DestOverride::Upper;

        // Prepare r27.lo and emit StVary16.
        let prep_r27 = alu16(AluOp::Fmov, reg::LDST_DATA, reg::UNUSED, 4, 0x0F);
        let st16 = RawItem::Bundle(Bundle::Ldst(LdstBundle::single(LdstWord::st_vary_16(reg::LDST_DATA, 1, 0x3))));

        let raw = vec![
            RawItem::Bundle(Bundle::Ldst(LdstBundle::single(LdstWord::ld_vary_16(0, 1, 0x3, VaryInterp::Perspective)))),
            RawItem::Bundle(Bundle::Ldst(LdstBundle::single(LdstWord::ld_vary_16(0, 2, 0xC, VaryInterp::Flat)))),
            single(read_hi_to_r1_lo),
            single(write_r0_hi),
            single(write_r0_lo),
            single(read_new_hi_to_r4_lo),
            single(narrow_r0_hi),
            single(prep_r27),
            st16,
        ];

        let run = |items: &[RawItem]| {
            let mut regs: [[u16; 8]; 32] = core::array::from_fn(|r| {
                core::array::from_fn(|h| f32_to_f16((r as f32) * 0.25 + (h as f32) * 0.125))
            });
            // Put clean f32 values in r5 for narrow_r0_hi.
            for l in 0..4usize {
                let bits = (0.5f32 + l as f32 * 0.25).to_bits();
                regs[5][l * 2] = (bits & 0xFFFF) as u16;
                regs[5][l * 2 + 1] = (bits >> 16) as u16;
            }
            let mut stored = Vec::new();
            let mut r27_valid = false;
            for item in items {
                match item {
                    RawItem::Bundle(Bundle::Ldst(l)) => {
                        for w in [l.op0, l.op1] {
                            match w.op {
                                LdstOp::LdVary16 => {
                                    let vals = if w.index == 1 {
                                        [0.25f32, 0.5, 0.75, 1.0]
                                    } else {
                                        [1.5f32, 2.0, 2.5, 3.0]
                                    };
                                    if w.mask4 & 0x3 != 0 {
                                        for k in 0..4 {
                                            regs[w.reg as usize][k] = f32_to_f16(vals[k]);
                                        }
                                    }
                                    if w.mask4 & 0xC != 0 {
                                        for k in 0..4 {
                                            regs[w.reg as usize][4 + k] = f32_to_f16(vals[k]);
                                        }
                                    }
                                }
                                LdstOp::StVary16 => {
                                    assert!(r27_valid, "StVary16 missed its r27 producer");
                                    stored.push((w.index, [regs[27][0], regs[27][1], regs[27][2], regs[27][3]]));
                                }
                                LdstOp::Nop => {}
                                _ => unreachable!(),
                            }
                        }
                        r27_valid = false;
                    }
                    RawItem::Bundle(Bundle::Alu(a)) => {
                        let pre = regs;
                        r27_valid = false;
                        for op in [a.vmul, a.vadd, a.vlut].into_iter().flatten() {
                            r27_valid |= op.dst == reg::LDST_DATA;
                            if op.reg_mode == RegMode::Bits16 {
                                for out_l in 0..8u8 {
                                    if (op.mask.0 >> out_l) & 1 == 0 { continue; }
                                    let rd = |r: u8, sw: Swizzle, m: SrcMod| -> f32 {
                                        let h = if m.rep_low { 0 } else if m.rep_high { 1 } else { out_l >> 2 };
                                        f16_to_f32(pre[r as usize][(h * 4 + sw.lane(out_l & 3)) as usize])
                                    };
                                    let x = if op.src1 == reg::UNUSED { 0.0 } else { rd(op.src1, op.swizzle1, op.mod1) };
                                    let y = if op.src2 == reg::UNUSED { 0.0 } else { rd(op.src2, op.swizzle2, op.mod2) };
                                    let res = match op.op {
                                        AluOp::Fmov => y,
                                        AluOp::Fmul => x * y,
                                        AluOp::Fadd => x + y,
                                        _ => unreachable!(),
                                    };
                                    regs[op.dst as usize][out_l as usize] = f32_to_f16(res);
                                }
                            } else {
                                assert_eq!(op.dest_override, DestOverride::Upper);
                                for out_l in 0..4u8 {
                                    if (op.mask.to_mask4() >> out_l) & 1 == 0 { continue; }
                                    let sl = op.swizzle2.lane(out_l) as usize;
                                    let bits = u32::from(pre[op.src2 as usize][sl * 2])
                                        | (u32::from(pre[op.src2 as usize][sl * 2 + 1]) << 16);
                                    regs[op.dst as usize][4 + out_l as usize] = f32_to_f16(f32::from_bits(bits));
                                }
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            }
            (regs, stored)
        };

        let reference = run(&raw);
        let scheduled = coalesce_raw_bundles(list_schedule(coalesce_raw_bundles(raw, false)), true);
        assert_eq!(run(&scheduled), reference);
        // Verify independent `write_r0_hi` (VMUL) and `write_r0_lo` (VADD) actually bundled together
        // into the same ALU bundle without false whole-register hazard!
        assert!(scheduled.iter().any(|item| matches!(
            item,
            RawItem::Bundle(Bundle::Alu(a))
                if a.vmul.is_some_and(|m| m.dst == 0 && m.mask == WriteMask(0xF0))
                && a.vadd.is_some_and(|v| v.dst == 0 && v.mask == WriteMask(0x0F))
        )), "independent r0.hi (VMUL) and r0.lo (VADD) should co-issue in one bundle");
    }
}
