//! Clean-room `makepad-shader` `ShaderIr` -> ARM Midgard MIR lowering (`lower_stage` /
//! `compile_draw`).
//!
//! Lowers vertex and fragment entries created by `makepad_shader::shader_ir_draw::build_sass_entries`
//! into scalar virtual-register [`MirProg`] streams, then packs them via [`crate::pack::pack_program`]
//! into 128-bit ARM Midgard VLIW machine code for Mali-T860 MP4.

use std::collections::BTreeMap;

use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_draw::{
    SassDrawInfo, SassInterp, SassLane, SASS_ATTR_GENERIC, SASS_ATTR_INSTANCE_ID,
    SASS_ATTR_POSITION,
};
use makepad_shader::shader_output::TextureType;

use crate::isa::{AluOp, OutMod, SrcMod, TexOp, VaryInterp};
use crate::pack::{pack_program, Label, MirOp, MirProg, PackedStage, VReg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledMidgardDraw {
    pub vertex: PackedStage,
    pub fragment: PackedStage,
}

/// Compile both `vertex` and `fragment` stages of an IR module prepared by `build_sass_entries`.
pub fn compile_draw(ir: &IrModule, info: &SassDrawInfo) -> Result<CompiledMidgardDraw, String> {
    let vertex = compile_stage(ir, info.vertex, Stage::Vertex, info)
        .map_err(|e| format!("Midgard vertex stage: {e}"))?;
    let fragment = compile_stage(ir, info.fragment, Stage::Fragment, info)
        .map_err(|e| format!("Midgard fragment stage: {e}"))?;
    Ok(CompiledMidgardDraw { vertex, fragment })
}

/// Compile one draw stage (`Vertex` or `Fragment`) into packed Midgard VLIW machine code.
pub fn compile_stage(
    ir: &IrModule,
    entry: FuncId,
    stage: Stage,
    info: &SassDrawInfo,
) -> Result<PackedStage, String> {
    let mut m = ir.clone();
    makepad_shader::shader_ir_precise::lower_precise(&mut m, true);
    makepad_shader::shader_ir_inline::inline_entry(&mut m, entry, 262_144)?;
    makepad_shader::shader_ir_compute::prune_const_ifs(&mut m, entry);
    let mir = lower_stage(&m, entry, stage, info)?;
    pack_program(&mir)
}

#[derive(Clone, Debug)]
enum Place {
    /// Flattened 32-bit scalar virtual registers.
    Regs(Vec<VReg>),
    /// Lazy uniform view starting at byte offset `base_byte` inside `cbuf0`.
    /// Read on-demand so unread `DrawPassUniforms` / `DrawListUniforms` fields cost zero regs!
    Uniform { base_byte: u32, ty: TyId },
    /// Swizzled / projected subset of another place.
    Parts(Vec<Place>),
    /// Dynamic runtime array/vector element selection.
    Indexed(Vec<VReg>, VReg),
}

struct LoopTargets {
    break_lbl: Label,
    cont_lbl: Label,
}

struct Lower<'a> {
    m: &'a IrModule,
    f: &'a IrFunction,
    stage: Stage,
    info: &'a SassDrawInfo,
    prog: MirProg,
    locals: Vec<Place>,
    globals: Vec<Option<Place>>,
    /// Vertex stage: `(addr, vreg)` collected for `ST_VARY_32` epilogue.
    vs_stores: Vec<(u32, VReg)>,
    /// Fragment stage: `(addr, vreg)` collected for `FragWriteOut` (`r0.xyzw`) epilogue.
    fs_outputs: Vec<(u32, VReg)>,
    /// Map from texture global ID -> `(texture_slot, sampler_slot)`.
    tex_slots: BTreeMap<u32, (u16, u16)>,
    /// Map from texture global ID -> `cbuf0` byte offset of `(width, height)` f32 pair.
    tex_sizes: BTreeMap<u32, u32>,
    /// Active loop break/continue labels stack.
    loops: Vec<LoopTargets>,
    /// Epilogue label for early `return`.
    epilogue_lbl: Option<Label>,
}

/// Lower one inlined, parameterless void stage entry into Midgard MIR.
pub fn lower_stage(
    m: &IrModule,
    entry: FuncId,
    stage: Stage,
    info: &SassDrawInfo,
) -> Result<MirProg, String> {
    let f = m.functions.get(entry as usize).ok_or("invalid Midgard entry function")?;
    if f.ret != TY_VOID || !f.params.is_empty() {
        return Err("Midgard stage entry must be parameterless void".into());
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
        info,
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

    l.prologue()?;
    l.stmts(&f.body)?;
    if let Some(lbl) = l.epilogue_lbl {
        l.prog.push(MirOp::Label(lbl));
    }
    l.epilogue()?;
    Ok(l.prog)
}

impl<'a> Lower<'a> {
    // ---- helpers -------------------------------------------------------------------------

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

    fn un(&mut self, op: AluOp, src: VReg, mod1: SrcMod, outmod: OutMod) -> VReg {
        let dst = self.prog.vreg();
        self.prog.push(MirOp::Unary { op, dst, src, mod1, outmod });
        dst
    }

    fn bin(&mut self, op: AluOp, a: VReg, b: VReg) -> VReg {
        let dst = self.prog.vreg();
        self.prog.push(MirOp::Binary {
            op,
            dst,
            a,
            b,
            mod_a: SrcMod::NONE,
            mod_b: SrcMod::NONE,
            outmod: OutMod::None,
        });
        dst
    }

    fn bin_mod(&mut self, op: AluOp, a: VReg, mod_a: SrcMod, b: VReg, mod_b: SrcMod) -> VReg {
        let dst = self.prog.vreg();
        self.prog.push(MirOp::Binary { op, dst, a, b, mod_a, mod_b, outmod: OutMod::None });
        dst
    }

    fn fadd(&mut self, a: VReg, b: VReg) -> VReg {
        self.bin(AluOp::Fadd, a, b)
    }
    fn fsub(&mut self, a: VReg, b: VReg) -> VReg {
        self.bin_mod(AluOp::Fadd, a, SrcMod::NONE, b, SrcMod::NEG)
    }
    fn fmul(&mut self, a: VReg, b: VReg) -> VReg {
        self.bin(AluOp::Fmul, a, b)
    }
    fn fdiv(&mut self, a: VReg, b: VReg) -> VReg {
        let inv = self.un(AluOp::Frcp, b, SrcMod::NONE, OutMod::None);
        self.fmul(a, inv)
    }
    fn fneg(&mut self, x: VReg) -> VReg {
        self.un(AluOp::Fmov, x, SrcMod::NEG, OutMod::None)
    }
    fn fabs(&mut self, x: VReg) -> VReg {
        self.un(AluOp::Fmov, x, SrcMod::ABS, OutMod::None)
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

    /// Read `words` contiguous 32-bit uniform words starting at byte offset `base_byte` in `cbuf0`.
    /// Uses Midgard push-uniform registers `r23..r16` for bytes `0..128` and batches `LD_UBO_INT4`
    /// loads from UBO 0 for bytes `>= 128`!
    fn read_uniform_words(&mut self, base_byte: u32, words: usize) -> Vec<VReg> {
        let mut out = Vec::with_capacity(words);
        let mut k = 0usize;
        while k < words {
            let byte_off = base_byte + (k as u32) * 4;
            let vec4_idx = byte_off / 16;
            let lane = ((byte_off % 16) / 4) as u8;
            if vec4_idx < crate::isa::reg::UNIFORM_MAX_REGS as u32 {
                let v = vec4_idx as u8;
                self.prog.uniform_reg_count = self.prog.uniform_reg_count.max(v + 1);
                let dst = self.prog.vreg();
                self.prog.push(MirOp::ReadPushUniform { dst, vec4_idx: v, lane });
                out.push(dst);
                k += 1;
            } else {
                // Batch all remaining words that fall inside this 16-byte UBO vec4.
                self.prog.ubo_count = self.prog.ubo_count.max(1);
                let mut dsts = [None; 4];
                let mut batch = Vec::new();
                while k < words {
                    let cur_off = base_byte + (k as u32) * 4;
                    if cur_off / 16 != vec4_idx {
                        break;
                    }
                    let l = ((cur_off % 16) / 4) as usize;
                    let d = self.prog.vreg();
                    dsts[l] = Some(d);
                    batch.push(d);
                    k += 1;
                }
                self.prog.push(MirOp::LoadUboVec4 {
                    dsts,
                    ubo_idx: 0,
                    byte_offset: (vec4_idx * 16) as u16,
                });
                out.extend(batch);
            }
        }
        out
    }

    // ---- prologue & epilogue --------------------------------------------------------------

    fn prologue(&mut self) -> Result<(), String> {
        let mut used = vec![false; self.m.globals.len()];
        for e in &self.f.exprs {
            if let ExprKind::Global(g) = e.kind {
                used[g as usize] = true;
            }
        }

        // Pre-group attributes (Vertex) and varyings (Fragment) so 4-lane loads issue as one vec4 op.
        let mut attr_groups: BTreeMap<u16, [Option<(u32, usize)>; 4]> = BTreeMap::new();
        let mut vary_groups: BTreeMap<u16, (VaryInterp, [Option<(u32, usize)>; 4])> = BTreeMap::new();
        let mut frag_pos_lanes: [Option<(u32, usize)>; 4] = [None; 4];

        if self.stage == Stage::Vertex {
            for l in &self.info.vs_in {
                if !used[l.global as usize] {
                    continue;
                }
                if l.addr >= SASS_ATTR_GENERIC && l.addr < SASS_ATTR_INSTANCE_ID {
                    let rel = l.addr - SASS_ATTR_GENERIC;
                    let attr_idx = (rel / 16) as u16;
                    let lane = ((rel % 16) / 4) as usize;
                    attr_groups.entry(attr_idx).or_insert([None; 4])[lane] =
                        Some((l.global, l.comp as usize));
                }
            }
        } else {
            for l in &self.info.varyings {
                if !used[l.global as usize] {
                    continue;
                }
                if l.addr >= SASS_ATTR_POSITION && l.addr < SASS_ATTR_POSITION + 16 {
                    let lane = ((l.addr - SASS_ATTR_POSITION) / 4) as usize;
                    frag_pos_lanes[lane] = Some((l.global, l.comp as usize));
                    self.prog.reads_fragcoord = true;
                } else if l.addr >= SASS_ATTR_GENERIC {
                    let rel = l.addr - SASS_ATTR_GENERIC;
                    let vary_idx = 1 + (rel / 16) as u16;
                    let lane = ((rel % 16) / 4) as usize;
                    let interp = map_interp(l.interp);
                    vary_groups.entry(vary_idx).or_insert((interp, [None; 4])).1[lane] =
                        Some((l.global, l.comp as usize));
                }
            }
        }

        // Allocate VRegs for all non-uniform used globals first.
        let mut global_regs: Vec<Option<Vec<VReg>>> = vec![None; self.m.globals.len()];
        for (i, g) in self.m.globals.iter().enumerate() {
            if !used[i] {
                self.globals.push(None);
                continue;
            }
            let gi = i as u32;
            if let Some(u) = self.info.uniforms.iter().find(|u| u.global == gi) {
                self.globals.push(Some(Place::Uniform { base_byte: u.offset, ty: g.ty }));
                continue;
            }
            if let Some(&(slot, _)) = self.tex_slots.get(&gi) {
                let r = self.c_u32(slot as u32);
                self.globals.push(Some(Place::Regs(vec![r])));
                continue;
            }
            let n = self.flat_len(g.ty);
            let regs = self.zero_regs(n);
            global_regs[i] = Some(regs.clone());
            self.globals.push(Some(Place::Regs(regs)));
        }

        // Emit batched prologue loads into those VRegs.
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
            self.prog.push(MirOp::LoadAttrVec4 { dsts, attr_index: attr_idx });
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

        for (vary_idx, (interp, slots)) in vary_groups {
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
            self.prog.push(MirOp::LoadVaryVec4 { dsts, vary_index: vary_idx, interp });
        }

        // Record vertex stores & fragment output globals for the epilogue.
        if self.stage == Stage::Vertex {
            for l in &self.info.varyings {
                if let Some(regs) = &global_regs[l.global as usize] {
                    if (l.comp as usize) < regs.len() {
                        self.vs_stores.push((l.addr, regs[l.comp as usize]));
                    }
                }
            }
        } else {
            for l in &self.info.fs_out {
                if let Some(regs) = &global_regs[l.global as usize] {
                    if (l.comp as usize) < regs.len() {
                        self.fs_outputs.push((l.addr, regs[l.comp as usize]));
                    }
                }
            }
        }

        // Initialize locals.
        for loc in &self.f.locals {
            let n = self.flat_len(loc.ty);
            let regs = self.zero_regs(n);
            self.locals.push(Place::Regs(regs));
        }

        Ok(())
    }

    fn epilogue(&mut self) -> Result<(), String> {
        match self.stage {
            Stage::Vertex => {
                // Group position (slot 0) and generic varyings (slot 1..) into 4-lane `ST_VARY_32`.
                let mut groups: BTreeMap<u16, [Option<VReg>; 4]> = BTreeMap::new();
                for &(addr, reg) in &self.vs_stores {
                    if addr >= SASS_ATTR_POSITION && addr < SASS_ATTR_POSITION + 16 {
                        let lane = ((addr - SASS_ATTR_POSITION) / 4) as usize;
                        groups.entry(0).or_insert([None; 4])[lane] = Some(reg);
                    } else if addr >= SASS_ATTR_GENERIC {
                        let rel = addr - SASS_ATTR_GENERIC;
                        let vary_idx = 1 + (rel / 16) as u16;
                        let lane = ((rel % 16) / 4) as usize;
                        groups.entry(vary_idx).or_insert([None; 4])[lane] = Some(reg);
                    }
                }
                if !groups.contains_key(&0) {
                    return Err("vertex stage does not write vertex_pos".into());
                }
                for (vary_index, srcs) in groups {
                    self.prog.push(MirOp::StoreVaryVec4 { srcs, vary_index });
                }
            }
            Stage::Fragment => {
                let mut rgba = [None; 4];
                for &(addr, reg) in &self.fs_outputs {
                    if addr < 16 {
                        rgba[(addr / 4) as usize] = Some(reg);
                    }
                }
                self.prog.push(MirOp::FragWriteOut { rgba });
            }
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
                self.prog.push(MirOp::BranchIf {
                    cond: c,
                    jump_if_zero: true,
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
                let cond = self.bin(AluOp::Ult, cur_i, end_v);
                self.prog.push(MirOp::BranchIf { cond, jump_if_zero: true, target: end_lbl });

                self.loops.push(LoopTargets { break_lbl: end_lbl, cont_lbl });
                self.stmts(body)?;
                self.loops.pop();

                self.prog.push(MirOp::Label(cont_lbl));
                let one = self.c_u32(1);
                let cur2 = self.load_place(&var_place)?[0];
                let next_i = self.bin(AluOp::Iadd, cur2, one);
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
                if self.stage != Stage::Fragment {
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
                        _ => return Err("nested swizzle place unsupported".into()),
                    }
                }
                Ok(Place::Parts(parts))
            }
            ExprKind::Index(base, idx_e) => {
                let bp = self.place(*base)?;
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
                        _ => Err("nested indexed place unsupported".into()),
                    }
                } else {
                    let idx_v = self.eval(*idx_e)?[0];
                    match bp {
                        Place::Regs(r) if elem_words == 1 => Ok(Place::Indexed(r, idx_v)),
                        _ => Err("dynamic indexing only supported on scalar arrays/vectors".into()),
                    }
                }
            }
            other => Err(format!("expression is not an assignable place: {other:?}")),
        }
    }

    fn load_place(&mut self, p: &Place) -> Result<Vec<VReg>, String> {
        match p {
            Place::Regs(r) => Ok(r.clone()),
            Place::Uniform { base_byte, ty } => {
                let words = self.flat_len(*ty);
                Ok(self.read_uniform_words(*base_byte, words))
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
                    let eq = self.bin(AluOp::Ieq, *idx, ci);
                    acc = self.select(eq, r, acc);
                }
                Ok(vec![acc])
            }
        }
    }

    fn store_place(&mut self, p: &Place, vals: &[VReg]) -> Result<(), String> {
        match p {
            Place::Regs(dsts) => {
                if dsts.len() != vals.len() {
                    return Err(format!(
                        "assignment width mismatch: {} vs {}",
                        dsts.len(),
                        vals.len()
                    ));
                }
                for (&d, &v) in dsts.iter().zip(vals.iter()) {
                    self.mov(d, v);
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
                    let eq = self.bin(AluOp::Ieq, *idx, ci);
                    let next = self.select(eq, v, r);
                    self.mov(r, next);
                }
                Ok(())
            }
            Place::Uniform { .. } => Err("cannot assign to a uniform".into()),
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
                        let eq = self.bin(AluOp::Ieq, idx, ci);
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
                    let ci = c[i.min(c.len() - 1)];
                    let ai = a[i.min(a.len() - 1)];
                    let bi = b[i.min(b.len() - 1)];
                    out.push(self.select(ci, ai, bi));
                }
                Ok(out)
            }
            ExprKind::Builtin(b, args) => self.eval_builtin(b, ty, &args),
            ExprKind::Sample(s) => self.eval_sample(&s, ty),
            ExprKind::TexSize(tex_e) => self.eval_tex_size(tex_e),
            ExprKind::DepthClip(_, color_e, _) => self.eval(color_e),
            ExprKind::Nop => Ok(Vec::new()),
            other => Err(format!("unsupported ShaderIr expression for Midgard: {other:?}")),
        }
    }

    fn eval_lit(&mut self, lit: IrLit, ty: TyId) -> Result<VReg, String> {
        let bits = match lit {
            IrLit::Bool(b) => u32::from(b),
            IrLit::F32(v) | IrLit::F16(v) | IrLit::BF16(v) => v.to_bits(),
            IrLit::I32(v) => v as u32,
            IrLit::U32(v) => v,
            IrLit::I8(v) => (v as i32) as u32,
            IrLit::U8(v) => v as u32,
            IrLit::I16(v) => (v as i32) as u32,
            IrLit::U16(v) => v as u32,
            IrLit::AbstractInt(v) => match self.scalar_of(ty) {
                IrScalar::F32 | IrScalar::F16 | IrScalar::BF16 => (v as f32).to_bits(),
                IrScalar::Bool => u32::from(v != 0),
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
                    // Scalar matrix constructor puts scalar on diagonal.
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
                (IrScalar::F32, IrScalar::I32) => self.un(AluOp::F2i, v, SrcMod::NONE, OutMod::None),
                (IrScalar::F32, IrScalar::U32) => self.un(AluOp::F2u, v, SrcMod::NONE, OutMod::None),
                (IrScalar::I32, IrScalar::F32) => self.un(AluOp::I2f, v, SrcMod::NONE, OutMod::None),
                (IrScalar::U32 | IrScalar::Bool, IrScalar::F32) => {
                    self.un(AluOp::U2f, v, SrcMod::NONE, OutMod::None)
                }
                (IrScalar::F32, IrScalar::Bool) => {
                    let z = self.c_f32(0.0);
                    self.bin(AluOp::Fne, v, z)
                }
                (IrScalar::I32 | IrScalar::U32, IrScalar::Bool) => {
                    let z = self.c_u32(0);
                    self.bin(AluOp::Ine, v, z)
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
                    self.bin(AluOp::Isub, z, x)
                }
                UnOp::Not => {
                    let z = self.c_u32(0);
                    self.bin(AluOp::Ieq, x, z)
                }
                UnOp::BitNot => self.un(AluOp::Inot, x, SrcMod::NONE, OutMod::None),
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
        // Matrix multiplications (`Mat * Vec`, `Vec * Mat`, `Mat * Mat`).
        if op == BinOp::Mul {
            match (self.m.get(aty), self.m.get(bty)) {
                (IrTy::Mat(cols, rows), IrTy::Vec(_, _)) => {
                    let (c, r) = (*cols as usize, *rows as usize);
                    let mut out = Vec::with_capacity(r);
                    for row in 0..r {
                        let mut sum = self.fmul(a[row], b[0]);
                        for col in 1..c {
                            let prod = self.fmul(a[col * r + row], b[col]);
                            sum = self.fadd(sum, prod);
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
                            let prod = self.fmul(a[row], b[col * r + row]);
                            sum = self.fadd(sum, prod);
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
                                let prod = self.fmul(a[k * ar + row], b[col * br + k]);
                                sum = self.fadd(sum, prod);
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
                    // x - y * trunc(x / y)
                    let q = self.fdiv(x, y);
                    let t = self.un(AluOp::Ftrunc, q, SrcMod::NONE, OutMod::None);
                    let prod = self.fmul(y, t);
                    self.fsub(x, prod)
                }
                BinOp::Add => self.bin(AluOp::Iadd, x, y),
                BinOp::Sub => self.bin(AluOp::Isub, x, y),
                BinOp::Mul => self.bin(AluOp::Imul, x, y),
                BinOp::Div => {
                    // Integer division via float reciprocal + truncation (exact for 24-bit shader indices).
                    let fx = self.un(if sc.is_signed() { AluOp::I2f } else { AluOp::U2f }, x, SrcMod::NONE, OutMod::None);
                    let fy = self.un(if sc.is_signed() { AluOp::I2f } else { AluOp::U2f }, y, SrcMod::NONE, OutMod::None);
                    let q = self.fdiv(fx, fy);
                    self.un(if sc.is_signed() { AluOp::F2i } else { AluOp::F2u }, q, SrcMod::NONE, OutMod::None)
                }
                BinOp::Rem => {
                    let fx = self.un(if sc.is_signed() { AluOp::I2f } else { AluOp::U2f }, x, SrcMod::NONE, OutMod::None);
                    let fy = self.un(if sc.is_signed() { AluOp::I2f } else { AluOp::U2f }, y, SrcMod::NONE, OutMod::None);
                    let q = self.fdiv(fx, fy);
                    let qi = self.un(if sc.is_signed() { AluOp::F2i } else { AluOp::F2u }, q, SrcMod::NONE, OutMod::None);
                    let prod = self.bin(AluOp::Imul, qi, y);
                    self.bin(AluOp::Isub, x, prod)
                }
                BinOp::Shl => self.bin(AluOp::Ishl, x, y),
                BinOp::Shr if sc.is_signed() => self.bin(AluOp::Ishr, x, y),
                BinOp::Shr => self.bin(AluOp::Ushr, x, y),
                BinOp::BitAnd => self.bin(AluOp::Iand, x, y),
                BinOp::BitOr => self.bin(AluOp::Ior, x, y),
                BinOp::BitXor => self.bin(AluOp::Ixor, x, y),
                BinOp::Eq if sc.is_float() => self.bin(AluOp::Feq, x, y),
                BinOp::Ne if sc.is_float() => self.bin(AluOp::Fne, x, y),
                BinOp::Lt if sc.is_float() => self.bin(AluOp::Flt, x, y),
                BinOp::Le if sc.is_float() => self.bin(AluOp::Fle, x, y),
                BinOp::Gt if sc.is_float() => self.bin(AluOp::Flt, y, x),
                BinOp::Ge if sc.is_float() => self.bin(AluOp::Fle, y, x),
                BinOp::Eq => self.bin(AluOp::Ieq, x, y),
                BinOp::Ne => self.bin(AluOp::Ine, x, y),
                BinOp::Lt if sc.is_signed() => self.bin(AluOp::Ilt, x, y),
                BinOp::Le if sc.is_signed() => self.bin(AluOp::Ile, x, y),
                BinOp::Gt if sc.is_signed() => self.bin(AluOp::Ilt, y, x),
                BinOp::Ge if sc.is_signed() => self.bin(AluOp::Ile, y, x),
                BinOp::Lt => self.bin(AluOp::Ult, x, y),
                BinOp::Le => self.bin(AluOp::Ule, x, y),
                BinOp::Gt => self.bin(AluOp::Ult, y, x),
                BinOp::Ge => self.bin(AluOp::Ule, y, x),
                BinOp::LogicAnd => self.bin(AluOp::Iand, x, y),
                BinOp::LogicOr => self.bin(AluOp::Ior, x, y),
            };
            out.push(r);
        }
        Ok(out)
    }

    // ---- builtins -------------------------------------------------------------------------

    fn eval_builtin(&mut self, b: Builtin, ty: TyId, args: &[ExprId]) -> Result<Vec<VReg>, String> {
        let mut vals = Vec::with_capacity(args.len());
        for &a in args {
            vals.push(self.eval(a)?);
        }
        let sc = self.scalar_of(ty);

        fn per_lane1(
            this: &mut Lower<'_>,
            xs: &[VReg],
            mut f: impl FnMut(&mut Lower<'_>, VReg) -> VReg,
        ) -> Vec<VReg> {
            xs.iter().map(|&x| f(this, x)).collect()
        }
        fn per_lane2(
            this: &mut Lower<'_>,
            xs: &[VReg],
            ys: &[VReg],
            mut f: impl FnMut(&mut Lower<'_>, VReg, VReg) -> VReg,
        ) -> Vec<VReg> {
            let n = xs.len().max(ys.len());
            (0..n).map(|i| f(this, xs[i.min(xs.len() - 1)], ys[i.min(ys.len() - 1)])).collect()
        }
        fn per_lane3(
            this: &mut Lower<'_>,
            xs: &[VReg],
            ys: &[VReg],
            zs: &[VReg],
            mut f: impl FnMut(&mut Lower<'_>, VReg, VReg, VReg) -> VReg,
        ) -> Vec<VReg> {
            let n = xs.len().max(ys.len()).max(zs.len());
            (0..n)
                .map(|i| {
                    f(
                        this,
                        xs[i.min(xs.len() - 1)],
                        ys[i.min(ys.len() - 1)],
                        zs[i.min(zs.len() - 1)],
                    )
                })
                .collect()
        }

        Ok(match b {
            Builtin::Abs if sc.is_float() => per_lane1(self, &vals[0], |s, x| s.fabs(x)),
            Builtin::Abs => per_lane1(self, &vals[0], |s, x| {
                let z = s.c_i32(0);
                let neg = s.bin(AluOp::Isub, z, x);
                s.bin(AluOp::Imax, x, neg)
            }),
            Builtin::Min if sc.is_float() => per_lane2(self, &vals[0], &vals[1], |s, x, y| s.bin(AluOp::Fmin, x, y)),
            Builtin::Min => per_lane2(self, &vals[0], &vals[1], |s, x, y| {
                s.bin(if sc.is_signed() { AluOp::Imin } else { AluOp::Umin }, x, y)
            }),
            Builtin::Max if sc.is_float() => per_lane2(self, &vals[0], &vals[1], |s, x, y| s.bin(AluOp::Fmax, x, y)),
            Builtin::Max => per_lane2(self, &vals[0], &vals[1], |s, x, y| {
                s.bin(if sc.is_signed() { AluOp::Imax } else { AluOp::Umax }, x, y)
            }),
            Builtin::Clamp if sc.is_float() => per_lane3(self, &vals[0], &vals[1], &vals[2], |s, x, lo, hi| {
                let t = s.bin(AluOp::Fmax, x, lo);
                s.bin(AluOp::Fmin, t, hi)
            }),
            Builtin::Clamp => per_lane3(self, &vals[0], &vals[1], &vals[2], |s, x, lo, hi| {
                let (max_op, min_op) = if sc.is_signed() {
                    (AluOp::Imax, AluOp::Imin)
                } else {
                    (AluOp::Umax, AluOp::Umin)
                };
                let t = s.bin(max_op, x, lo);
                s.bin(min_op, t, hi)
            }),
            Builtin::Floor => per_lane1(self, &vals[0], |s, x| s.un(AluOp::Ffloor, x, SrcMod::NONE, OutMod::None)),
            Builtin::Ceil => per_lane1(self, &vals[0], |s, x| s.un(AluOp::Fceil, x, SrcMod::NONE, OutMod::None)),
            Builtin::Round => per_lane1(self, &vals[0], |s, x| s.un(AluOp::Fround, x, SrcMod::NONE, OutMod::None)),
            Builtin::Trunc => per_lane1(self, &vals[0], |s, x| s.un(AluOp::Ftrunc, x, SrcMod::NONE, OutMod::None)),
            Builtin::Fract => per_lane1(self, &vals[0], |s, x| {
                let fl = s.un(AluOp::Ffloor, x, SrcMod::NONE, OutMod::None);
                s.fsub(x, fl)
            }),
            Builtin::Sign => per_lane1(self, &vals[0], |s, x| {
                let z = s.c_f32(0.0);
                let pos = s.bin(AluOp::Flt, z, x);
                let neg = s.bin(AluOp::Flt, x, z);
                let one = s.c_f32(1.0);
                let m1 = s.c_f32(-1.0);
                let a = s.select(pos, one, z);
                s.select(neg, m1, a)
            }),
            Builtin::Step => per_lane2(self, &vals[0], &vals[1], |s, edge, x| {
                let ge = s.bin(AluOp::Fle, edge, x);
                let one = s.c_f32(1.0);
                let zero = s.c_f32(0.0);
                s.select(ge, one, zero)
            }),
            Builtin::Mix => per_lane3(self, &vals[0], &vals[1], &vals[2], |s, a, b, t| {
                let d = s.fsub(b, a);
                let p = s.fmul(d, t);
                s.fadd(a, p)
            }),
            Builtin::Smoothstep => per_lane3(self, &vals[0], &vals[1], &vals[2], |s, e0, e1, x| {
                let num = s.fsub(x, e0);
                let den = s.fsub(e1, e0);
                let q = s.fdiv(num, den);
                let z = s.c_f32(0.0);
                let one = s.c_f32(1.0);
                let t0 = s.bin(AluOp::Fmax, q, z);
                let t = s.bin(AluOp::Fmin, t0, one);
                // t * t * (3.0 - 2.0 * t)
                let two = s.c_f32(2.0);
                let three = s.c_f32(3.0);
                let two_t = s.fmul(two, t);
                let s3 = s.fsub(three, two_t);
                let tt = s.fmul(t, t);
                s.fmul(tt, s3)
            }),
            Builtin::Fma => per_lane3(self, &vals[0], &vals[1], &vals[2], |s, a, b, c| {
                let p = s.fmul(a, b);
                s.fadd(p, c)
            }),
            Builtin::Sqrt => per_lane1(self, &vals[0], |s, x| s.un(AluOp::Fsqrt, x, SrcMod::NONE, OutMod::None)),
            Builtin::InverseSqrt => {
                per_lane1(self, &vals[0], |s, x| s.un(AluOp::Frsqrt, x, SrcMod::NONE, OutMod::None))
            }
            Builtin::Exp2 => per_lane1(self, &vals[0], |s, x| s.un(AluOp::Fexp2, x, SrcMod::NONE, OutMod::None)),
            Builtin::Exp => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::LOG2_E);
                let scaled = s.fmul(x, k);
                s.un(AluOp::Fexp2, scaled, SrcMod::NONE, OutMod::None)
            }),
            Builtin::Log2 => per_lane1(self, &vals[0], |s, x| s.un(AluOp::Flog2, x, SrcMod::NONE, OutMod::None)),
            Builtin::Log => per_lane1(self, &vals[0], |s, x| {
                let l2 = s.un(AluOp::Flog2, x, SrcMod::NONE, OutMod::None);
                let k = s.c_f32(core::f32::consts::LN_2);
                s.fmul(l2, k)
            }),
            Builtin::Pow => per_lane2(self, &vals[0], &vals[1], |s, x, y| {
                let lx = s.un(AluOp::Flog2, x, SrcMod::ABS, OutMod::None);
                let p = s.fmul(y, lx);
                s.un(AluOp::Fexp2, p, SrcMod::NONE, OutMod::None)
            }),
            Builtin::Sin => per_lane1(self, &vals[0], |s, x| {
                // Midgard `fsin` takes radians / pi (`x * (1/pi)`).
                let inv_pi = s.c_f32(core::f32::consts::FRAC_1_PI);
                let arg = s.fmul(x, inv_pi);
                s.un(AluOp::Fsin, arg, SrcMod::NONE, OutMod::None)
            }),
            Builtin::Cos => per_lane1(self, &vals[0], |s, x| {
                let inv_pi = s.c_f32(core::f32::consts::FRAC_1_PI);
                let arg = s.fmul(x, inv_pi);
                s.un(AluOp::Fcos, arg, SrcMod::NONE, OutMod::None)
            }),
            Builtin::Tan => per_lane1(self, &vals[0], |s, x| {
                let inv_pi = s.c_f32(core::f32::consts::FRAC_1_PI);
                let arg = s.fmul(x, inv_pi);
                let sv = s.un(AluOp::Fsin, arg, SrcMod::NONE, OutMod::None);
                let cv = s.un(AluOp::Fcos, arg, SrcMod::NONE, OutMod::None);
                s.fdiv(sv, cv)
            }),
            Builtin::Radians => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::PI / 180.0);
                s.fmul(x, k)
            }),
            Builtin::Degrees => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(180.0 / core::f32::consts::PI);
                s.fmul(x, k)
            }),
            Builtin::Dot => {
                let mut sum = self.fmul(vals[0][0], vals[1][0]);
                for i in 1..vals[0].len() {
                    let p = self.fmul(vals[0][i], vals[1][i]);
                    sum = self.fadd(sum, p);
                }
                vec![sum]
            }
            Builtin::Length => {
                let mut sum = self.fmul(vals[0][0], vals[0][0]);
                for i in 1..vals[0].len() {
                    let p = self.fmul(vals[0][i], vals[0][i]);
                    sum = self.fadd(sum, p);
                }
                vec![self.un(AluOp::Fsqrt, sum, SrcMod::NONE, OutMod::None)]
            }
            Builtin::Distance => {
                let mut diff = Vec::with_capacity(vals[0].len());
                for i in 0..vals[0].len() {
                    diff.push(self.fsub(vals[0][i], vals[1][i]));
                }
                let mut sum = self.fmul(diff[0], diff[0]);
                for &d in &diff[1..] {
                    let p = self.fmul(d, d);
                    sum = self.fadd(sum, p);
                }
                vec![self.un(AluOp::Fsqrt, sum, SrcMod::NONE, OutMod::None)]
            }
            Builtin::Normalize => {
                let mut sum = self.fmul(vals[0][0], vals[0][0]);
                for &v in &vals[0][1..] {
                    let p = self.fmul(v, v);
                    sum = self.fadd(sum, p);
                }
                let inv = self.un(AluOp::Frsqrt, sum, SrcMod::NONE, OutMod::None);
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
                if self.stage != Stage::Fragment {
                    return Err("dFdx/dFdy are only valid in the fragment stage".into());
                }
                let dy = b == Builtin::Dpdy;
                per_lane1(self, &vals[0], |s, x| {
                    let dst = s.prog.vreg();
                    s.prog.push(MirOp::Deriv { dy, dst, src: x });
                    dst
                })
            }
            Builtin::Atan => per_lane1(self, &vals[0], |s, x| s.approx_atan(x)),
            Builtin::Atan2 => per_lane2(self, &vals[0], &vals[1], |s, y, x| s.approx_atan2(y, x)),
            Builtin::Asin => per_lane1(self, &vals[0], |s, x| {
                let one = s.c_f32(1.0);
                let x2 = s.fmul(x, x);
                let d = s.fsub(one, x2);
                let sq = s.un(AluOp::Fsqrt, d, SrcMod::NONE, OutMod::None);
                s.approx_atan2(x, sq)
            }),
            Builtin::Acos => per_lane1(self, &vals[0], |s, x| {
                let one = s.c_f32(1.0);
                let x2 = s.fmul(x, x);
                let d = s.fsub(one, x2);
                let sq = s.un(AluOp::Fsqrt, d, SrcMod::NONE, OutMod::None);
                s.approx_atan2(sq, x)
            }),
            Builtin::Sinh => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::LOG2_E);
                let sx = s.fmul(x, k);
                let ep = s.un(AluOp::Fexp2, sx, SrcMod::NONE, OutMod::None);
                let nsx = s.fneg(sx);
                let em = s.un(AluOp::Fexp2, nsx, SrcMod::NONE, OutMod::None);
                let d = s.fsub(ep, em);
                let half = s.c_f32(0.5);
                s.fmul(d, half)
            }),
            Builtin::Cosh => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::LOG2_E);
                let sx = s.fmul(x, k);
                let ep = s.un(AluOp::Fexp2, sx, SrcMod::NONE, OutMod::None);
                let nsx = s.fneg(sx);
                let em = s.un(AluOp::Fexp2, nsx, SrcMod::NONE, OutMod::None);
                let sum = s.fadd(ep, em);
                let half = s.c_f32(0.5);
                s.fmul(sum, half)
            }),
            Builtin::Tanh => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(2.0 * core::f32::consts::LOG2_E);
                let e2x = s.fmul(x, k);
                let ex = s.un(AluOp::Fexp2, e2x, SrcMod::NONE, OutMod::None);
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
                    let shifted = self.bin(AluOp::Ushr, w, sh);
                    let byte = self.bin(AluOp::Iand, shifted, mask);
                    let f = self.un(AluOp::U2f, byte, SrcMod::NONE, OutMod::None);
                    out.push(self.fmul(f, scale));
                }
                out
            }
            Builtin::Unpack2x16Unorm => {
                let w = vals[0][0];
                let scale = self.c_f32(1.0 / 65535.0);
                let mask = self.c_u32(0xFFFF);
                let lo = self.bin(AluOp::Iand, w, mask);
                let sh = self.c_u32(16);
                let hi = self.bin(AluOp::Ushr, w, sh);
                let flo = self.un(AluOp::U2f, lo, SrcMod::NONE, OutMod::None);
                let fhi = self.un(AluOp::U2f, hi, SrcMod::NONE, OutMod::None);
                vec![self.fmul(flo, scale), self.fmul(fhi, scale)]
            }
            other => return Err(format!("unsupported ShaderIr builtin for Midgard: {other:?}")),
        })
    }

    fn approx_atan(&mut self, x: VReg) -> VReg {
        // Rational approximation accurate to <0.005 rad on |x| <= 1, extended via pi/2 - atan(1/x).
        let ax = self.fabs(x);
        let one = self.c_f32(1.0);
        let gt1 = self.bin(AluOp::Flt, one, ax);
        let inv = self.un(AluOp::Frcp, ax, SrcMod::NONE, OutMod::None);
        let z = self.select(gt1, inv, ax);
        // z / (1 + 0.28 * z * z)
        let z2 = self.fmul(z, z);
        let c = self.c_f32(0.28);
        let cz2 = self.fmul(c, z2);
        let den = self.fadd(one, cz2);
        let a = self.fdiv(z, den);
        let half_pi = self.c_f32(core::f32::consts::FRAC_PI_2);
        let folded = self.fsub(half_pi, a);
        let mag = self.select(gt1, folded, a);
        let zero = self.c_f32(0.0);
        let is_neg = self.bin(AluOp::Flt, x, zero);
        let nmag = self.fneg(mag);
        self.select(is_neg, nmag, mag)
    }

    fn approx_atan2(&mut self, y: VReg, x: VReg) -> VReg {
        let zero = self.c_f32(0.0);
        let pi = self.c_f32(core::f32::consts::PI);
        let q = self.fdiv(y, x);
        let base = self.approx_atan(q);
        let x_neg = self.bin(AluOp::Flt, x, zero);
        let y_neg = self.bin(AluOp::Flt, y, zero);
        let add_pi = self.fadd(base, pi);
        let sub_pi = self.fsub(base, pi);
        let neg_x_val = self.select(y_neg, sub_pi, add_pi);
        self.select(x_neg, neg_x_val, base)
    }

    fn eval_sample(&mut self, s: &IrSample, ty: TyId) -> Result<Vec<VReg>, String> {
        let depth = s.kind == SampleKind::CompareLevel0;
        match (s.tex_type, depth) {
            (TextureType::Texture2d, false) | (TextureType::TextureDepth, true) => {}
            (t, _) => return Err(format!("Midgard samples 2D textures only, not {t:?}")),
        }
        let ExprKind::Global(g) = self.f.exprs[s.tex as usize].kind else {
            return Err("sampled texture must be a texture global".into());
        };
        let &(texture_idx, sampler_idx) = self
            .tex_slots
            .get(&g)
            .ok_or_else(|| format!("texture global {g} not found in draw info"))?;
        let coord = self.eval(s.coord)?;
        if coord.len() < 2 {
            return Err(format!("2D sample expected 2 coords, got {}", coord.len()));
        }
        let (op, extra) = match s.kind {
            SampleKind::Implicit => (TexOp::Sample2dImplicit, None),
            SampleKind::Lod => (TexOp::Sample2dLod, Some(self.eval(s.lod)?[0])),
            SampleKind::Grad => (TexOp::Sample2dGrad, None),
            SampleKind::CompareLevel0 => (TexOp::Sample2dShadow, Some(self.eval(s.reference)?[0])),
            SampleKind::Video => return Err("video textures are not supported on Midgard".into()),
        };

        let out_lanes = self.flat_len(ty).min(4);
        let regs = self.fresh_regs(out_lanes);
        let mut dsts = [None; 4];
        for (i, &r) in regs.iter().enumerate() {
            dsts[i] = Some(r);
        }
        self.prog.push(MirOp::TexSample {
            op,
            vertex_stage: self.stage == Stage::Vertex,
            texture_idx,
            sampler_idx,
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

fn map_interp(i: SassInterp) -> VaryInterp {
    match i {
        SassInterp::Perspective => VaryInterp::Perspective,
        SassInterp::ScreenLinear => VaryInterp::ScreenLinear,
        SassInterp::Flat => VaryInterp::Flat,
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

/// Extract the Midgard varying descriptors (`slot`, `lanes`, `interp`) from `SassDrawInfo`.
pub fn collect_varyings(info: &SassDrawInfo) -> Vec<(u16, u8, VaryInterp)> {
    let mut by_slot: BTreeMap<u16, (u8, VaryInterp)> = BTreeMap::new();
    for l in &info.varyings {
        if l.addr >= SASS_ATTR_GENERIC {
            let rel = l.addr - SASS_ATTR_GENERIC;
            let slot = 1 + (rel / 16) as u16;
            let lane = ((rel % 16) / 4) as u8;
            let interp = map_interp(l.interp);
            let entry = by_slot.entry(slot).or_insert((0, interp));
            entry.0 = entry.0.max(lane + 1);
        }
    }
    by_slot.into_iter().map(|(s, (n, i))| (s, n, i)).collect()
}

/// Helper verifying that `info` has a valid `vertex_pos` lane set.
pub fn has_vertex_pos(info: &SassDrawInfo) -> bool {
    (0..4u32).all(|c| {
        info.varyings.iter().any(|l: &SassLane| l.addr == SASS_ATTR_POSITION + 4 * c)
    })
}
