//! Clean-room `makepad-shader` `ShaderIr` -> AMD GCN5/RDNA2/RDNA3 scalar MIR lowering.
//!
//! Supports both:
//! - Draw shaders (`build_sass_entries` vertex + fragment entries)
//! - Compute kernels (`compute_layout` storage buffers, workgroup LDS, and param blocks)

use std::collections::BTreeMap;

use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_compute::{compute_layout, ComputeLayout, ComputeSlotKind};
use makepad_shader::shader_ir_draw::{
    SassDrawInfo, SassInterp, SassLane, SASS_ATTR_GENERIC, SASS_ATTR_INSTANCE_ID,
    SASS_ATTR_POSITION,
};
use makepad_shader::shader_output::TextureType;

use crate::emit::{emit_stage, CompiledStage};
use crate::isa::AmdArch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmdStage {
    Vertex,
    Fragment,
    Compute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VReg(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Label(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterpMode {
    Perspective = 0,
    ScreenLinear = 1,
    Flat = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexSampleKind {
    Implicit,
    Lod,
    Grad,
    Shadow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeBuiltinKind {
    GlobalIdX,
    GlobalIdY,
    GlobalIdZ,
    LocalIdX,
    LocalIdY,
    LocalIdZ,
    GroupIdX,
    GroupIdY,
    GroupIdZ,
    GroupCountX,
    GroupCountY,
    GroupCountZ,
}

/// Scalar ALU operations in AMD MIR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirAluOp {
    // Unary
    Fmov,
    Fabs,
    Fneg,
    Ffloor,
    Fceil,
    Fround,
    Ftrunc,
    Ffract,
    Frcp,
    Frsqrt,
    Fsqrt,
    Fexp2,
    Flog2,
    FsinTurns,
    FcosTurns,
    F2i,
    F2u,
    I2f,
    U2f,
    F16ToF32,
    F32ToF16,
    Inot,
    // Binary
    Fadd,
    Fsub,
    Fmul,
    Fmin,
    Fmax,
    Iadd,
    Isub,
    Imul,
    Imin,
    Imax,
    Umin,
    Umax,
    Iand,
    Ior,
    Ixor,
    Ishl,
    Ishr,
    Ushr,
    // Comparisons (produce 0xFFFF_FFFF on true, 0 on false)
    Feq,
    Fne,
    Flt,
    Fle,
    Ieq,
    Ine,
    Ilt,
    Ile,
    Ult,
    Ule,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirOp {
    Const { dst: VReg, bits: u32 },
    Mov { dst: VReg, src: VReg },
    Unary { op: MirAluOp, dst: VReg, src: VReg },
    Binary { op: MirAluOp, dst: VReg, a: VReg, b: VReg },
    Fma { dst: VReg, a: VReg, b: VReg, c: VReg },
    Select { dst: VReg, cond: VReg, a: VReg, b: VReg },
    /// Load one 32-bit uniform word from `cbuf0` (`V#` slot 0) at byte offset `byte_offset`.
    LoadUniform { dst: VReg, byte_offset: u32 },
    /// Load one 32-bit compute parameter word from the compute param block at `byte_offset`.
    LoadParam { dst: VReg, byte_offset: u32 },
    /// Vertex stage: load up to 4 words of attribute `attr_index` (`is_instance` selects geom vs inst `V#`).
    LoadAttrVec4 { dsts: [Option<VReg>; 4], attr_index: u16, is_instance: bool, word_offset: u16 },
    LoadVertexId { dst: VReg },
    LoadInstanceId { dst: VReg },
    /// Fragment stage: read `fragcoord.{x,y,z,w}`.
    LoadFragCoord { dsts: [Option<VReg>; 4] },
    /// Fragment stage: interpolate one component `(param_idx, chan)` via `VINTRP`/`VINTERP`.
    InterpVarying { dst: VReg, param_idx: u8, chan: u8, mode: InterpMode },
    /// 2D texture sample (`MIMG`).
    TexSample {
        kind: TexSampleKind,
        tex_slot: u16,
        samp_slot: u16,
        coord_x: VReg,
        coord_y: VReg,
        extra: Option<VReg>,
        dsts: [Option<VReg>; 4],
    },
    /// Fragment stage screen-space derivative (`dFdx`/`dFdy`) via WQM + DPP16 quad-permute.
    Deriv { dy: bool, dst: VReg, src: VReg },
    /// Vertex stage: `EXP POS0`.
    ExportPos { xyzw: [Option<VReg>; 4] },
    /// Vertex stage: `EXP PARAM{param_idx}`.
    ExportParam { param_idx: u8, xyzw: [Option<VReg>; 4] },
    /// Fragment stage: `EXP MRT{target}`.
    ExportMrt { target: u8, rgba: [Option<VReg>; 4] },
    /// Fragment stage: `discard` (clears lane from `EXEC`).
    Discard,
    /// Control flow.
    Label(Label),
    Jump(Label),
    BranchIfZero { cond: VReg, target: Label },
    BranchIfNonZero { cond: VReg, target: Label },
    /// Compute stage: builtin coordinate read.
    LoadComputeBuiltin { dst: VReg, kind: ComputeBuiltinKind },
    /// Compute stage: 32-bit word load from storage buffer `param_ptr_offset` (byte offset of 64-bit ptr in param block).
    GlobalLoad { dst: VReg, param_ptr_offset: u32, elem_idx: VReg, stride_bytes: u32, field_byte_off: u32 },
    /// Compute stage: 32-bit word store into storage buffer `param_ptr_offset`.
    GlobalStore { param_ptr_offset: u32, elem_idx: VReg, stride_bytes: u32, field_byte_off: u32, val: VReg },
    /// Compute stage: LDS (`DS_READ_B32`) / (`DS_WRITE_B32`) and `S_BARRIER`.
    LdsLoad { dst: VReg, byte_idx: VReg },
    LdsStore { byte_idx: VReg, val: VReg },
    Barrier,
}

#[derive(Clone, Debug, Default)]
pub struct MirProg {
    pub ops: Vec<MirOp>,
    pub num_vregs: u32,
    pub num_labels: u32,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    pub uses_textures: bool,
    pub uses_derivatives: bool,
    pub uses_uniforms: bool,
    pub uses_geometry: bool,
    pub uses_instances: bool,
    pub varying_count: u8,
    pub workgroup: [u32; 3],
    pub lds_bytes: u32,
}

impl MirProg {
    pub fn vreg(&mut self) -> VReg {
        let id = self.num_vregs;
        self.num_vregs += 1;
        VReg(id)
    }

    pub fn label(&mut self) -> Label {
        let id = self.num_labels;
        self.num_labels += 1;
        Label(id)
    }

    pub fn push(&mut self, op: MirOp) {
        self.ops.push(op);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledAmdDraw {
    pub vertex: CompiledStage,
    pub fragment: CompiledStage,
}

/// Compile both `vertex` and `fragment` stages of an IR module prepared by `build_sass_entries`.
pub fn compile_draw(
    arch: AmdArch,
    ir: &IrModule,
    info: &SassDrawInfo,
) -> Result<CompiledAmdDraw, String> {
    let vertex = compile_draw_stage(arch, ir, info.vertex, AmdStage::Vertex, info)
        .map_err(|e| format!("AMD {} vertex stage: {e}", arch.name()))?;
    let fragment = compile_draw_stage(arch, ir, info.fragment, AmdStage::Fragment, info)
        .map_err(|e| format!("AMD {} fragment stage: {e}", arch.name()))?;
    Ok(CompiledAmdDraw { vertex, fragment })
}

/// Compile one draw stage (`Vertex` or `Fragment`) into AMD machine code for `arch`.
pub fn compile_draw_stage(
    arch: AmdArch,
    ir: &IrModule,
    entry: FuncId,
    stage: AmdStage,
    info: &SassDrawInfo,
) -> Result<CompiledStage, String> {
    let mut m = ir.clone();
    makepad_shader::shader_ir_precise::lower_precise(&mut m, true);
    makepad_shader::shader_ir_inline::inline_entry(&mut m, entry, 262_144)?;
    makepad_shader::shader_ir_compute::prune_const_ifs(&mut m, entry);
    let mir = lower_draw_stage(&m, entry, stage, info)?;
    emit_stage(arch, stage, &mir)
}

/// Compile a compute kernel (`IrModule` + `entry`) into AMD machine code and [`ComputeLayout`].
pub fn compile_compute(
    arch: AmdArch,
    ir: &IrModule,
    entry: FuncId,
) -> Result<(CompiledStage, ComputeLayout), String> {
    let mut m = ir.clone();
    makepad_shader::shader_ir_precise::lower_precise(&mut m, true);
    makepad_shader::shader_ir_inline::inline_entry(&mut m, entry, 262_144)?;
    makepad_shader::shader_ir_compute::prune_const_ifs(&mut m, entry);
    let layout = compute_layout(&m)?;
    let mir = lower_compute(&m, entry, &layout)?;
    let stage = emit_stage(arch, AmdStage::Compute, &mir)?;
    Ok((stage, layout))
}

#[derive(Clone, Debug)]
enum Place {
    Regs(Vec<VReg>),
    Uniform { base_byte: u32, ty: TyId },
    Param { base_byte: u32, ty: TyId },
    StorageBuf { param_ptr_offset: u32, elem_ty: TyId, stride_bytes: u32 },
    StorageElem { param_ptr_offset: u32, elem_idx: VReg, stride_bytes: u32, field_byte_off: u32, ty: TyId },
    WorkgroupBuf { base_byte: u32, elem_ty: TyId, stride_bytes: u32 },
    WorkgroupElem { base_byte: u32, elem_idx: VReg, stride_bytes: u32, field_byte_off: u32, ty: TyId },
    Parts(Vec<Place>),
    Indexed(Vec<VReg>, VReg),
}

struct LoopTargets {
    break_lbl: Label,
    cont_lbl: Label,
}

struct Lower<'a> {
    m: &'a IrModule,
    f: &'a IrFunction,
    stage: AmdStage,
    compute_layout: Option<&'a ComputeLayout>,
    prog: MirProg,
    locals: Vec<Place>,
    globals: Vec<Option<Place>>,
    vs_stores: Vec<(u32, VReg)>,
    fs_outputs: Vec<(u32, VReg)>,
    tex_slots: BTreeMap<u32, (u16, u16)>,
    tex_sizes: BTreeMap<u32, u32>,
    loops: Vec<LoopTargets>,
    epilogue_lbl: Option<Label>,
}

/// Lower one draw stage entry (`Vertex` or `Fragment`) into AMD MIR.
pub fn lower_draw_stage(
    m: &IrModule,
    entry: FuncId,
    stage: AmdStage,
    info: &SassDrawInfo,
) -> Result<MirProg, String> {
    let f = m.functions.get(entry as usize).ok_or("invalid draw MIR entry function")?;
    if f.ret != TY_VOID || !f.params.is_empty() {
        return Err("draw MIR stage entry must be parameterless void".into());
    }
    let mut tex_slots = BTreeMap::new();
    for (idx, t) in info.textures.iter().enumerate() {
        tex_slots.insert(t.global, (idx as u16, idx as u16));
    }
    let mut tex_sizes = BTreeMap::new();
    for &(tex_idx, byte_off) in &info.tex_sizes {
        if let Some(t) = info.textures.get(tex_idx as usize) {
            tex_sizes.insert(t.global, byte_off);
        }
    }

    let mut l = Lower {
        m,
        f,
        stage,
        compute_layout: None,
        prog: MirProg::default(),
        locals: Vec::with_capacity(f.locals.len()),
        globals: Vec::with_capacity(m.globals.len()),
        vs_stores: Vec::new(),
        fs_outputs: Vec::new(),
        tex_slots,
        tex_sizes,
        loops: Vec::new(),
        epilogue_lbl: None,
    };

    l.draw_prologue(info)?;
    l.stmts(&f.body)?;
    if let Some(lbl) = l.epilogue_lbl {
        l.prog.push(MirOp::Label(lbl));
    }
    l.draw_epilogue()?;
    Ok(l.prog)
}

/// Lower one compute kernel entry into AMD MIR.
pub fn lower_compute(
    m: &IrModule,
    entry: FuncId,
    layout: &ComputeLayout,
) -> Result<MirProg, String> {
    let f = m.functions.get(entry as usize).ok_or("invalid AMD compute entry function")?;
    if f.ret != TY_VOID || !f.params.is_empty() {
        return Err("AMD compute entry must be parameterless void".into());
    }

    let mut prog = MirProg::default();
    prog.workgroup = layout.workgroup;
    prog.lds_bytes = layout.shared_bytes;

    let mut l = Lower {
        m,
        f,
        stage: AmdStage::Compute,
        compute_layout: Some(layout),
        prog,
        locals: Vec::with_capacity(f.locals.len()),
        globals: Vec::with_capacity(m.globals.len()),
        vs_stores: Vec::new(),
        fs_outputs: Vec::new(),
        tex_slots: BTreeMap::new(),
        tex_sizes: BTreeMap::new(),
        loops: Vec::new(),
        epilogue_lbl: None,
    };

    l.compute_prologue(layout)?;
    l.stmts(&f.body)?;
    if let Some(lbl) = l.epilogue_lbl {
        l.prog.push(MirOp::Label(lbl));
    }
    Ok(l.prog)
}

impl<'a> Lower<'a> {
    // ---- MIR helpers ---------------------------------------------------------------------

    fn c_bits(&mut self, bits: u32) -> VReg {
        let d = self.prog.vreg();
        self.prog.push(MirOp::Const { dst: d, bits });
        d
    }

    fn c_f32(&mut self, v: f32) -> VReg {
        self.c_bits(v.to_bits())
    }

    fn c_u32(&mut self, v: u32) -> VReg {
        self.c_bits(v)
    }

    fn c_i32(&mut self, v: i32) -> VReg {
        self.c_bits(v as u32)
    }

    fn mov(&mut self, dst: VReg, src: VReg) {
        self.prog.push(MirOp::Mov { dst, src });
    }

    fn un(&mut self, op: MirAluOp, src: VReg) -> VReg {
        let dst = self.prog.vreg();
        self.prog.push(MirOp::Unary { op, dst, src });
        dst
    }

    fn bin(&mut self, op: MirAluOp, a: VReg, b: VReg) -> VReg {
        let dst = self.prog.vreg();
        self.prog.push(MirOp::Binary { op, dst, a, b });
        dst
    }

    fn fma(&mut self, a: VReg, b: VReg, c: VReg) -> VReg {
        let dst = self.prog.vreg();
        self.prog.push(MirOp::Fma { dst, a, b, c });
        dst
    }

    fn fadd(&mut self, a: VReg, b: VReg) -> VReg {
        self.bin(MirAluOp::Fadd, a, b)
    }

    fn fsub(&mut self, a: VReg, b: VReg) -> VReg {
        self.bin(MirAluOp::Fsub, a, b)
    }

    fn fmul(&mut self, a: VReg, b: VReg) -> VReg {
        self.bin(MirAluOp::Fmul, a, b)
    }

    fn fdiv(&mut self, a: VReg, b: VReg) -> VReg {
        let inv = self.un(MirAluOp::Frcp, b);
        self.fmul(a, inv)
    }

    fn fneg(&mut self, x: VReg) -> VReg {
        self.un(MirAluOp::Fneg, x)
    }

    fn fabs(&mut self, x: VReg) -> VReg {
        self.un(MirAluOp::Fabs, x)
    }

    fn select(&mut self, cond: VReg, a: VReg, b: VReg) -> VReg {
        let dst = self.prog.vreg();
        self.prog.push(MirOp::Select { dst, cond, a, b });
        dst
    }

    fn flat_len(&self, ty: TyId) -> usize {
        match self.m.get(ty) {
            IrTy::Void => 0,
            IrTy::Array(elem, n) => (*n as usize) * self.flat_len(*elem),
            IrTy::Struct(s) => {
                self.m.structs[*s as usize].fields.iter().map(|f| self.flat_len(f.ty)).sum()
            }
            IrTy::Mat(cols, rows) => usize::from(*cols) * usize::from(*rows),
            _ => self.m.lanes(ty).max(1) as usize,
        }
    }

    fn field_word_offset(&self, struct_ty: TyId, field_idx: u32) -> Result<(usize, TyId), String> {
        let IrTy::Struct(sid) = self.m.get(struct_ty) else {
            return Err(format!("field access on non-struct {:?}", self.m.get(struct_ty)));
        };
        let s = &self.m.structs[*sid as usize];
        let f_idx = field_idx as usize;
        if f_idx >= s.fields.len() {
            return Err(format!("field index {f_idx} out of range"));
        }
        let off = s.fields[..f_idx].iter().map(|f| self.flat_len(f.ty)).sum();
        Ok((off, s.fields[f_idx].ty))
    }

    fn scalar_of(&self, ty: TyId) -> IrScalar {
        match self.m.get(ty) {
            IrTy::Scalar(s) | IrTy::Vec(_, s) => *s,
            IrTy::Mat(..) | IrTy::AbstractFloat => IrScalar::F32,
            IrTy::AbstractInt => IrScalar::I32,
            _ => IrScalar::F32,
        }
    }

    fn fresh_regs(&mut self, n: usize) -> Vec<VReg> {
        (0..n).map(|_| self.prog.vreg()).collect()
    }

    fn zero_regs(&mut self, n: usize) -> Vec<VReg> {
        (0..n).map(|_| self.c_bits(0)).collect()
    }

    fn read_uniform_words(&mut self, base_byte: u32, words: usize) -> Vec<VReg> {
        self.prog.uses_uniforms = true;
        let mut out = Vec::with_capacity(words);
        for k in 0..words {
            let dst = self.prog.vreg();
            self.prog.push(MirOp::LoadUniform { dst, byte_offset: base_byte + (k as u32) * 4 });
            out.push(dst);
        }
        out
    }

    fn read_param_words(&mut self, base_byte: u32, words: usize) -> Vec<VReg> {
        let mut out = Vec::with_capacity(words);
        for k in 0..words {
            let dst = self.prog.vreg();
            self.prog.push(MirOp::LoadParam { dst, byte_offset: base_byte + (k as u32) * 4 });
            out.push(dst);
        }
        out
    }

    // ---- prologues & epilogues ------------------------------------------------------------

    fn draw_prologue(&mut self, info: &SassDrawInfo) -> Result<(), String> {
        let mut used = vec![false; self.m.globals.len()];
        for e in &self.f.exprs {
            if let ExprKind::Global(g) = e.kind {
                used[g as usize] = true;
            }
        }

        let geom_attrs = info.geometry_words.div_ceil(4) as u16;
        let mut attr_groups: BTreeMap<u16, [Option<(u32, usize)>; 4]> = BTreeMap::new();
        let mut inst_id_slot: Option<(u32, usize)> = None;
        let mut vary_lanes: Vec<(u8, u8, InterpMode, u32, usize)> = Vec::new();
        let mut frag_pos_lanes: [Option<(u32, usize)>; 4] = [None; 4];

        if self.stage == AmdStage::Vertex {
            for l in &info.vs_in {
                if !used[l.global as usize] {
                    continue;
                }
                if l.addr == SASS_ATTR_INSTANCE_ID {
                    inst_id_slot = Some((l.global, l.comp as usize));
                } else if l.addr >= SASS_ATTR_GENERIC && l.addr < SASS_ATTR_INSTANCE_ID {
                    let rel = l.addr - SASS_ATTR_GENERIC;
                    let attr_idx = (rel / 16) as u16;
                    let lane = ((rel % 16) / 4) as usize;
                    attr_groups.entry(attr_idx).or_insert([None; 4])[lane] =
                        Some((l.global, l.comp as usize));
                }
            }
        } else {
            let mut max_param = 0u8;
            for l in &info.varyings {
                if !used[l.global as usize] {
                    continue;
                }
                if l.addr >= SASS_ATTR_POSITION && l.addr < SASS_ATTR_POSITION + 16 {
                    let lane = ((l.addr - SASS_ATTR_POSITION) / 4) as usize;
                    frag_pos_lanes[lane] = Some((l.global, l.comp as usize));
                    self.prog.reads_fragcoord = true;
                } else if l.addr >= SASS_ATTR_GENERIC {
                    let rel = l.addr - SASS_ATTR_GENERIC;
                    let param_idx = (rel / 16) as u8;
                    let chan = ((rel % 16) / 4) as u8;
                    max_param = max_param.max(param_idx + 1);
                    vary_lanes.push((param_idx, chan, map_interp(l.interp), l.global, l.comp as usize));
                }
            }
            self.prog.varying_count = max_param;
        }

        let mut global_regs: Vec<Option<Vec<VReg>>> = vec![None; self.m.globals.len()];
        for (i, g) in self.m.globals.iter().enumerate() {
            if !used[i] {
                self.globals.push(None);
                continue;
            }
            let gi = i as u32;
            if let Some(u) = info.uniforms.iter().find(|u| u.global == gi) {
                self.globals.push(Some(Place::Uniform { base_byte: u.offset, ty: g.ty }));
                continue;
            }
            if let Some(&(slot, _)) = self.tex_slots.get(&gi) {
                let r = self.c_u32(u32::from(slot));
                self.globals.push(Some(Place::Regs(vec![r])));
                continue;
            }
            let n = self.flat_len(g.ty);
            let regs = self.zero_regs(n);
            global_regs[i] = Some(regs.clone());
            self.globals.push(Some(Place::Regs(regs)));
        }

        if let Some((gi, comp)) = inst_id_slot {
            if let Some(regs) = &global_regs[gi as usize] {
                if comp < regs.len() {
                    self.prog.push(MirOp::LoadInstanceId { dst: regs[comp] });
                }
            }
        }

        for (attr_idx, slots) in attr_groups {
            let mut dsts = [None; 4];
            for (lane, entry) in slots.into_iter().enumerate() {
                if let Some((gi, comp)) = entry {
                    if let Some(regs) = &global_regs[gi as usize] {
                        if comp < regs.len() {
                            dsts[lane] = Some(regs[comp]);
                        }
                    }
                }
            }
            let is_instance = attr_idx >= geom_attrs;
            let word_offset = if is_instance {
                (attr_idx - geom_attrs) * 4
            } else {
                attr_idx * 4
            };
            if is_instance {
                self.prog.uses_instances = true;
            } else {
                self.prog.uses_geometry = true;
            }
            self.prog.push(MirOp::LoadAttrVec4 { dsts, attr_index: attr_idx, is_instance, word_offset });
        }

        if frag_pos_lanes.iter().any(|x| x.is_some()) {
            let mut dsts = [None; 4];
            for (lane, entry) in frag_pos_lanes.into_iter().enumerate() {
                if let Some((gi, comp)) = entry {
                    if let Some(regs) = &global_regs[gi as usize] {
                        if comp < regs.len() {
                            dsts[lane] = Some(regs[comp]);
                        }
                    }
                }
            }
            self.prog.push(MirOp::LoadFragCoord { dsts });
        }

        for (param_idx, chan, mode, gi, comp) in vary_lanes {
            if let Some(regs) = &global_regs[gi as usize] {
                if comp < regs.len() {
                    self.prog.push(MirOp::InterpVarying { dst: regs[comp], param_idx, chan, mode });
                }
            }
        }

        if self.stage == AmdStage::Vertex {
            for l in &info.varyings {
                if let Some(regs) = &global_regs[l.global as usize] {
                    if (l.comp as usize) < regs.len() {
                        self.vs_stores.push((l.addr, regs[l.comp as usize]));
                    }
                }
            }
        } else {
            for l in &info.fs_out {
                if let Some(regs) = &global_regs[l.global as usize] {
                    if (l.comp as usize) < regs.len() {
                        self.fs_outputs.push((l.addr, regs[l.comp as usize]));
                    }
                }
            }
        }

        for loc in &self.f.locals {
            let n = self.flat_len(loc.ty);
            let regs = self.zero_regs(n);
            self.locals.push(Place::Regs(regs));
        }
        Ok(())
    }

    fn compute_prologue(&mut self, layout: &ComputeLayout) -> Result<(), String> {
        let mut lds_cursor = 0u32;
        for (i, g) in self.m.globals.iter().enumerate() {
            let gi = i as u32;
            match g.kind {
                IrGlobalKind::Io(IrIo::Storage(_)) => {
                    let slot = layout
                        .slots
                        .iter()
                        .find(|s| s.global == gi && matches!(s.kind, ComputeSlotKind::Buffer { .. }))
                        .ok_or_else(|| format!("compute storage global {gi} missing from layout"))?;
                    let elem_ty = match self.m.get(g.ty) {
                        IrTy::Array(el, _) => *el,
                        _ => g.ty,
                    };
                    let stride_bytes = (self.flat_len(elem_ty) as u32).max(1) * 4;
                    self.globals.push(Some(Place::StorageBuf {
                        param_ptr_offset: slot.offset,
                        elem_ty,
                        stride_bytes,
                    }));
                }
                IrGlobalKind::Io(IrIo::Uniform) => {
                    let slot = layout
                        .slots
                        .iter()
                        .find(|s| s.global == gi && matches!(s.kind, ComputeSlotKind::Param { .. }))
                        .ok_or_else(|| format!("compute param global {gi} missing from layout"))?;
                    self.globals.push(Some(Place::Param { base_byte: slot.offset, ty: g.ty }));
                }
                IrGlobalKind::Io(IrIo::UniformBuffer) => {
                    return Err(format!("AMD compute uniform buffers (UBOs) are unsupported (global {gi})"));
                }
                IrGlobalKind::Io(IrIo::Workgroup) => {
                    let (size, align) = ir_layout(self.m, g.ty);
                    let base = lds_cursor.next_multiple_of(align.max(4));
                    lds_cursor = base + size;
                    let elem_ty = match self.m.get(g.ty) {
                        IrTy::Array(el, _) => *el,
                        _ => g.ty,
                    };
                    let stride_bytes = (self.flat_len(elem_ty) as u32).max(1) * 4;
                    self.globals.push(Some(Place::WorkgroupBuf {
                        base_byte: base,
                        elem_ty,
                        stride_bytes,
                    }));
                }
                _ => {
                    let n = self.flat_len(g.ty);
                    let regs = self.zero_regs(n);
                    self.globals.push(Some(Place::Regs(regs)));
                }
            }
        }
        self.prog.lds_bytes = self.prog.lds_bytes.max(lds_cursor);

        for loc in &self.f.locals {
            let n = self.flat_len(loc.ty);
            let regs = self.zero_regs(n);
            self.locals.push(Place::Regs(regs));
        }
        Ok(())
    }

    fn draw_epilogue(&mut self) -> Result<(), String> {
        match self.stage {
            AmdStage::Vertex => {
                let mut pos = [None; 4];
                let mut params: BTreeMap<u8, [Option<VReg>; 4]> = BTreeMap::new();
                for &(addr, reg) in &self.vs_stores {
                    if addr >= SASS_ATTR_POSITION && addr < SASS_ATTR_POSITION + 16 {
                        pos[((addr - SASS_ATTR_POSITION) / 4) as usize] = Some(reg);
                    } else if addr >= SASS_ATTR_GENERIC {
                        let rel = addr - SASS_ATTR_GENERIC;
                        let p = (rel / 16) as u8;
                        let lane = ((rel % 16) / 4) as usize;
                        params.entry(p).or_insert([None; 4])[lane] = Some(reg);
                    }
                }
                if pos.iter().all(Option::is_none) {
                    return Err("vertex stage does not write vertex_pos".into());
                }
                self.prog.push(MirOp::ExportPos { xyzw: pos });
                let mut count = 0u8;
                for (param_idx, xyzw) in params {
                    count = count.max(param_idx + 1);
                    self.prog.push(MirOp::ExportParam { param_idx, xyzw });
                }
                self.prog.varying_count = count;
            }
            AmdStage::Fragment => {
                let mut rgba = [None; 4];
                for &(addr, reg) in &self.fs_outputs {
                    if addr < 16 {
                        rgba[(addr / 4) as usize] = Some(reg);
                    }
                }
                self.prog.push(MirOp::ExportMrt { target: 0, rgba });
            }
            AmdStage::Compute => {}
        }
        Ok(())
    }

    // ---- statements -----------------------------------------------------------------------

    fn stmts(&mut self, list: &[Stmt]) -> Result<(), String> {
        for s in list {
            self.stmt(s)?;
        }
        Ok(())
    }

    fn stmt(&mut self, s: &Stmt) -> Result<(), String> {
        match s {
            Stmt::Local(l, init) => {
                if *init != NO_EXPR {
                    let val = self.eval(*init)?;
                    let place = self.locals[*l as usize].clone();
                    self.store_place(&place, &val)?;
                }
            }
            Stmt::Assign(lhs, rhs) => {
                let val = self.eval(*rhs)?;
                let place = self.place(*lhs)?;
                self.store_place(&place, &val)?;
            }
            Stmt::CompoundAssign(lhs, op, rhs) => {
                let place = self.place(*lhs)?;
                let cur = self.load_place(&place)?;
                let r = self.eval(*rhs)?;
                let lty = self.f.ty_of(*lhs);
                let rty = self.f.ty_of(*rhs);
                let res = self.apply_binary(*op, lty, &cur, rty, &r, lty)?;
                self.store_place(&place, &res)?;
            }
            Stmt::Expr(e) => {
                if *e != NO_EXPR {
                    let _ = self.eval(*e)?;
                }
            }
            Stmt::If(cond, then_b, else_b) => {
                let c = self.eval(*cond)?[0];
                let else_lbl = self.prog.label();
                let end_lbl = self.prog.label();
                self.prog.push(MirOp::BranchIfZero {
                    cond: c,
                    target: if else_b.is_empty() { end_lbl } else { else_lbl },
                });
                self.stmts(then_b)?;
                if !else_b.is_empty() {
                    self.prog.push(MirOp::Jump(end_lbl));
                    self.prog.push(MirOp::Label(else_lbl));
                    self.stmts(else_b)?;
                }
                self.prog.push(MirOp::Label(end_lbl));
            }
            Stmt::For(var, start_e, end_e, body) => {
                let start_v = self.eval(*start_e)?[0];
                let end_v = self.eval(*end_e)?[0];
                let var_place = self.locals[*var as usize].clone();
                self.store_place(&var_place, &[start_v])?;

                let head_lbl = self.prog.label();
                let cont_lbl = self.prog.label();
                let end_lbl = self.prog.label();

                self.prog.push(MirOp::Label(head_lbl));
                let cur_i = self.load_place(&var_place)?[0];
                let cond = self.bin(MirAluOp::Ult, cur_i, end_v);
                self.prog.push(MirOp::BranchIfZero { cond, target: end_lbl });

                self.loops.push(LoopTargets { break_lbl: end_lbl, cont_lbl });
                self.stmts(body)?;
                self.loops.pop();

                self.prog.push(MirOp::Label(cont_lbl));
                let one = self.c_u32(1);
                let cur2 = self.load_place(&var_place)?[0];
                let next_i = self.bin(MirAluOp::Iadd, cur2, one);
                self.store_place(&var_place, &[next_i])?;
                self.prog.push(MirOp::Jump(head_lbl));
                self.prog.push(MirOp::Label(end_lbl));
            }
            Stmt::Loop(body) => {
                let head_lbl = self.prog.label();
                let end_lbl = self.prog.label();
                self.prog.push(MirOp::Label(head_lbl));
                self.loops.push(LoopTargets { break_lbl: end_lbl, cont_lbl: head_lbl });
                self.stmts(body)?;
                self.loops.pop();
                self.prog.push(MirOp::Jump(head_lbl));
                self.prog.push(MirOp::Label(end_lbl));
            }
            Stmt::Break => {
                let lbl = self.loops.last().ok_or("break outside loop")?.break_lbl;
                self.prog.push(MirOp::Jump(lbl));
            }
            Stmt::Continue => {
                let lbl = self.loops.last().ok_or("continue outside loop")?.cont_lbl;
                self.prog.push(MirOp::Jump(lbl));
            }
            Stmt::Return(_) => {
                let lbl = match self.epilogue_lbl {
                    Some(l) => l,
                    None => {
                        let l = self.prog.label();
                        self.epilogue_lbl = Some(l);
                        l
                    }
                };
                self.prog.push(MirOp::Jump(lbl));
            }
            Stmt::Discard => {
                if self.stage != AmdStage::Fragment {
                    return Err("discard() is only valid in the fragment stage".into());
                }
                self.prog.uses_discard = true;
                self.prog.push(MirOp::Discard);
            }
        }
        Ok(())
    }

    // ---- places ---------------------------------------------------------------------------

    fn place(&mut self, id: ExprId) -> Result<Place, String> {
        match &self.f.exprs[id as usize].kind.clone() {
            ExprKind::Local(l) => Ok(self.locals[*l as usize].clone()),
            ExprKind::Global(g) => self.globals[*g as usize]
                .clone()
                .ok_or_else(|| format!("uninitialized global {g}")),
            ExprKind::Deref(x) | ExprKind::AddrOf(x) => self.place(*x),
            ExprKind::Field(base, fi) => {
                let base_ty = self.f.ty_of(*base);
                let (word_off, fty) = self.field_word_offset(base_ty, *fi)?;
                let flen = self.flat_len(fty);
                match self.place(*base)? {
                    Place::Regs(r) => Ok(Place::Regs(r[word_off..word_off + flen].to_vec())),
                    Place::Uniform { base_byte, .. } => {
                        Ok(Place::Uniform { base_byte: base_byte + (word_off as u32) * 4, ty: fty })
                    }
                    Place::Param { base_byte, .. } => {
                        Ok(Place::Param { base_byte: base_byte + (word_off as u32) * 4, ty: fty })
                    }
                    Place::StorageElem { param_ptr_offset, elem_idx, stride_bytes, field_byte_off, .. } => {
                        Ok(Place::StorageElem {
                            param_ptr_offset,
                            elem_idx,
                            stride_bytes,
                            field_byte_off: field_byte_off + (word_off as u32) * 4,
                            ty: fty,
                        })
                    }
                    Place::WorkgroupElem { base_byte, elem_idx, stride_bytes, field_byte_off, .. } => {
                        Ok(Place::WorkgroupElem {
                            base_byte,
                            elem_idx,
                            stride_bytes,
                            field_byte_off: field_byte_off + (word_off as u32) * 4,
                            ty: fty,
                        })
                    }
                    _ => Err("nested field place unsupported".into()),
                }
            }
            ExprKind::Swizzle(base, lanes, count) => {
                let bp = self.place(*base)?;
                let mut parts = Vec::with_capacity(*count as usize);
                for &lane in &lanes[..*count as usize] {
                    let l = lane as usize;
                    match &bp {
                        Place::Regs(r) => parts.push(Place::Regs(vec![r[l]])),
                        Place::Uniform { base_byte, .. } => parts.push(Place::Uniform {
                            base_byte: base_byte + (l as u32) * 4,
                            ty: TY_F32,
                        }),
                        Place::Param { base_byte, .. } => parts.push(Place::Param {
                            base_byte: base_byte + (l as u32) * 4,
                            ty: TY_F32,
                        }),
                        _ => return Err("nested swizzle place unsupported".into()),
                    }
                }
                Ok(Place::Parts(parts))
            }
            ExprKind::Index(base, idx_e) => {
                let bp = self.place(*base)?;
                match bp {
                    Place::StorageBuf { param_ptr_offset, elem_ty, stride_bytes } => {
                        let idx_v = self.eval(*idx_e)?[0];
                        return Ok(Place::StorageElem {
                            param_ptr_offset,
                            elem_idx: idx_v,
                            stride_bytes,
                            field_byte_off: 0,
                            ty: elem_ty,
                        });
                    }
                    Place::WorkgroupBuf { base_byte, elem_ty, stride_bytes } => {
                        let idx_v = self.eval(*idx_e)?[0];
                        return Ok(Place::WorkgroupElem {
                            base_byte,
                            elem_idx: idx_v,
                            stride_bytes,
                            field_byte_off: 0,
                            ty: elem_ty,
                        });
                    }
                    _ => {}
                }
                let base_ty = self.f.ty_of(*base);
                let elem_words = match self.m.get(base_ty) {
                    IrTy::Array(el, _) => self.flat_len(*el),
                    IrTy::Mat(_, rows) => usize::from(*rows),
                    IrTy::Vec(_, _) => 1,
                    _ => return Err(format!("cannot index {:?}", self.m.get(base_ty))),
                };
                if let Some(k) = const_index(self.f, *idx_e) {
                    let start = (k as usize) * elem_words;
                    match bp {
                        Place::Regs(r) => Ok(Place::Regs(r[start..start + elem_words].to_vec())),
                        Place::Uniform { base_byte, .. } => Ok(Place::Uniform {
                            base_byte: base_byte + (start as u32) * 4,
                            ty: self.f.ty_of(id),
                        }),
                        Place::Param { base_byte, .. } => Ok(Place::Param {
                            base_byte: base_byte + (start as u32) * 4,
                            ty: self.f.ty_of(id),
                        }),
                        _ => Err("nested indexed place unsupported".into()),
                    }
                } else {
                    let idx_v = self.eval(*idx_e)?[0];
                    match bp {
                        Place::Regs(r) if elem_words == 1 => Ok(Place::Indexed(r, idx_v)),
                        _ => Err("dynamic indexing only supported on storage/workgroup/scalar arrays".into()),
                    }
                }
            }
            other => Err(format!("expression is not an assignable place: {other:?}")),
        }
    }

    fn load_place(&mut self, p: &Place) -> Result<Vec<VReg>, String> {
        match p {
            Place::Regs(r) => Ok(r.clone()),
            Place::Uniform { base_byte, ty } => Ok(self.read_uniform_words(*base_byte, self.flat_len(*ty))),
            Place::Param { base_byte, ty } => Ok(self.read_param_words(*base_byte, self.flat_len(*ty))),
            Place::StorageElem { param_ptr_offset, elem_idx, stride_bytes, field_byte_off, ty } => {
                let words = self.flat_len(*ty);
                let mut out = Vec::with_capacity(words);
                for k in 0..words {
                    let dst = self.prog.vreg();
                    self.prog.push(MirOp::GlobalLoad {
                        dst,
                        param_ptr_offset: *param_ptr_offset,
                        elem_idx: *elem_idx,
                        stride_bytes: *stride_bytes,
                        field_byte_off: *field_byte_off + (k as u32) * 4,
                    });
                    out.push(dst);
                }
                Ok(out)
            }
            Place::WorkgroupElem { base_byte, elem_idx, stride_bytes, field_byte_off, ty } => {
                let words = self.flat_len(*ty);
                let stride_v = self.c_u32(*stride_bytes);
                let byte_off = self.bin(MirAluOp::Imul, *elem_idx, stride_v);
                let base_v = self.c_u32(*base_byte + *field_byte_off);
                let addr0 = self.bin(MirAluOp::Iadd, byte_off, base_v);
                let mut out = Vec::with_capacity(words);
                for k in 0..words {
                    let addr = if k == 0 {
                        addr0
                    } else {
                        let off = self.c_u32((k as u32) * 4);
                        self.bin(MirAluOp::Iadd, addr0, off)
                    };
                    let dst = self.prog.vreg();
                    self.prog.push(MirOp::LdsLoad { dst, byte_idx: addr });
                    out.push(dst);
                }
                Ok(out)
            }
            Place::Parts(parts) => {
                let mut out = Vec::with_capacity(parts.len());
                for sub in parts {
                    out.extend(self.load_place(sub)?);
                }
                Ok(out)
            }
            Place::Indexed(regs, idx) => {
                let mut acc = regs[0];
                for (i, &r) in regs.iter().enumerate().skip(1) {
                    let ci = self.c_u32(i as u32);
                    let eq = self.bin(MirAluOp::Ieq, *idx, ci);
                    acc = self.select(eq, r, acc);
                }
                Ok(vec![acc])
            }
            Place::StorageBuf { .. } | Place::WorkgroupBuf { .. } => {
                Err("cannot load whole unsized storage/workgroup buffer".into())
            }
        }
    }

    fn store_place(&mut self, p: &Place, vals: &[VReg]) -> Result<(), String> {
        match p {
            Place::Regs(dsts) => {
                if dsts.len() != vals.len() {
                    return Err(format!("assignment width mismatch: {} vs {}", dsts.len(), vals.len()));
                }
                for (&d, &v) in dsts.iter().zip(vals.iter()) {
                    self.mov(d, v);
                }
                Ok(())
            }
            Place::StorageElem { param_ptr_offset, elem_idx, stride_bytes, field_byte_off, .. } => {
                for (k, &v) in vals.iter().enumerate() {
                    self.prog.push(MirOp::GlobalStore {
                        param_ptr_offset: *param_ptr_offset,
                        elem_idx: *elem_idx,
                        stride_bytes: *stride_bytes,
                        field_byte_off: *field_byte_off + (k as u32) * 4,
                        val: v,
                    });
                }
                Ok(())
            }
            Place::WorkgroupElem { base_byte, elem_idx, stride_bytes, field_byte_off, .. } => {
                let stride_v = self.c_u32(*stride_bytes);
                let byte_off = self.bin(MirAluOp::Imul, *elem_idx, stride_v);
                let base_v = self.c_u32(*base_byte + *field_byte_off);
                let addr0 = self.bin(MirAluOp::Iadd, byte_off, base_v);
                for (k, &v) in vals.iter().enumerate() {
                    let addr = if k == 0 {
                        addr0
                    } else {
                        let off = self.c_u32((k as u32) * 4);
                        self.bin(MirAluOp::Iadd, addr0, off)
                    };
                    self.prog.push(MirOp::LdsStore { byte_idx: addr, val: v });
                }
                Ok(())
            }
            Place::Parts(parts) => {
                let mut off = 0;
                for sub in parts {
                    let w = match sub {
                        Place::Regs(r) => r.len(),
                        _ => 1,
                    };
                    self.store_place(sub, &vals[off..off + w])?;
                    off += w;
                }
                Ok(())
            }
            Place::Indexed(regs, idx) => {
                let v = vals[0];
                for (i, &r) in regs.iter().enumerate() {
                    let ci = self.c_u32(i as u32);
                    let eq = self.bin(MirAluOp::Ieq, *idx, ci);
                    let next = self.select(eq, v, r);
                    self.mov(r, next);
                }
                Ok(())
            }
            Place::Uniform { .. } | Place::Param { .. } | Place::StorageBuf { .. } | Place::WorkgroupBuf { .. } => {
                Err("cannot assign to immutable uniform/buffer place".into())
            }
        }
    }

    // ---- expressions ----------------------------------------------------------------------

    fn eval(&mut self, id: ExprId) -> Result<Vec<VReg>, String> {
        if id == NO_EXPR {
            return Ok(Vec::new());
        }
        let ty = self.f.ty_of(id);
        match self.f.exprs[id as usize].kind.clone() {
            ExprKind::Lit(lit) => Ok(vec![self.eval_lit(lit, ty)?]),
            ExprKind::Local(_) | ExprKind::Global(_) | ExprKind::Deref(_) => {
                let p = self.place(id)?;
                self.load_place(&p)
            }
            ExprKind::Field(base, fi) => {
                if let Ok(p) = self.place(id) {
                    return self.load_place(&p);
                }
                let base_ty = self.f.ty_of(base);
                let (off, fty) = self.field_word_offset(base_ty, fi)?;
                let len = self.flat_len(fty);
                let v = self.eval(base)?;
                Ok(v[off..off + len].to_vec())
            }
            ExprKind::Swizzle(base, lanes, count) => {
                if let Ok(p) = self.place(id) {
                    return self.load_place(&p);
                }
                let v = self.eval(base)?;
                Ok(lanes[..count as usize].iter().map(|&c| v[c as usize]).collect())
            }
            ExprKind::Index(base, idx_e) => {
                if let Ok(p) = self.place(id) {
                    return self.load_place(&p);
                }
                let base_ty = self.f.ty_of(base);
                let v = self.eval(base)?;
                let elem_words = match self.m.get(base_ty) {
                    IrTy::Array(el, _) => self.flat_len(*el),
                    IrTy::Mat(_, rows) => usize::from(*rows),
                    IrTy::Vec(_, _) => 1,
                    _ => return Err(format!("cannot index {:?}", self.m.get(base_ty))),
                };
                if let Some(k) = const_index(self.f, idx_e) {
                    let start = (k as usize) * elem_words;
                    Ok(v[start..start + elem_words].to_vec())
                } else {
                    let idx = self.eval(idx_e)?[0];
                    let count = v.len() / elem_words;
                    let mut acc = v[..elem_words].to_vec();
                    for i in 1..count {
                        let ci = self.c_u32(i as u32);
                        let eq = self.bin(MirAluOp::Ieq, idx, ci);
                        for lane in 0..elem_words {
                            acc[lane] = self.select(eq, v[i * elem_words + lane], acc[lane]);
                        }
                    }
                    Ok(acc)
                }
            }
            ExprKind::Construct(args) => self.eval_construct(ty, &args),
            ExprKind::Convert(src_e) => self.eval_convert(ty, src_e),
            ExprKind::Bitcast(src_e) => self.eval(src_e),
            ExprKind::Unary(op, x_e) => self.eval_unary(op, ty, x_e),
            ExprKind::Binary(op, a_e, b_e) => {
                let aty = self.f.ty_of(a_e);
                let bty = self.f.ty_of(b_e);
                let a = self.eval(a_e)?;
                let b = self.eval(b_e)?;
                self.apply_binary(op, aty, &a, bty, &b, ty)
            }
            ExprKind::Select(c_e, a_e, b_e) => {
                let c = self.eval(c_e)?;
                let a = self.eval(a_e)?;
                let b = self.eval(b_e)?;
                let n = a.len().max(b.len());
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    out.push(self.select(c[i.min(c.len() - 1)], a[i.min(a.len() - 1)], b[i.min(b.len() - 1)]));
                }
                Ok(out)
            }
            ExprKind::Builtin(b, args) => self.eval_builtin(b, ty, &args),
            ExprKind::Sample(s) => self.eval_sample(&s, ty),
            ExprKind::TexSize(tex_e) => self.eval_tex_size(tex_e),
            ExprKind::DepthClip(_, color_e, _) => self.eval(color_e),
            ExprKind::Nop => Ok(Vec::new()),
            other => Err(format!("unsupported ShaderIr expression for scalar MIR: {other:?}")),
        }
    }

    fn eval_lit(&mut self, lit: IrLit, ty: TyId) -> Result<VReg, String> {
        let bits = match lit {
            IrLit::Bool(b) => if b { u32::MAX } else { 0 },
            IrLit::F32(v) | IrLit::F16(v) | IrLit::BF16(v) => v.to_bits(),
            IrLit::I32(v) => v as u32,
            IrLit::U32(v) => v,
            IrLit::I8(v) => (v as i32) as u32,
            IrLit::U8(v) => u32::from(v),
            IrLit::I16(v) => (v as i32) as u32,
            IrLit::U16(v) => u32::from(v),
            IrLit::AbstractInt(v) => match self.scalar_of(ty) {
                IrScalar::F32 | IrScalar::F16 | IrScalar::BF16 => (v as f32).to_bits(),
                IrScalar::Bool => if v != 0 { u32::MAX } else { 0 },
                _ => (v as i32) as u32,
            },
            IrLit::AbstractFloat(v) => (v as f32).to_bits(),
            IrLit::I64(v) => (v as i32) as u32,
            IrLit::U64(v) => v as u32,
        };
        Ok(self.c_bits(bits))
    }

    fn eval_construct(&mut self, ty: TyId, args: &[ExprId]) -> Result<Vec<VReg>, String> {
        let mut flat = Vec::new();
        for &a in args {
            flat.extend(self.eval(a)?);
        }
        let target = self.flat_len(ty);
        if flat.is_empty() {
            return Ok(self.zero_regs(target));
        }
        if flat.len() == 1 && target > 1 {
            match self.m.get(ty) {
                IrTy::Mat(cols, rows) => {
                    let (c, r) = (*cols as usize, *rows as usize);
                    let z = self.c_f32(0.0);
                    let mut out = Vec::with_capacity(c * r);
                    for col in 0..c {
                        for row in 0..r {
                            out.push(if col == row { flat[0] } else { z });
                        }
                    }
                    return Ok(out);
                }
                _ => return Ok(vec![flat[0]; target]),
            }
        }
        Ok(flat)
    }

    fn eval_convert(&mut self, dst_ty: TyId, src_e: ExprId) -> Result<Vec<VReg>, String> {
        let src_ty = self.f.ty_of(src_e);
        let src = self.eval(src_e)?;
        let from = self.scalar_of(src_ty);
        let to = self.scalar_of(dst_ty);
        if from == to {
            return Ok(src);
        }
        let mut out = Vec::with_capacity(src.len());
        for v in src {
            let conv = match (from, to) {
                (IrScalar::F32, IrScalar::I32) => self.un(MirAluOp::F2i, v),
                (IrScalar::F32, IrScalar::U32) => self.un(MirAluOp::F2u, v),
                (IrScalar::I32, IrScalar::F32) => self.un(MirAluOp::I2f, v),
                (IrScalar::U32 | IrScalar::Bool, IrScalar::F32) => self.un(MirAluOp::U2f, v),
                (IrScalar::F32, IrScalar::Bool) => {
                    let z = self.c_f32(0.0);
                    self.bin(MirAluOp::Fne, v, z)
                }
                (IrScalar::I32 | IrScalar::U32, IrScalar::Bool) => {
                    let z = self.c_u32(0);
                    self.bin(MirAluOp::Ine, v, z)
                }
                _ => v,
            };
            out.push(conv);
        }
        Ok(out)
    }

    fn eval_unary(&mut self, op: UnOp, ty: TyId, x_e: ExprId) -> Result<Vec<VReg>, String> {
        let xs = self.eval(x_e)?;
        let sc = self.scalar_of(ty);
        let mut out = Vec::with_capacity(xs.len());
        for x in xs {
            let r = match op {
                UnOp::Neg if sc.is_float() => self.fneg(x),
                UnOp::Neg => {
                    let z = self.c_i32(0);
                    self.bin(MirAluOp::Isub, z, x)
                }
                UnOp::Not => {
                    let z = self.c_u32(0);
                    self.bin(MirAluOp::Ieq, x, z)
                }
                UnOp::BitNot => self.un(MirAluOp::Inot, x),
            };
            out.push(r);
        }
        Ok(out)
    }

    fn apply_binary(
        &mut self,
        op: BinOp,
        aty: TyId,
        a: &[VReg],
        bty: TyId,
        b: &[VReg],
        _out_ty: TyId,
    ) -> Result<Vec<VReg>, String> {
        if op == BinOp::Mul {
            match (self.m.get(aty), self.m.get(bty)) {
                (IrTy::Mat(cols, rows), IrTy::Vec(_, _)) => {
                    let (c, r) = (*cols as usize, *rows as usize);
                    let mut out = Vec::with_capacity(r);
                    for row in 0..r {
                        let mut sum = self.fmul(a[row], b[0]);
                        for col in 1..c {
                            sum = self.fma(a[col * r + row], b[col], sum);
                        }
                        out.push(sum);
                    }
                    return Ok(out);
                }
                (IrTy::Vec(_, _), IrTy::Mat(cols, rows)) => {
                    let (c, r) = (*cols as usize, *rows as usize);
                    let mut out = Vec::with_capacity(c);
                    for col in 0..c {
                        let mut sum = self.fmul(a[0], b[col * r]);
                        for row in 1..r {
                            sum = self.fma(a[row], b[col * r + row], sum);
                        }
                        out.push(sum);
                    }
                    return Ok(out);
                }
                (IrTy::Mat(ac, ar), IrTy::Mat(bc, br)) => {
                    let (ac, ar, bc, br) = (*ac as usize, *ar as usize, *bc as usize, *br as usize);
                    let mut out = Vec::with_capacity(bc * ar);
                    for col in 0..bc {
                        for row in 0..ar {
                            let mut sum = self.fmul(a[row], b[col * br]);
                            for k in 1..ac {
                                sum = self.fma(a[k * ar + row], b[col * br + k], sum);
                            }
                            out.push(sum);
                        }
                    }
                    return Ok(out);
                }
                _ => {}
            }
        }

        let sc = self.scalar_of(aty);
        let n = a.len().max(b.len());
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let x = a[i.min(a.len() - 1)];
            let y = b[i.min(b.len() - 1)];
            let r = match op {
                BinOp::Add if sc.is_float() => self.fadd(x, y),
                BinOp::Sub if sc.is_float() => self.fsub(x, y),
                BinOp::Mul if sc.is_float() => self.fmul(x, y),
                BinOp::Div if sc.is_float() => self.fdiv(x, y),
                BinOp::Rem if sc.is_float() => {
                    let q = self.fdiv(x, y);
                    let t = self.un(MirAluOp::Ftrunc, q);
                    let prod = self.fmul(y, t);
                    self.fsub(x, prod)
                }
                BinOp::Add => self.bin(MirAluOp::Iadd, x, y),
                BinOp::Sub => self.bin(MirAluOp::Isub, x, y),
                BinOp::Mul => self.bin(MirAluOp::Imul, x, y),
                BinOp::Div => {
                    let fx = self.un(if sc.is_signed() { MirAluOp::I2f } else { MirAluOp::U2f }, x);
                    let fy = self.un(if sc.is_signed() { MirAluOp::I2f } else { MirAluOp::U2f }, y);
                    let q = self.fdiv(fx, fy);
                    self.un(if sc.is_signed() { MirAluOp::F2i } else { MirAluOp::F2u }, q)
                }
                BinOp::Rem => {
                    let fx = self.un(if sc.is_signed() { MirAluOp::I2f } else { MirAluOp::U2f }, x);
                    let fy = self.un(if sc.is_signed() { MirAluOp::I2f } else { MirAluOp::U2f }, y);
                    let q = self.fdiv(fx, fy);
                    let qi = self.un(if sc.is_signed() { MirAluOp::F2i } else { MirAluOp::F2u }, q);
                    let prod = self.bin(MirAluOp::Imul, qi, y);
                    self.bin(MirAluOp::Isub, x, prod)
                }
                BinOp::Shl => self.bin(MirAluOp::Ishl, x, y),
                BinOp::Shr if sc.is_signed() => self.bin(MirAluOp::Ishr, x, y),
                BinOp::Shr => self.bin(MirAluOp::Ushr, x, y),
                BinOp::BitAnd | BinOp::LogicAnd => self.bin(MirAluOp::Iand, x, y),
                BinOp::BitOr | BinOp::LogicOr => self.bin(MirAluOp::Ior, x, y),
                BinOp::BitXor => self.bin(MirAluOp::Ixor, x, y),
                BinOp::Eq if sc.is_float() => self.bin(MirAluOp::Feq, x, y),
                BinOp::Ne if sc.is_float() => self.bin(MirAluOp::Fne, x, y),
                BinOp::Lt if sc.is_float() => self.bin(MirAluOp::Flt, x, y),
                BinOp::Le if sc.is_float() => self.bin(MirAluOp::Fle, x, y),
                BinOp::Gt if sc.is_float() => self.bin(MirAluOp::Flt, y, x),
                BinOp::Ge if sc.is_float() => self.bin(MirAluOp::Fle, y, x),
                BinOp::Eq => self.bin(MirAluOp::Ieq, x, y),
                BinOp::Ne => self.bin(MirAluOp::Ine, x, y),
                BinOp::Lt if sc.is_signed() => self.bin(MirAluOp::Ilt, x, y),
                BinOp::Le if sc.is_signed() => self.bin(MirAluOp::Ile, x, y),
                BinOp::Gt if sc.is_signed() => self.bin(MirAluOp::Ilt, y, x),
                BinOp::Ge if sc.is_signed() => self.bin(MirAluOp::Ile, y, x),
                BinOp::Lt => self.bin(MirAluOp::Ult, x, y),
                BinOp::Le => self.bin(MirAluOp::Ule, x, y),
                BinOp::Gt => self.bin(MirAluOp::Ult, y, x),
                BinOp::Ge => self.bin(MirAluOp::Ule, y, x),
            };
            out.push(r);
        }
        Ok(out)
    }

    // ---- builtins -------------------------------------------------------------------------

    fn load_compute_coord(&mut self, kind: ComputeBuiltinKind) -> VReg {
        let dst = self.prog.vreg();
        self.prog.push(MirOp::LoadComputeBuiltin { dst, kind });
        dst
    }

    fn eval_builtin(&mut self, b: Builtin, ty: TyId, args: &[ExprId]) -> Result<Vec<VReg>, String> {
        match b {
            Builtin::GlobalId => {
                return Ok(vec![
                    self.load_compute_coord(ComputeBuiltinKind::GlobalIdX),
                    self.load_compute_coord(ComputeBuiltinKind::GlobalIdY),
                    self.load_compute_coord(ComputeBuiltinKind::GlobalIdZ),
                ]);
            }
            Builtin::LocalId => {
                return Ok(vec![
                    self.load_compute_coord(ComputeBuiltinKind::LocalIdX),
                    self.load_compute_coord(ComputeBuiltinKind::LocalIdY),
                    self.load_compute_coord(ComputeBuiltinKind::LocalIdZ),
                ]);
            }
            Builtin::GroupId => {
                return Ok(vec![
                    self.load_compute_coord(ComputeBuiltinKind::GroupIdX),
                    self.load_compute_coord(ComputeBuiltinKind::GroupIdY),
                    self.load_compute_coord(ComputeBuiltinKind::GroupIdZ),
                ]);
            }
            Builtin::GroupCount => {
                return Ok(vec![
                    self.load_compute_coord(ComputeBuiltinKind::GroupCountX),
                    self.load_compute_coord(ComputeBuiltinKind::GroupCountY),
                    self.load_compute_coord(ComputeBuiltinKind::GroupCountZ),
                ]);
            }
            Builtin::LocalIndex => {
                let lx = self.load_compute_coord(ComputeBuiltinKind::LocalIdX);
                let ly = self.load_compute_coord(ComputeBuiltinKind::LocalIdY);
                let lz = self.load_compute_coord(ComputeBuiltinKind::LocalIdZ);
                let wg = self.compute_layout.map_or([1, 1, 1], |l| l.workgroup);
                let wx = self.c_u32(wg[0].max(1));
                let wxy = self.c_u32(wg[0].max(1) * wg[1].max(1));
                let y_off = self.bin(MirAluOp::Imul, ly, wx);
                let z_off = self.bin(MirAluOp::Imul, lz, wxy);
                let s0 = self.bin(MirAluOp::Iadd, lx, y_off);
                return Ok(vec![self.bin(MirAluOp::Iadd, s0, z_off)]);
            }
            Builtin::Barrier | Builtin::WorkgroupBarrier => {
                self.prog.push(MirOp::Barrier);
                return Ok(Vec::new());
            }
            _ => {}
        }

        let mut vals = Vec::with_capacity(args.len());
        for &a in args {
            vals.push(self.eval(a)?);
        }
        let sc = self.scalar_of(ty);

        fn per1(s: &mut Lower<'_>, xs: &[VReg], mut f: impl FnMut(&mut Lower<'_>, VReg) -> VReg) -> Vec<VReg> {
            xs.iter().map(|&x| f(s, x)).collect()
        }
        fn per2(s: &mut Lower<'_>, xs: &[VReg], ys: &[VReg], mut f: impl FnMut(&mut Lower<'_>, VReg, VReg) -> VReg) -> Vec<VReg> {
            let n = xs.len().max(ys.len());
            (0..n).map(|i| f(s, xs[i.min(xs.len() - 1)], ys[i.min(ys.len() - 1)])).collect()
        }
        fn per3(s: &mut Lower<'_>, xs: &[VReg], ys: &[VReg], zs: &[VReg], mut f: impl FnMut(&mut Lower<'_>, VReg, VReg, VReg) -> VReg) -> Vec<VReg> {
            let n = xs.len().max(ys.len()).max(zs.len());
            (0..n)
                .map(|i| f(s, xs[i.min(xs.len() - 1)], ys[i.min(ys.len() - 1)], zs[i.min(zs.len() - 1)]))
                .collect()
        }

        Ok(match b {
            Builtin::Abs if sc.is_float() => per1(self, &vals[0], |s, x| s.fabs(x)),
            Builtin::Abs => per1(self, &vals[0], |s, x| {
                let z = s.c_i32(0);
                let neg = s.bin(MirAluOp::Isub, z, x);
                s.bin(MirAluOp::Imax, x, neg)
            }),
            Builtin::Min if sc.is_float() => per2(self, &vals[0], &vals[1], |s, x, y| s.bin(MirAluOp::Fmin, x, y)),
            Builtin::Min => per2(self, &vals[0], &vals[1], |s, x, y| {
                s.bin(if sc.is_signed() { MirAluOp::Imin } else { MirAluOp::Umin }, x, y)
            }),
            Builtin::Max if sc.is_float() => per2(self, &vals[0], &vals[1], |s, x, y| s.bin(MirAluOp::Fmax, x, y)),
            Builtin::Max => per2(self, &vals[0], &vals[1], |s, x, y| {
                s.bin(if sc.is_signed() { MirAluOp::Imax } else { MirAluOp::Umax }, x, y)
            }),
            Builtin::Clamp if sc.is_float() => per3(self, &vals[0], &vals[1], &vals[2], |s, x, lo, hi| {
                let t = s.bin(MirAluOp::Fmax, x, lo);
                s.bin(MirAluOp::Fmin, t, hi)
            }),
            Builtin::Clamp => per3(self, &vals[0], &vals[1], &vals[2], |s, x, lo, hi| {
                let (mx, mn) = if sc.is_signed() { (MirAluOp::Imax, MirAluOp::Imin) } else { (MirAluOp::Umax, MirAluOp::Umin) };
                let t = s.bin(mx, x, lo);
                s.bin(mn, t, hi)
            }),
            Builtin::Floor => per1(self, &vals[0], |s, x| s.un(MirAluOp::Ffloor, x)),
            Builtin::Ceil => per1(self, &vals[0], |s, x| s.un(MirAluOp::Fceil, x)),
            Builtin::Round => per1(self, &vals[0], |s, x| s.un(MirAluOp::Fround, x)),
            Builtin::Trunc => per1(self, &vals[0], |s, x| s.un(MirAluOp::Ftrunc, x)),
            Builtin::Fract => per1(self, &vals[0], |s, x| s.un(MirAluOp::Ffract, x)),
            Builtin::Sign => per1(self, &vals[0], |s, x| {
                let z = s.c_f32(0.0);
                let pos = s.bin(MirAluOp::Flt, z, x);
                let neg = s.bin(MirAluOp::Flt, x, z);
                let one = s.c_f32(1.0);
                let m1 = s.c_f32(-1.0);
                let a = s.select(pos, one, z);
                s.select(neg, m1, a)
            }),
            Builtin::Step => per2(self, &vals[0], &vals[1], |s, edge, x| {
                let ge = s.bin(MirAluOp::Fle, edge, x);
                let one = s.c_f32(1.0);
                let zero = s.c_f32(0.0);
                s.select(ge, one, zero)
            }),
            Builtin::Mix => per3(self, &vals[0], &vals[1], &vals[2], |s, a, b, t| {
                let d = s.fsub(b, a);
                s.fma(d, t, a)
            }),
            Builtin::Smoothstep => per3(self, &vals[0], &vals[1], &vals[2], |s, e0, e1, x| {
                let num = s.fsub(x, e0);
                let den = s.fsub(e1, e0);
                let q = s.fdiv(num, den);
                let z = s.c_f32(0.0);
                let one = s.c_f32(1.0);
                let t0 = s.bin(MirAluOp::Fmax, q, z);
                let t = s.bin(MirAluOp::Fmin, t0, one);
                let m2 = s.c_f32(-2.0);
                let three = s.c_f32(3.0);
                let s3 = s.fma(m2, t, three);
                let tt = s.fmul(t, t);
                s.fmul(tt, s3)
            }),
            Builtin::Fma => per3(self, &vals[0], &vals[1], &vals[2], |s, a, b, c| s.fma(a, b, c)),
            Builtin::Sqrt => per1(self, &vals[0], |s, x| s.un(MirAluOp::Fsqrt, x)),
            Builtin::InverseSqrt => per1(self, &vals[0], |s, x| s.un(MirAluOp::Frsqrt, x)),
            Builtin::Exp2 => per1(self, &vals[0], |s, x| s.un(MirAluOp::Fexp2, x)),
            Builtin::Exp => per1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::LOG2_E);
                let scaled = s.fmul(x, k);
                s.un(MirAluOp::Fexp2, scaled)
            }),
            Builtin::Log2 => per1(self, &vals[0], |s, x| s.un(MirAluOp::Flog2, x)),
            Builtin::Log => per1(self, &vals[0], |s, x| {
                let l2 = s.un(MirAluOp::Flog2, x);
                let k = s.c_f32(core::f32::consts::LN_2);
                s.fmul(l2, k)
            }),
            Builtin::Pow => per2(self, &vals[0], &vals[1], |s, x, y| {
                let ax = s.fabs(x);
                let lx = s.un(MirAluOp::Flog2, ax);
                let p = s.fmul(y, lx);
                s.un(MirAluOp::Fexp2, p)
            }),
            Builtin::Sin => per1(self, &vals[0], |s, x| {
                // AMD `V_SIN_F32` takes turns = radians / (2*pi).
                let inv_2pi = s.c_f32(0.5 * core::f32::consts::FRAC_1_PI);
                let turns = s.fmul(x, inv_2pi);
                s.un(MirAluOp::FsinTurns, turns)
            }),
            Builtin::Cos => per1(self, &vals[0], |s, x| {
                let inv_2pi = s.c_f32(0.5 * core::f32::consts::FRAC_1_PI);
                let turns = s.fmul(x, inv_2pi);
                s.un(MirAluOp::FcosTurns, turns)
            }),
            Builtin::Tan => per1(self, &vals[0], |s, x| {
                let inv_2pi = s.c_f32(0.5 * core::f32::consts::FRAC_1_PI);
                let turns = s.fmul(x, inv_2pi);
                let sv = s.un(MirAluOp::FsinTurns, turns);
                let cv = s.un(MirAluOp::FcosTurns, turns);
                s.fdiv(sv, cv)
            }),
            Builtin::Radians => per1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::PI / 180.0);
                s.fmul(x, k)
            }),
            Builtin::Degrees => per1(self, &vals[0], |s, x| {
                let k = s.c_f32(180.0 / core::f32::consts::PI);
                s.fmul(x, k)
            }),
            Builtin::Dot => {
                let mut sum = self.fmul(vals[0][0], vals[1][0]);
                for i in 1..vals[0].len() {
                    sum = self.fma(vals[0][i], vals[1][i], sum);
                }
                vec![sum]
            }
            Builtin::Length => {
                let mut sum = self.fmul(vals[0][0], vals[0][0]);
                for &v in &vals[0][1..] {
                    sum = self.fma(v, v, sum);
                }
                vec![self.un(MirAluOp::Fsqrt, sum)]
            }
            Builtin::Distance => {
                let mut diff = Vec::with_capacity(vals[0].len());
                for i in 0..vals[0].len() {
                    diff.push(self.fsub(vals[0][i], vals[1][i]));
                }
                let mut sum = self.fmul(diff[0], diff[0]);
                for &d in &diff[1..] {
                    sum = self.fma(d, d, sum);
                }
                vec![self.un(MirAluOp::Fsqrt, sum)]
            }
            Builtin::Normalize => {
                let mut sum = self.fmul(vals[0][0], vals[0][0]);
                for &v in &vals[0][1..] {
                    sum = self.fma(v, v, sum);
                }
                let inv = self.un(MirAluOp::Frsqrt, sum);
                vals[0].iter().map(|&v| self.fmul(v, inv)).collect()
            }
            Builtin::Cross => {
                let (a, b) = (&vals[0], &vals[1]);
                let x = {
                    let p1 = self.fmul(a[1], b[2]);
                    let p2 = self.fmul(a[2], b[1]);
                    self.fsub(p1, p2)
                };
                let y = {
                    let p1 = self.fmul(a[2], b[0]);
                    let p2 = self.fmul(a[0], b[2]);
                    self.fsub(p1, p2)
                };
                let z = {
                    let p1 = self.fmul(a[0], b[1]);
                    let p2 = self.fmul(a[1], b[0]);
                    self.fsub(p1, p2)
                };
                vec![x, y, z]
            }
            Builtin::Dpdx | Builtin::Dpdy => {
                if self.stage != AmdStage::Fragment {
                    return Err("dFdx/dFdy are only valid in the fragment stage".into());
                }
                self.prog.uses_derivatives = true;
                let dy = b == Builtin::Dpdy;
                per1(self, &vals[0], |s, x| {
                    let dst = s.prog.vreg();
                    s.prog.push(MirOp::Deriv { dy, dst, src: x });
                    dst
                })
            }
            Builtin::Atan => per1(self, &vals[0], |s, x| s.approx_atan(x)),
            Builtin::Atan2 => per2(self, &vals[0], &vals[1], |s, y, x| s.approx_atan2(y, x)),
            Builtin::Asin => per1(self, &vals[0], |s, x| {
                let one = s.c_f32(1.0);
                let x2 = s.fmul(x, x);
                let d = s.fsub(one, x2);
                let sq = s.un(MirAluOp::Fsqrt, d);
                s.approx_atan2(x, sq)
            }),
            Builtin::Acos => per1(self, &vals[0], |s, x| {
                let one = s.c_f32(1.0);
                let x2 = s.fmul(x, x);
                let d = s.fsub(one, x2);
                let sq = s.un(MirAluOp::Fsqrt, d);
                s.approx_atan2(sq, x)
            }),
            Builtin::Sinh => per1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::LOG2_E);
                let sx = s.fmul(x, k);
                let ep = s.un(MirAluOp::Fexp2, sx);
                let nsx = s.fneg(sx);
                let em = s.un(MirAluOp::Fexp2, nsx);
                let d = s.fsub(ep, em);
                let half = s.c_f32(0.5);
                s.fmul(d, half)
            }),
            Builtin::Cosh => per1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::LOG2_E);
                let sx = s.fmul(x, k);
                let ep = s.un(MirAluOp::Fexp2, sx);
                let nsx = s.fneg(sx);
                let em = s.un(MirAluOp::Fexp2, nsx);
                let sum = s.fadd(ep, em);
                let half = s.c_f32(0.5);
                s.fmul(sum, half)
            }),
            Builtin::Tanh => per1(self, &vals[0], |s, x| {
                let k = s.c_f32(2.0 * core::f32::consts::LOG2_E);
                let e2x = s.fmul(x, k);
                let ex = s.un(MirAluOp::Fexp2, e2x);
                let one = s.c_f32(1.0);
                let num = s.fsub(ex, one);
                let den = s.fadd(ex, one);
                s.fdiv(num, den)
            }),
            Builtin::Unpack4u8 | Builtin::Unpack4x8Unorm => {
                let w = vals[0][0];
                let scale = self.c_f32(1.0 / 255.0);
                let mask = self.c_u32(0xFF);
                let mut out = Vec::with_capacity(4);
                for shift in [0u32, 8, 16, 24] {
                    let sh = self.c_u32(shift);
                    let shifted = self.bin(MirAluOp::Ushr, w, sh);
                    let byte = self.bin(MirAluOp::Iand, shifted, mask);
                    let f = self.un(MirAluOp::U2f, byte);
                    out.push(self.fmul(f, scale));
                }
                out
            }
            Builtin::Unpack2x16Unorm => {
                let w = vals[0][0];
                let scale = self.c_f32(1.0 / 65535.0);
                let mask = self.c_u32(0xFFFF);
                let lo = self.bin(MirAluOp::Iand, w, mask);
                let sh = self.c_u32(16);
                let hi = self.bin(MirAluOp::Ushr, w, sh);
                let flo = self.un(MirAluOp::U2f, lo);
                let fhi = self.un(MirAluOp::U2f, hi);
                vec![self.fmul(flo, scale), self.fmul(fhi, scale)]
            }
            Builtin::Unpack2f16 | Builtin::Unpack2x16Float => {
                let w = vals[0][0];
                let mask = self.c_u32(0xFFFF);
                let lo = self.bin(MirAluOp::Iand, w, mask);
                let sh = self.c_u32(16);
                let hi = self.bin(MirAluOp::Ushr, w, sh);
                vec![self.un(MirAluOp::F16ToF32, lo), self.un(MirAluOp::F16ToF32, hi)]
            }
            Builtin::PackHalf2 => {
                let lo = self.un(MirAluOp::F32ToF16, vals[0][0]);
                let hi = self.un(MirAluOp::F32ToF16, vals[0][1]);
                let mask = self.c_u32(0xFFFF);
                let lo_m = self.bin(MirAluOp::Iand, lo, mask);
                let sh = self.c_u32(16);
                let hi_s = self.bin(MirAluOp::Ishl, hi, sh);
                vec![self.bin(MirAluOp::Ior, lo_m, hi_s)]
            }
            other => return Err(format!("unsupported ShaderIr builtin for scalar MIR: {other:?}")),
        })
    }

    fn approx_atan(&mut self, x: VReg) -> VReg {
        let ax = self.fabs(x);
        let one = self.c_f32(1.0);
        let gt1 = self.bin(MirAluOp::Flt, one, ax);
        let inv = self.un(MirAluOp::Frcp, ax);
        let z = self.select(gt1, inv, ax);
        let z2 = self.fmul(z, z);
        let c = self.c_f32(0.28);
        let den = self.fma(c, z2, one);
        let a = self.fdiv(z, den);
        let half_pi = self.c_f32(core::f32::consts::FRAC_PI_2);
        let folded = self.fsub(half_pi, a);
        let mag = self.select(gt1, folded, a);
        let zero = self.c_f32(0.0);
        let is_neg = self.bin(MirAluOp::Flt, x, zero);
        let nmag = self.fneg(mag);
        self.select(is_neg, nmag, mag)
    }

    fn approx_atan2(&mut self, y: VReg, x: VReg) -> VReg {
        let zero = self.c_f32(0.0);
        let pi = self.c_f32(core::f32::consts::PI);
        let q = self.fdiv(y, x);
        let base = self.approx_atan(q);
        let x_neg = self.bin(MirAluOp::Flt, x, zero);
        let y_neg = self.bin(MirAluOp::Flt, y, zero);
        let add_pi = self.fadd(base, pi);
        let sub_pi = self.fsub(base, pi);
        let neg_x_val = self.select(y_neg, sub_pi, add_pi);
        self.select(x_neg, neg_x_val, base)
    }

    fn eval_sample(&mut self, s: &IrSample, ty: TyId) -> Result<Vec<VReg>, String> {
        let depth = s.kind == SampleKind::CompareLevel0;
        match (s.tex_type, depth) {
            // A video texture is a plain 2D texture here, as on every HAL backend.
            (TextureType::Texture2d | TextureType::TextureVideo, false) | (TextureType::TextureDepth, true) => {}
            (t, _) => return Err(format!("draw MIR samples 2D textures only, not {t:?}")),
        }
        let ExprKind::Global(g) = self.f.exprs[s.tex as usize].kind else {
            return Err("sampled texture must be a texture global".into());
        };
        let &(tex_slot, samp_slot) = self
            .tex_slots
            .get(&g)
            .ok_or_else(|| format!("texture global {g} not found in draw info"))?;
        let coord = self.eval(s.coord)?;
        if coord.len() < 2 {
            return Err(format!("2D sample expected 2 coords, got {}", coord.len()));
        }
        let (kind, extra) = match s.kind {
            SampleKind::Implicit => (TexSampleKind::Implicit, None),
            SampleKind::Lod => (TexSampleKind::Lod, Some(self.eval(s.lod)?[0])),
            SampleKind::Grad => (TexSampleKind::Grad, None),
            SampleKind::CompareLevel0 => (TexSampleKind::Shadow, Some(self.eval(s.reference)?[0])),
            // `sample_video` reads level 0 without derivatives.
            SampleKind::Video => (TexSampleKind::Lod, Some(self.c_f32(0.0))),
            SampleKind::Bias => return Err("draw MIR has no LOD bias sampling".into()),
        };

        self.prog.uses_textures = true;
        let out_lanes = self.flat_len(ty).min(4);
        let regs = self.fresh_regs(out_lanes);
        let mut dsts = [None; 4];
        for (i, &r) in regs.iter().enumerate() {
            dsts[i] = Some(r);
        }
        self.prog.push(MirOp::TexSample {
            kind,
            tex_slot,
            samp_slot,
            coord_x: coord[0],
            coord_y: coord[1],
            extra,
            dsts,
        });
        Ok(regs)
    }

    fn eval_tex_size(&mut self, tex_e: ExprId) -> Result<Vec<VReg>, String> {
        let ExprKind::Global(g) = self.f.exprs[tex_e as usize].kind else {
            return Err("tex.size() target must be a texture global".into());
        };
        let &byte_off = self
            .tex_sizes
            .get(&g)
            .ok_or_else(|| format!("tex_size slot missing for texture global {g}"))?;
        Ok(self.read_uniform_words(byte_off, 2))
    }
}

fn map_interp(i: SassInterp) -> InterpMode {
    match i {
        SassInterp::Perspective => InterpMode::Perspective,
        SassInterp::ScreenLinear => InterpMode::ScreenLinear,
        SassInterp::Flat => InterpMode::Flat,
    }
}

fn const_index(f: &IrFunction, id: ExprId) -> Option<i64> {
    match f.exprs[id as usize].kind {
        ExprKind::Lit(IrLit::U32(x)) => Some(x as i64),
        ExprKind::Lit(IrLit::I32(x)) if x >= 0 => Some(x as i64),
        ExprKind::Lit(IrLit::AbstractInt(x)) if x >= 0 => Some(x),
        ExprKind::Convert(e) => const_index(f, e),
        _ => None,
    }
}

/// Extract generic varying slots `(param_idx, lanes, interp)` from `SassDrawInfo`.
pub fn collect_varyings(info: &SassDrawInfo) -> Vec<(u8, u8, InterpMode)> {
    let mut by_slot: BTreeMap<u8, (u8, InterpMode)> = BTreeMap::new();
    for l in &info.varyings {
        if l.addr >= SASS_ATTR_GENERIC {
            let rel = l.addr - SASS_ATTR_GENERIC;
            let slot = (rel / 16) as u8;
            let lane = ((rel % 16) / 4) as u8;
            let interp = map_interp(l.interp);
            let entry = by_slot.entry(slot).or_insert((0, interp));
            entry.0 = entry.0.max(lane + 1);
        }
    }
    by_slot.into_iter().map(|(s, (n, i))| (s, n, i)).collect()
}

/// Verify that `info` writes all 4 components of `vertex_pos`.
pub fn has_vertex_pos(info: &SassDrawInfo) -> bool {
    (0..4u32).all(|c| {
        info.varyings.iter().any(|l: &SassLane| l.addr == SASS_ATTR_POSITION + 4 * c)
    })
}
