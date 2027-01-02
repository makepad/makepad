//! Clean-room `makepad-shader` `ShaderIr` -> ARM Midgard MIR lowering (`lower_stage` /
//! `compile_draw`).
//!
//! Lowers vertex and fragment entries created by `makepad_shader::shader_ir_draw::build_sass_entries`
//! into scalar virtual-register [`MirProg`] streams, then packs them via [`crate::pack::pack_program`]
//! into 128-bit ARM Midgard VLIW machine code for Mali-T860 MP4. "The spec" in this file is
//! `docs/hw-specs/rk3399-mali-t860-midgard.md`.

use std::collections::{BTreeMap, BTreeSet};

use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_draw::{
    SassDrawInfo, SassInterp, SassLane, SASS_ATTR_GENERIC, SASS_ATTR_INSTANCE_ID,
    SASS_ATTR_POSITION,
};
use makepad_shader::shader_output::TextureType;

use crate::isa::{f16_to_f32, f32_to_f16, AluOp, AluUnit, OutMod, SrcMod, TexOp, VaryInterp};
use crate::pack::{pack_program, Label, MirOp, MirPrecision, MirProg, PackedAttribute, PackedFormat, PackedStage, VReg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledMidgardDraw {
    pub vertex: PackedStage,
    pub fragment: PackedStage,
    pub varyings: Vec<(u16, u8, VaryInterp, bool)>,
    pub packed_attributes: Vec<PackedAttribute>,
}

/// Compile both `vertex` and `fragment` stages of an IR module prepared by `build_sass_entries`.
pub fn compile_draw(ir: &IrModule, info: &SassDrawInfo) -> Result<CompiledMidgardDraw, String> {
    let mut vs = prepare_and_lower_stage(ir, info.vertex, Stage::Vertex, info)
        .map_err(|e| format!("Midgard vertex stage: {e}"))?;
    let mut fs = prepare_and_lower_stage(ir, info.fragment, Stage::Fragment, info)
        .map_err(|e| format!("Midgard fragment stage: {e}"))?;
    let varyings = crate::opt::eliminate_dead_varyings(&mut vs, &mut fs);
    let vertex = pack_program(&vs).map_err(|e| format!("Midgard vertex stage: {e}"))?;
    let fragment = pack_program(&fs).map_err(|e| format!("Midgard fragment stage: {e}"))?;
    Ok(CompiledMidgardDraw { vertex, fragment, varyings, packed_attributes: vs.packed_attributes })
}

/// Compile one draw stage (`Vertex` or `Fragment`) into packed Midgard VLIW machine code.
pub fn compile_stage(
    ir: &IrModule,
    entry: FuncId,
    stage: Stage,
    info: &SassDrawInfo,
) -> Result<PackedStage, String> {
    pack_program(&prepare_and_lower_stage(ir, entry, stage, info)?)
}

fn prepare_and_lower_stage(
    ir: &IrModule,
    entry: FuncId,
    stage: Stage,
    info: &SassDrawInfo,
) -> Result<MirProg, String> {
    let mut m = ir.clone();
    makepad_shader::shader_ir_precise::lower_precise(&mut m, true);
    makepad_shader::shader_ir_inline::inline_entry(&mut m, entry, 262_144)?;
    makepad_shader::shader_ir_compute::prune_const_ifs(&mut m, entry);
    makepad_shader::shader_ir_opt::optimize_entry(
        &mut m,
        entry,
        makepad_shader::shader_ir_opt::IrOptOptions { fast_math: true },
    );
    lower_stage(&m, entry, stage, info)
}

#[derive(Clone, Debug)]
enum Place {
    /// Flattened 32-bit scalar virtual registers.
    Regs(Vec<VReg>),
    /// Lazy uniform view starting at byte offset `base_byte` inside `cbuf0`.
    /// Read on-demand so unread `DrawPassUniforms` / `DrawListUniforms` fields cost zero regs!
    Uniform { base_byte: u32, ty: TyId },
    /// A non-contiguous set of uniform byte offsets.
    UniformSwizzle(Vec<u32>),
    /// Dynamic runtime array/vector element selection.
    Indexed(Vec<VReg>, VReg),
}

fn flat_len(m: &IrModule, ty: TyId) -> usize {
        match m.get(ty) {
            IrTy::Void => 0,
            IrTy::Array(elem, n) => (*n as usize) * flat_len(m, *elem),
            IrTy::Struct(s) => {
                m.structs[*s as usize].fields.iter().map(|f| flat_len(m, f.ty)).sum()
            }
            IrTy::Mat(cols, rows) => usize::from(*cols) * usize::from(*rows),
            _ => m.lanes(ty).max(1) as usize,
        }
    }

const IF_CONV_MAX_DEPTH: u32 = 3;
const IF_CONV_MAX_STMTS: usize = 32;
const IF_CONV_MAX_EXPRS: usize = 160;
const IF_CONV_MAX_SELECT_LANES: usize = 64;
const IF_CONV_MAX_EXPENSIVE_OPS: usize = 2;

/// The globals with exactly one assignment, whole or in part, in the entry's body.
fn globals_assigned_once(f: &IrFunction) -> Vec<u32> {
    fn walk(f: &IrFunction, stmts: &[Stmt], count: &mut BTreeMap<u32, usize>) {
        for s in stmts {
            match s {
                Stmt::Assign(a, _) | Stmt::CompoundAssign(a, _, _) => {
                    let mut id = *a;
                    loop {
                        id = match f.exprs[id as usize].kind {
                            ExprKind::Global(g) => {
                                *count.entry(g).or_default() += 1;
                                break;
                            }
                            ExprKind::Deref(x) | ExprKind::AddrOf(x) | ExprKind::Field(x, _)
                            | ExprKind::Swizzle(x, ..) | ExprKind::Index(x, _) => x,
                            _ => break,
                        }
                    }
                }
                Stmt::If(_, t, e) => {
                    walk(f, t, count);
                    walk(f, e, count);
                }
                Stmt::For(_, _, _, body) | Stmt::Loop(body) => walk(f, body, count),
                _ => {}
            }
        }
    }
    let mut count = BTreeMap::new();
    walk(f, &f.body, &mut count);
    count.into_iter().filter(|&(_, n)| n == 1).map(|(g, _)| g).collect()
}

fn local_root(f: &IrFunction, mut id: ExprId) -> Option<LocalId> {
    loop {
        id = match f.exprs[id as usize].kind {
            ExprKind::Local(l) => return Some(l),
            ExprKind::Field(x, _) | ExprKind::Swizzle(x, ..) | ExprKind::Index(x, _)
            | ExprKind::Deref(x) | ExprKind::AddrOf(x) => x,
            _ => return None,
        };
    }
}

struct Diamond<'a> {
    f: &'a IrFunction,
    m: &'a IrModule,
    declared: BTreeSet<LocalId>,
    written: BTreeSet<LocalId>,
    statements: usize,
    expressions: usize,
    expensive: usize,
    variable_curves: usize,
}

impl Diamond<'_> {
    fn safe_divisor(&self, id: ExprId) -> bool {
        let e = &self.f.exprs[id as usize];
        match self.m.get(e.ty) {
            IrTy::AbstractFloat | IrTy::Mat(..) => true,
            IrTy::Scalar(s) | IrTy::Vec(_, s) if s.is_float() => true,
            _ => match e.kind {
                ExprKind::Lit(IrLit::AbstractInt(x) | IrLit::I64(x)) => x != 0,
                ExprKind::Lit(IrLit::U64(x)) => x != 0,
                ExprKind::Lit(IrLit::I32(x)) => x != 0,
                ExprKind::Lit(IrLit::U32(x)) => x != 0,
                ExprKind::Lit(IrLit::I16(x)) => x != 0,
                ExprKind::Lit(IrLit::U16(x)) => x != 0,
                ExprKind::Lit(IrLit::I8(x)) => x != 0,
                ExprKind::Lit(IrLit::U8(x)) => x != 0,
                _ => false,
            },
        }
    }

    fn expr(&mut self, id: ExprId) -> Option<()> {
        let mut stack = vec![id];
        while let Some(e) = stack.pop() {
            if e == NO_EXPR { continue; }
            self.expressions += 1;
            if self.expressions > IF_CONV_MAX_EXPRS { return None; }
            let kind = &self.f.exprs[e as usize].kind;
            match kind {
                ExprKind::Call(..) | ExprKind::Sample(_) | ExprKind::TexLoad(..)
                | ExprKind::DepthClip(..) | ExprKind::Error | ExprKind::Range(..) => return None,
                ExprKind::Binary(BinOp::Div | BinOp::Rem, _, b) if !self.safe_divisor(*b) => return None,
                ExprKind::Builtin(b, args) => {
                    use Builtin::*;
                    if !b.speculatable() || matches!(b, Dpdx | Dpdy) { return None; }
                    if *b == Smoothstep && args.iter().take(2)
                        .any(|&a| !matches!(self.f.exprs[a as usize].kind, ExprKind::Lit(_))) {
                        self.variable_curves += 1;
                    }
                    if matches!(b, Sin | Cos | Tan | Sinh | Cosh | Tanh | Asin | Acos | Atan
                        | Atan2 | Exp | Exp2 | Log | Log2 | Pow | Sqrt | InverseSqrt | Length
                        | Distance | Normalize) {
                        self.expensive += 1;
                        if self.expensive > IF_CONV_MAX_EXPENSIVE_OPS { return None; }
                    }
                }
                _ => {}
            }
            expr_children(kind, &mut stack);
        }
        Some(())
    }

    fn join_width(&self) -> usize {
        self.written.difference(&self.declared)
            .map(|&l| flat_len(self.m, self.f.locals[l as usize].ty)).sum()
    }

    fn arms(&mut self, then_b: &[Stmt], else_b: &[Stmt], depth: u32) -> Option<()> {
        let (curves, lookups) = (self.variable_curves, self.expensive);
        self.block(then_b, depth)?;
        self.block(else_b, depth)?;
        // Keep a direct exit around a pair of distance or angle lookups,
        // or a band bounded by two variable-edge smoothsteps.
        if self.variable_curves - curves < 2 && self.expensive - lookups < 2 {
            return Some(());
        }
        if [then_b, else_b].into_iter().any(|arm| {
            let [Stmt::Assign(_, rhs)] = arm else { return false };
            let direct = |id: ExprId| matches!(self.f.exprs[id as usize].kind,
                ExprKind::Lit(_) | ExprKind::Local(_) | ExprKind::Param(_)
                | ExprKind::Global(_) | ExprKind::EntryIn(_));
            match &self.f.exprs[*rhs as usize].kind {
                ExprKind::Construct(args) => args.iter().copied().all(direct),
                _ => direct(*rhs),
            }
        }) {
            return None;
        }
        Some(())
    }

    fn block(&mut self, stmts: &[Stmt], depth: u32) -> Option<()> {
        if depth > IF_CONV_MAX_DEPTH { return None; }
        for stmt in stmts {
            self.statements += 1;
            if self.statements > IF_CONV_MAX_STMTS { return None; }
            match stmt {
                Stmt::Local(l, init) => { self.declared.insert(*l); self.expr(*init)?; }
                Stmt::CompoundAssign(_, BinOp::Div | BinOp::Rem, b) if !self.safe_divisor(*b) => return None,
                Stmt::Assign(a,b) | Stmt::CompoundAssign(a,_,b) => {
                    self.written.insert(local_root(self.f, *a)?);
                    self.expr(*a)?;
                    self.expr(*b)?;
                }
                Stmt::Expr(e) => self.expr(*e)?,
                Stmt::If(c, t, e) => {
                    self.expr(*c)?;
                    // Validate the nested join independently. A large local declared
                    // in the outer arm still contributes lanes at the inner join.
                    let mut declared = core::mem::take(&mut self.declared);
                    let mut written = core::mem::take(&mut self.written);
                    self.arms(t, e, depth + 1)?;
                    if self.join_width() > IF_CONV_MAX_SELECT_LANES { return None; }
                    declared.append(&mut self.declared);
                    written.append(&mut self.written);
                    self.declared = declared;
                    self.written = written;
                }
                _ => return None,
            }
        }
        Some(())
    }
}

fn can_if_convert_if(f: &IrFunction, m: &IrModule, then_b: &[Stmt], else_b: &[Stmt], depth: u32)
    -> Option<BTreeSet<LocalId>>
{
    let mut d = Diamond { f, m, declared: BTreeSet::new(), written: BTreeSet::new(),
        statements: 0, expressions: 0, expensive: 0, variable_curves: 0 };
    d.arms(then_b, else_b, depth)?;
    if d.join_width() > IF_CONV_MAX_SELECT_LANES { return None; }
    d.written.retain(|l| !d.declared.contains(l));
    Some(d.written)
}

fn escaped_locals(f: &IrFunction, m: &IrModule) -> Vec<bool> {
    fn walk(f: &IrFunction, m: &IrModule, stmts: &[Stmt], depth: usize, in_loop: bool,
            declared: &mut [usize], escaped: &mut [bool]) {
        for stmt in stmts {
            match stmt {
                Stmt::Local(l, _) => {
                    declared[*l as usize] = depth;
                    escaped[*l as usize] |= in_loop;
                }
                Stmt::Assign(a, _) | Stmt::CompoundAssign(a, _, _) => {
                    if let Some(l) = local_root(f, *a) {
                        escaped[l as usize] |= in_loop || depth > declared[l as usize];
                    }
                }
                Stmt::If(_, t, e) => {
                    let child = depth + usize::from(can_if_convert_if(f, m, t, e, 1).is_none());
                    walk(f, m, t, child, in_loop, declared, escaped);
                    walk(f, m, e, child, in_loop, declared, escaped);
                }
                Stmt::For(l, _, _, body) => {
                    escaped[*l as usize] = true;
                    walk(f, m, body, depth + 1, true, declared, escaped);
                }
                Stmt::Loop(body) => walk(f, m, body, depth + 1, true, declared, escaped),
                _ => {}
            }
        }
    }
    let mut escaped = vec![false; f.locals.len()];
    walk(f, m, &f.body, 0, false, &mut vec![0; f.locals.len()], &mut escaped);
    escaped
}

enum Assignment {
    Fixed(Place),
    Local { local: usize, lanes: Vec<usize>, index: Option<VReg> },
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
    escaped_cf_write: Vec<bool>,
    pinned_locals: Vec<Vec<VReg>>,
    pinned_vregs: BTreeSet<VReg>,
    if_conv_depth: u32,
    globals: Vec<Option<Place>>,
    /// Vertex stage: registers holding a whole record word, by `(stream, word)`.
    attr_words: BTreeMap<VReg, (u8, u16)>,
    /// Registers of globals with one assignment in the whole entry: a copy stays what it copied.
    assigned_once: BTreeSet<VReg>,
    /// Vertex stage: `(addr, vreg, prec)` collected for `ST_VARY_32` / `ST_VARY_16` epilogue.
    vs_stores: Vec<(u32, VReg, MirPrecision)>,
    /// Fragment stage: `(addr, vreg)` collected for `FragWriteOut` (`r0.xyzw`) epilogue.
    fs_outputs: Vec<(u32, VReg)>,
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
        escaped_cf_write: escaped_locals(f, m),
        pinned_locals: Vec::with_capacity(f.locals.len()),
        pinned_vregs: BTreeSet::new(),
        if_conv_depth: 0,
        globals: Vec::with_capacity(m.globals.len()),
        attr_words: BTreeMap::new(),
        assigned_once: BTreeSet::new(),
        vs_stores: Vec::new(),
        fs_outputs: Vec::new(),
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

    fn c_bits_p(&mut self, bits: u32, p: MirPrecision) -> VReg {
        let d = self.prog.vreg_with_prec(p);
        self.prog.push(MirOp::Const { dst: d, bits });
        d
    }

    fn c_bits(&mut self, bits: u32) -> VReg {
        self.c_bits_p(bits, MirPrecision::F32)
    }

    fn c_f32(&mut self, v: f32) -> VReg {
        self.c_bits(v.to_bits())
    }

    fn c_f16(&mut self, v: f32) -> VReg {
        let q = f16_to_f32(f32_to_f16(v));
        self.c_bits_p(q.to_bits(), MirPrecision::F16)
    }

    fn c_float(&mut self, v: f32, p: MirPrecision) -> VReg {
        if p == MirPrecision::F16 {
            self.c_f16(v)
        } else {
            self.c_f32(v)
        }
    }

    fn c_u32(&mut self, v: u32) -> VReg {
        self.c_bits(v)
    }

    fn c_i32(&mut self, v: i32) -> VReg {
        self.c_bits(v as u32)
    }

    fn mov(&mut self, dst: VReg, src: VReg) {
        match self.attr_words.get(&src) {
            Some(&word) if self.assigned_once.contains(&dst) => { self.attr_words.insert(dst, word); }
            _ => { self.attr_words.remove(&dst); }
        }
        self.prog.push(MirOp::Mov { dst, src });
    }

    fn un_p(&mut self, op: AluOp, src: VReg, mod1: SrcMod, outmod: OutMod, p: MirPrecision) -> VReg {
        // The lookup unit takes 32-bit lanes only and never narrows (spec sections 7.1 and 7.2).
        if p == MirPrecision::F16 && op.preferred_unit() == AluUnit::Vlut {
            let tmp = self.prog.vreg();
            self.prog.push(MirOp::Unary { op, dst: tmp, src, mod1, outmod });
            let dst = self.prog.vreg_with_prec(MirPrecision::F16);
            self.mov(dst, tmp);
            return dst;
        }
        let dst_p = if op.is_integer_out() && !op.supports_f16() {
            MirPrecision::F32
        } else {
            p
        };
        let dst = self.prog.vreg_with_prec(dst_p);
        self.prog.push(MirOp::Unary { op, dst, src, mod1, outmod });
        dst
    }

    fn un(&mut self, op: AluOp, src: VReg, mod1: SrcMod, outmod: OutMod) -> VReg {
        self.un_p(op, src, mod1, outmod, MirPrecision::F32)
    }

    fn bin_p(&mut self, op: AluOp, a: VReg, b: VReg, p: MirPrecision) -> VReg {
        let dst_p = if op.is_integer_out() && !op.supports_f16() {
            MirPrecision::F32
        } else {
            p
        };
        let dst = self.prog.vreg_with_prec(dst_p);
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

    fn bin(&mut self, op: AluOp, a: VReg, b: VReg) -> VReg {
        self.bin_p(op, a, b, MirPrecision::F32)
    }

    fn bin_mod_p(
        &mut self,
        op: AluOp,
        a: VReg,
        mod_a: SrcMod,
        b: VReg,
        mod_b: SrcMod,
        p: MirPrecision,
    ) -> VReg {
        let dst_p = if op.is_integer_out() && !op.supports_f16() {
            MirPrecision::F32
        } else {
            p
        };
        let dst = self.prog.vreg_with_prec(dst_p);
        self.prog.push(MirOp::Binary { op, dst, a, b, mod_a, mod_b, outmod: OutMod::None });
        dst
    }

    fn fadd_p(&mut self, a: VReg, b: VReg, p: MirPrecision) -> VReg {
        self.bin_p(AluOp::Fadd, a, b, p)
    }
    fn fsub_p(&mut self, a: VReg, b: VReg, p: MirPrecision) -> VReg {
        self.bin_mod_p(AluOp::Fadd, a, SrcMod::NONE, b, SrcMod::NEG, p)
    }
    fn fmul_p(&mut self, a: VReg, b: VReg, p: MirPrecision) -> VReg {
        self.bin_p(AluOp::Fmul, a, b, p)
    }
    fn fdiv_p(&mut self, a: VReg, b: VReg, p: MirPrecision) -> VReg {
        // VLUT `Frcp` stays `Bits32` (widening `b` for free); `Fmul` narrows to `p` directly!
        let inv = self.un_p(AluOp::Frcp, b, SrcMod::NONE, OutMod::None, MirPrecision::F32);
        self.fmul_p(a, inv, p)
    }
    fn fneg_p(&mut self, x: VReg, p: MirPrecision) -> VReg {
        self.un_p(AluOp::Fmov, x, SrcMod::NEG, OutMod::None, p)
    }
    fn fabs_p(&mut self, x: VReg, p: MirPrecision) -> VReg {
        self.un_p(AluOp::Fmov, x, SrcMod::ABS, OutMod::None, p)
    }

    fn fadd(&mut self, a: VReg, b: VReg) -> VReg {
        self.fadd_p(a, b, MirPrecision::F32)
    }
    fn fsub(&mut self, a: VReg, b: VReg) -> VReg {
        self.fsub_p(a, b, MirPrecision::F32)
    }
    fn fmul(&mut self, a: VReg, b: VReg) -> VReg {
        self.fmul_p(a, b, MirPrecision::F32)
    }
    fn fdiv(&mut self, a: VReg, b: VReg) -> VReg {
        self.fdiv_p(a, b, MirPrecision::F32)
    }
    fn fneg(&mut self, x: VReg) -> VReg {
        self.fneg_p(x, MirPrecision::F32)
    }
    fn fabs(&mut self, x: VReg) -> VReg {
        self.fabs_p(x, MirPrecision::F32)
    }
    fn select_p(&mut self, cond: VReg, a: VReg, b: VReg, p: MirPrecision) -> VReg {
        let dst = self.prog.vreg_with_prec(p);
        self.prog.push(MirOp::Select { dst, cond, a, b });
        dst
    }
    fn select(&mut self, cond: VReg, a: VReg, b: VReg) -> VReg {
        let p = if self.prog.prec(a) == MirPrecision::F16 && self.prog.prec(b) == MirPrecision::F16 {
            MirPrecision::F16
        } else {
            MirPrecision::F32
        };
        self.select_p(cond, a, b, p)
    }

    fn flat_len(&self, ty: TyId) -> usize {
        flat_len(self.m, ty)
    }

    fn prec_of(&self, ty: TyId) -> MirPrecision {
        match self.m.get(ty) {
            IrTy::Scalar(IrScalar::F16) | IrTy::Vec(_, IrScalar::F16) => MirPrecision::F16,
            _ => MirPrecision::F32,
        }
    }

    fn flat_precs(&self, ty: TyId) -> Vec<MirPrecision> {
        let mut out = Vec::new();
        fn push_precs(m: &IrModule, ty: TyId, out: &mut Vec<MirPrecision>) {
            match m.get(ty) {
                IrTy::Void => {}
                IrTy::Array(elem, n) => {
                    for _ in 0..(*n as usize) {
                        push_precs(m, *elem, out);
                    }
                }
                IrTy::Struct(s) => {
                    for f in &m.structs[*s as usize].fields {
                        push_precs(m, f.ty, out);
                    }
                }
                IrTy::Mat(cols, rows) => {
                    out.resize(out.len() + usize::from(*cols) * usize::from(*rows), MirPrecision::F32);
                }
                IrTy::Scalar(IrScalar::F16) => out.push(MirPrecision::F16),
                IrTy::Vec(n, IrScalar::F16) => {
                    out.resize(out.len() + usize::from(*n), MirPrecision::F16);
                }
                _ => {
                    out.resize(out.len() + m.lanes(ty).max(1) as usize, MirPrecision::F32);
                }
            }
        }
        push_precs(self.m, ty, &mut out);
        out
    }

    fn global_elem_prec(&self, gi: u32) -> MirPrecision {
        let ty = self.m.globals[gi as usize].ty;
        match self.m.get(ty) {
            IrTy::Array(elem, _) => self.prec_of(*elem),
            _ => self.prec_of(ty),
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

    fn fresh_regs_for_ty(&mut self, ty: TyId) -> Vec<VReg> {
        self.flat_precs(ty)
            .into_iter()
            .map(|p| self.prog.vreg_with_prec(p))
            .collect()
    }

    fn zero_regs_for_ty(&mut self, ty: TyId) -> Vec<VReg> {
        self.flat_precs(ty)
            .into_iter()
            .map(|p| self.c_bits_p(0, p))
            .collect()
    }

    /// Read `words` contiguous 32-bit uniform words starting at byte offset `base_byte` in `cbuf0`.
    /// Bytes `0..32` are reserved for Midgard's vertex viewport scale/offset transform, so shader
    /// uniforms start at `cbuf0 + 32`. All reads load 16 bytes from uniform buffer 0.
    fn read_uniform_words(&mut self, base_byte: u32, words: usize) -> Vec<VReg> {
        let base_byte = base_byte + crate::binary::VIEWPORT_PREFIX_BYTES;
        let mut out = Vec::with_capacity(words);
        let mut k = 0usize;
        while k < words {
            let byte_off = base_byte + (k as u32) * 4;
            let vec4_idx = byte_off / 16;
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
        let mut vary_groups: BTreeMap<u16, (VaryInterp, MirPrecision, [Option<(u32, usize)>; 4])> = BTreeMap::new();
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
                    let prec = self.global_elem_prec(l.global);
                    if let Some(entry) = vary_groups.get_mut(&vary_idx) {
                        if entry.0 != interp {
                            return Err(format!(
                                "Midgard varying slot {vary_idx} mixes interpolation modes {:?} and {:?}",
                                entry.0, interp
                            ));
                        }
                        if entry.1 != prec {
                            return Err(format!(
                                "Midgard varying slot {vary_idx} mixes F32 and F16 precision"
                            ));
                        }
                        entry.2[lane] = Some((l.global, l.comp as usize));
                    } else {
                        let mut slots = [None; 4];
                        slots[lane] = Some((l.global, l.comp as usize));
                        vary_groups.insert(vary_idx, (interp, prec, slots));
                    }
                }
            }
        }

        // Allocate VRegs for all non-uniform used globals first (preserving `IrScalar::F16`).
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
            if let Some(slot) = self.info.textures.iter().position(|t| t.global == gi) {
                let r = self.c_u32(slot as u32);
                self.globals.push(Some(Place::Regs(vec![r])));
                continue;
            }
            let regs = self.fresh_regs_for_ty(g.ty);
            global_regs[i] = Some(regs.clone());
            self.globals.push(Some(Place::Regs(regs)));
        }

        if self.stage == Stage::Vertex {
            for g in globals_assigned_once(self.f) {
                self.assigned_once.extend(global_regs[g as usize].iter().flatten());
            }
        }

        // Emit batched prologue loads into those VRegs.
        for (attr_idx, slots) in attr_groups {
            let mut dsts = [None; 4];
            for (lane, entry) in slots.into_iter().enumerate() {
                if let Some((gi, comp)) = entry {
                    if let Some(regs) = &global_regs[gi as usize] {
                        if comp < regs.len() {
                            dsts[lane] = Some(regs[comp]);
                            let geometry_attrs = self.info.geometry_words.div_ceil(4) as u16;
                            let (stream, first) = if attr_idx < geometry_attrs { (0, 0) } else { (1, geometry_attrs) };
                            self.attr_words.insert(regs[comp], (stream, (attr_idx - first) * 4 + lane as u16));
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

        for (vary_idx, (interp, prec, slots)) in vary_groups {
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
            self.prog.push(MirOp::LoadVaryVec4 { dsts, vary_index: vary_idx, interp, prec });
        }

        // Record vertex stores & fragment output globals for the epilogue.
        if self.stage == Stage::Vertex {
            for l in &self.info.varyings {
                if let Some(regs) = &global_regs[l.global as usize] {
                    if (l.comp as usize) < regs.len() {
                        let prec = self.global_elem_prec(l.global);
                        self.vs_stores.push((l.addr, regs[l.comp as usize], prec));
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

        // Allocate locals lazily (pack.rs inserts zero-init only if a lane is ever read before write).
        self.pinned_vregs.extend(global_regs.iter().flatten().flatten().copied());
        for (i, loc) in self.f.locals.iter().enumerate() {
            let regs = self.fresh_regs_for_ty(loc.ty);
            if self.escaped_cf_write[i] {
                self.pinned_vregs.extend(regs.iter().copied());
                self.pinned_locals.push(regs.clone());
            } else {
                self.pinned_locals.push(Vec::new());
            }
            self.locals.push(Place::Regs(regs));
        }

        Ok(())
    }

    fn epilogue(&mut self) -> Result<(), String> {
        match self.stage {
            Stage::Vertex => {
                // Group position (slot 0, always F32) and generic varyings (slot 1..) into 4-lane stores.
                let mut groups: BTreeMap<u16, (MirPrecision, [Option<VReg>; 4])> = BTreeMap::new();
                for &(addr, reg, prec) in &self.vs_stores {
                    if addr >= SASS_ATTR_POSITION && addr < SASS_ATTR_POSITION + 16 {
                        let lane = ((addr - SASS_ATTR_POSITION) / 4) as usize;
                        groups.entry(0).or_insert((MirPrecision::F32, [None; 4])).1[lane] = Some(reg);
                    } else if addr >= SASS_ATTR_GENERIC {
                        let rel = addr - SASS_ATTR_GENERIC;
                        let vary_idx = 1 + (rel / 16) as u16;
                        let lane = ((rel % 16) / 4) as usize;
                        if let Some(entry) = groups.get_mut(&vary_idx) {
                            if entry.0 != prec {
                                return Err(format!(
                                    "Midgard vertex varying slot {vary_idx} mixes F32 and F16 precision"
                                ));
                            }
                            entry.1[lane] = Some(reg);
                        } else {
                            let mut srcs = [None; 4];
                            srcs[lane] = Some(reg);
                            groups.insert(vary_idx, (prec, srcs));
                        }
                    }
                }
                if !groups.contains_key(&0) {
                    return Err("vertex stage does not write vertex_pos".into());
                }
                for (vary_index, (prec, mut srcs)) in groups {
                    if vary_index == 0 {
                        // ARM Midgard (Mali-T860) has no fixed-function viewport transform:
                        // transform NDC clip-space `gl_Position` to window coordinates
                        // `(x_px, y_px, z_win, 1/w)` using `vp_scale` (`r23`, cbuf0[0..16])
                        // and `vp_offset` (`r22`, cbuf0[16..32])!
                        let cx = srcs[0].unwrap_or_else(|| self.c_f32(0.0));
                        let cy = srcs[1].unwrap_or_else(|| self.c_f32(0.0));
                        let cz = srcs[2].unwrap_or_else(|| self.c_f32(0.0));
                        let cw = srcs[3].unwrap_or_else(|| self.c_f32(1.0));
                        let inv_w = self.un(AluOp::Frcp, cw, SrcMod::NONE, OutMod::None);
                        self.prog.ubo_count = self.prog.ubo_count.max(1);
                        let sx = self.prog.vreg();
                        let sy = self.prog.vreg();
                        let sz = self.prog.vreg();
                        self.prog.push(MirOp::LoadUboVec4 {
                            dsts: [Some(sx), Some(sy), Some(sz), None],
                            ubo_idx: 0,
                            byte_offset: 0,
                        });
                        let ox = self.prog.vreg();
                        let oy = self.prog.vreg();
                        let oz = self.prog.vreg();
                        self.prog.push(MirOp::LoadUboVec4 {
                            dsts: [Some(ox), Some(oy), Some(oz), None],
                            ubo_idx: 0,
                            byte_offset: 16,
                        });
                        let ndc_x = self.fmul(cx, inv_w);
                        let ndc_y = self.fmul(cy, inv_w);
                        let ndc_z = self.fmul(cz, inv_w);
                        let mx = self.fmul(ndc_x, sx);
                        let my = self.fmul(ndc_y, sy);
                        let mz = self.fmul(ndc_z, sz);
                        let wx = self.fadd(mx, ox);
                        let wy = self.fadd(my, oy);
                        let wz = self.fadd(mz, oz);
                        srcs = [Some(wx), Some(wy), Some(wz), Some(inv_w)];
                    }
                    self.prog.push(MirOp::StoreVaryVec4 { srcs, vary_index, prec });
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
                    self.bind_local(*l as usize, val)?;
                }
            }
            Stmt::Assign(lhs, rhs) => {
                let val = self.eval(*rhs)?;
                let target = self.assignment(*lhs)?;
                self.assign(target, val)?;
            }
            Stmt::CompoundAssign(lhs, op, rhs) => {
                let target = self.assignment(*lhs)?;
                let place = match &target {
                    Assignment::Fixed(place) => place.clone(),
                    Assignment::Local { local, lanes, index } => {
                        let regs = lanes.iter().map(|&i| self.local_regs(*local)[i]).collect();
                        match index { Some(idx) => Place::Indexed(regs, *idx), None => Place::Regs(regs) }
                    }
                };
                let cur = self.load_place(&place)?;
                let r = self.eval(*rhs)?;
                let lty = self.f.ty_of(*lhs);
                let rty = self.f.ty_of(*rhs);
                let res = self.apply_binary(*op, lty, &cur, rty, &r, lty)?;
                self.assign(target, res)?;
            }
            Stmt::Expr(e) => {
                if *e != NO_EXPR {
                    let _ = self.eval(*e)?;
                }
            }
            Stmt::If(cond, then_b, else_b) => {
                let c = self.eval(*cond)?[0];
                if let Some(join) = can_if_convert_if(self.f, self.m, then_b, else_b, self.if_conv_depth + 1) {
                    return self.convert_diamond(c, then_b, else_b, &join);
                }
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
                self.store_place(&var_place, &mut [start_v])?;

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
                self.store_place(&var_place, &mut [next_i])?;
                self.prog.push(MirOp::Jump(head_lbl));
                self.prog.push(MirOp::Label(end_lbl));
            }
            Stmt::Loop(body) => {
                // Skip emitting a dead backward `Jump(head_lbl)` when a surviving one-shot loop
                // has no `continue` and unconditionally exits at the end (prevents fake back-edges
                // from inflating register liveness in `allocate_lanes`).
                let has_outer_cont = loop_has_outer_continue(body);
                let ends_term = matches!(
                    body.last(),
                    Some(Stmt::Break | Stmt::Return(_) | Stmt::Discard)
                );
                let head_lbl = self.prog.label();
                let end_lbl = self.prog.label();
                if has_outer_cont || !ends_term {
                    self.prog.push(MirOp::Label(head_lbl));
                }
                self.loops.push(LoopTargets { break_lbl: end_lbl, cont_lbl: head_lbl });
                self.stmts(body)?;
                self.loops.pop();
                if has_outer_cont || !ends_term {
                    self.prog.push(MirOp::Jump(head_lbl));
                }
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

    fn local_regs(&self, l: usize) -> &[VReg] {
        let Place::Regs(regs) = &self.locals[l] else { unreachable!() };
        regs
    }

    fn snapshot_if_pinned(&mut self, v: VReg) -> VReg {
        if self.pinned_vregs.contains(&v) { self.snapshot(v) } else { v }
    }

    fn snapshot(&mut self, v: VReg) -> VReg {
        let fresh = self.prog.vreg_with_prec(self.prog.prec(v));
        self.mov(fresh, v);
        if let Some(&word) = self.attr_words.get(&v) { self.attr_words.insert(fresh, word); }
        fresh
    }

    // A vector assignment reads the whole RHS before writing any lane.
    // Save just the inputs a preceding lane would overwrite, once each.
    fn move_lanes(&mut self, dsts: &[VReg], vals: &mut [VReg]) {
        debug_assert_eq!(dsts.len(), vals.len());
        if dsts.len() > 1 {
            let mut written = BTreeMap::new();
            for (&dst, src) in dsts.iter().zip(vals.iter_mut()) {
                if let Some(saved) = written.get_mut(src) {
                    *src = *Option::get_or_insert_with(saved, || self.snapshot(*src));
                }
                if dst != *src { written.entry(dst).or_insert(None); }
            }
        }
        for (&dst, &src) in dsts.iter().zip(vals.iter()) {
            if dst != src { self.mov(dst, src); }
        }
    }

    fn bind_local(&mut self, l: usize, mut vals: Vec<VReg>) -> Result<(), String> {
        if self.local_regs(l).len() != vals.len() { return Err("local assignment width mismatch".into()); }
        if self.if_conv_depth > 0 || !self.escaped_cf_write[l] {
            self.locals[l] = Place::Regs(vals.into_iter().map(|v| self.snapshot_if_pinned(v)).collect());
        } else {
            let pinned = self.pinned_locals[l].clone();
            self.move_lanes(&pinned, &mut vals);
            self.locals[l] = Place::Regs(pinned);
        }
        Ok(())
    }

    fn convert_diamond(&mut self, c: VReg, t: &[Stmt], e: &[Stmt], join: &BTreeSet<LocalId>) -> Result<(), String> {
        let capture = |s: &Self| -> Vec<Vec<VReg>> {
            join.iter().map(|&l| s.local_regs(l as usize).to_vec()).collect()
        };
        let before = capture(self);
        self.if_conv_depth += 1;
        self.stmts(t)?;
        let then_vals = capture(self);
        for (&l, regs) in join.iter().zip(before) { self.locals[l as usize] = Place::Regs(regs); }
        self.stmts(e)?;
        self.if_conv_depth -= 1;
        let mut merged = Vec::new();
        for ((&l, yes), no) in join.iter().zip(then_vals).zip(capture(self)) {
            let vals = yes.into_iter().zip(no).map(|(a,b)| {
                if a == b { self.snapshot_if_pinned(a) } else { self.select(c,a,b) }
            }).collect();
            merged.push((l as usize, vals));
        }
        for (l, vals) in merged { self.bind_local(l, vals)?; }
        Ok(())
    }

    fn assignment(&mut self, id: ExprId) -> Result<Assignment, String> {
        let Some(l) = local_root(self.f, id) else { return self.place(id).map(Assignment::Fixed); };
        let local = l as usize;
        if self.if_conv_depth == 0 && self.escaped_cf_write[local] {
            return self.place(id).map(Assignment::Fixed);
        }
        let mut path = Vec::new();
        let mut base = id;
        while !matches!(self.f.exprs[base as usize].kind, ExprKind::Local(_)) {
            path.push(base);
            base = match self.f.exprs[base as usize].kind {
                ExprKind::Field(x,_) | ExprKind::Swizzle(x,..) | ExprKind::Index(x,_)
                | ExprKind::Deref(x) | ExprKind::AddrOf(x) => x,
                _ => unreachable!(),
            };
        }
        let mut lanes: Vec<usize> = (0..self.local_regs(local).len()).collect();
        let mut index = None;
        for expr in path.into_iter().rev() {
            match self.f.exprs[expr as usize].kind {
                ExprKind::Field(base, f) => {
                    let (off, ty) = self.field_word_offset(self.f.ty_of(base), f)?;
                    lanes = lanes[off..off + self.flat_len(ty)].to_vec();
                }
                ExprKind::Swizzle(_, sw, n) => {
                    lanes = sw[..n as usize].iter().map(|&i| lanes[i as usize]).collect();
                }
                ExprKind::Index(_, i) => {
                    let width = self.flat_len(self.f.ty_of(expr));
                    if let Some(k) = const_index(self.f, i) {
                        let start = k as usize * width;
                        lanes = lanes.get(start..start + width).ok_or("local index out of bounds")?.to_vec();
                    } else if width == 1 {
                        index = Some(self.eval(i)?[0]);
                    } else { return Err("dynamic indexing only supported on scalar arrays/vectors".into()); }
                }
                _ => {}
            }
        }
        Ok(Assignment::Local { local, lanes, index })
    }

    fn assign(&mut self, target: Assignment, mut vals: Vec<VReg>) -> Result<(), String> {
        match target {
            Assignment::Fixed(place) => self.store_place(&place, &mut vals),
            Assignment::Local { local, lanes, index } => {
                let mut regs = self.local_regs(local).to_vec();
                if let Some(idx) = index {
                    if vals.len() != 1 { return Err("indexed assignment width mismatch".into()); }
                    for (i, k) in lanes.into_iter().enumerate() {
                        let n = self.c_u32(i as u32);
                        let eq = self.bin(AluOp::Ieq, idx, n);
                        regs[k] = self.select(eq, vals[0], regs[k]);
                    }
                } else {
                    if vals.len() != lanes.len() { return Err("local assignment width mismatch".into()); }
                    for (k,v) in lanes.into_iter().zip(vals) { regs[k] = self.snapshot_if_pinned(v); }
                }
                self.locals[local] = Place::Regs(regs);
                Ok(())
            }
        }
    }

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
                let sw = &lanes[..*count as usize];
                match self.place(*base)? {
                    Place::Regs(r) => Ok(Place::Regs(sw.iter().map(|&i| r[i as usize]).collect())),
                    Place::Uniform { base_byte, .. } => Ok(Place::UniformSwizzle(
                        sw.iter().map(|&i| base_byte + u32::from(i) * 4).collect(),
                    )),
                    _ => Err("nested swizzle place unsupported".into()),
                }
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
            Place::UniformSwizzle(offsets) => {
                Ok(offsets.iter().map(|&off| self.read_uniform_words(off, 1)[0]).collect())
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

    fn store_place(&mut self, p: &Place, vals: &mut [VReg]) -> Result<(), String> {
        match p {
            Place::Regs(dsts) => {
                if dsts.len() != vals.len() {
                    return Err(format!(
                        "assignment width mismatch: {} vs {}",
                        dsts.len(),
                        vals.len()
                    ));
                }
                self.move_lanes(dsts, vals);
                Ok(())
            }
            Place::Indexed(regs, idx) => {
                let idx = if regs.contains(idx) { self.snapshot(*idx) } else { *idx };
                let v = vals[0];
                for (i, &r) in regs.iter().enumerate() {
                    let ci = self.c_u32(i as u32);
                    let eq = self.bin(AluOp::Ieq, idx, ci);
                    let next = self.select(eq, v, r);
                    self.mov(r, next);
                }
                Ok(())
            }
            Place::Uniform { .. } | Place::UniformSwizzle(_) => Err("cannot assign to a uniform".into()),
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
                // Streaming uniform `Mat * Vec`: evaluate `b` first and load one matrix column at
                // a time right before its 4-wide SIMD `Fmul`/`Fma` (cuts matrix register pressure
                // from 4 vec4 regs -> 1 vec4 reg, keeping `DrawQuad` VS inside `<= 4` work regs!).
                if op == BinOp::Mul {
                    if let (IrTy::Mat(cols, rows), IrTy::Vec(_, _)) = (self.m.get(aty), self.m.get(bty)) {
                        if let Ok(Place::Uniform { base_byte, .. }) = self.place(a_e) {
                            let (c, r) = (*cols as usize, *rows as usize);
                            let b = self.eval(b_e)?;
                            let col_stride = if r == 2 { 8u32 } else { 16u32 };
                            let col0 = self.read_uniform_words(base_byte, r);
                            let mut acc: Vec<VReg> =
                                (0..r).map(|row| self.fmul(col0[row], b[0])).collect();
                            for col in 1..c {
                                let col_v = self.read_uniform_words(base_byte + (col as u32) * col_stride, r);
                                let prods: Vec<VReg> =
                                    (0..r).map(|row| self.fmul(col_v[row], b[col])).collect();
                                for row in 0..r {
                                    acc[row] = self.fadd(acc[row], prods[row]);
                                }
                            }
                            return Ok(acc);
                        }
                    }
                }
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
        let sc = self.scalar_of(ty);
        if sc == IrScalar::F16 {
            let v = match lit {
                IrLit::F16(v) | IrLit::F32(v) | IrLit::BF16(v) => v,
                IrLit::AbstractFloat(v) => v as f32,
                IrLit::AbstractInt(v) | IrLit::I64(v) => v as f32,
                IrLit::U64(v) => v as f32,
                IrLit::I32(v) => v as f32,
                IrLit::U32(v) => v as f32,
                IrLit::I16(v) => v as f32,
                IrLit::U16(v) => v as f32,
                IrLit::I8(v) => v as f32,
                IrLit::U8(v) => v as f32,
                IrLit::Bool(b) => if b { 1.0 } else { 0.0 },
            };
            return Ok(self.c_f16(v));
        }
        if let IrLit::F16(v) = lit {
            return Ok(self.c_f16(v));
        }
        let bits = match lit {
            IrLit::Bool(b) => u32::from(b),
            IrLit::F32(v) | IrLit::F16(v) | IrLit::BF16(v) => v.to_bits(),
            IrLit::I32(v) => v as u32,
            IrLit::U32(v) => v,
            IrLit::I8(v) => (v as i32) as u32,
            IrLit::U8(v) => v as u32,
            IrLit::I16(v) => (v as i32) as u32,
            IrLit::U16(v) => v as u32,
            IrLit::AbstractInt(v) => match sc {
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
        let target_precs = self.flat_precs(ty);
        let target = target_precs.len();
        if flat.is_empty() {
            return Ok(self.zero_regs_for_ty(ty));
        }
        if flat.len() == 1 && target > 1 {
            match self.m.get(ty) {
                IrTy::Mat(cols, rows) => {
                    // Scalar matrix constructor puts scalar on diagonal.
                    let (c, r) = (*cols as usize, *rows as usize);
                    let diag = if self.prog.prec(flat[0]) != MirPrecision::F32 {
                        let d = self.prog.vreg();
                        self.mov(d, flat[0]);
                        d
                    } else {
                        flat[0]
                    };
                    let z = self.c_f32(0.0);
                    let mut out = Vec::with_capacity(c * r);
                    for col in 0..c {
                        for row in 0..r {
                            out.push(if col == row { diag } else { z });
                        }
                    }
                    return Ok(out);
                }
                _ => {
                    let elem = if self.prog.prec(flat[0]) != target_precs[0] {
                        let d = self.prog.vreg_with_prec(target_precs[0]);
                        self.mov(d, flat[0]);
                        d
                    } else {
                        flat[0]
                    };
                    return Ok(vec![elem; target]);
                }
            }
        }
        // Coerce any lane whose precision differs from `ty` (e.g. mixed `vec4h`/`vec4f` construction).
        for (slot, &want_p) in flat.iter_mut().zip(target_precs.iter()) {
            if self.prog.prec(*slot) != want_p {
                let d = self.prog.vreg_with_prec(want_p);
                self.mov(d, *slot);
                *slot = d;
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
                (IrScalar::F32, IrScalar::F16) => {
                    let d = self.prog.vreg_with_prec(MirPrecision::F16);
                    self.mov(d, v);
                    d
                }
                (IrScalar::F16, IrScalar::F32) => {
                    let d = self.prog.vreg_with_prec(MirPrecision::F32);
                    self.mov(d, v);
                    d
                }
                (IrScalar::F32 | IrScalar::F16, IrScalar::I32) => {
                    self.un(AluOp::F2i, v, SrcMod::NONE, OutMod::None)
                }
                (IrScalar::F32 | IrScalar::F16, IrScalar::U32) => {
                    self.un(AluOp::F2u, v, SrcMod::NONE, OutMod::None)
                }
                (IrScalar::I32, IrScalar::F32) => self.un(AluOp::I2f, v, SrcMod::NONE, OutMod::None),
                (IrScalar::I32, IrScalar::F16) => {
                    self.un_p(AluOp::I2f, v, SrcMod::NONE, OutMod::None, MirPrecision::F16)
                }
                (IrScalar::U32 | IrScalar::Bool, IrScalar::F32) => {
                    self.un(AluOp::U2f, v, SrcMod::NONE, OutMod::None)
                }
                (IrScalar::U32 | IrScalar::Bool, IrScalar::F16) => {
                    self.un_p(AluOp::U2f, v, SrcMod::NONE, OutMod::None, MirPrecision::F16)
                }
                (IrScalar::F32 | IrScalar::F16, IrScalar::Bool) => {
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
        let p = self.prec_of(ty);
        let mut out = Vec::with_capacity(xs.len());
        for x in xs {
            let r = match op {
                UnOp::Neg if sc.is_float() => self.fneg_p(x, p),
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
        out_ty: TyId,
    ) -> Result<Vec<VReg>, String> {
        // Matrix multiplications (`Mat * Vec`, `Vec * Mat`, `Mat * Mat`).
        if op == BinOp::Mul {
            match (self.m.get(aty), self.m.get(bty)) {
                (IrTy::Mat(cols, rows), IrTy::Vec(_, _)) => {
                    // Column-wise accumulation (`col0 * v.x + col1 * v.y + ...`): each step is a
                    // contiguous 4-wide SIMD `Fmul` / `Fma` across the column vector (`4` cycles
                    // instead of `32+` scalar ops for `mat4 * vec4`!).
                    let (c, r) = (*cols as usize, *rows as usize);
                    let mut acc: Vec<VReg> = (0..r).map(|row| self.fmul(a[row], b[0])).collect();
                    for col in 1..c {
                        let prods: Vec<VReg> =
                            (0..r).map(|row| self.fmul(a[col * r + row], b[col])).collect();
                        for row in 0..r {
                            acc[row] = self.fadd(acc[row], prods[row]);
                        }
                    }
                    return Ok(acc);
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
                        let mut acc: Vec<VReg> =
                            (0..ar).map(|row| self.fmul(a[row], b[col * br])).collect();
                        for k in 1..ac {
                            let prods: Vec<VReg> =
                                (0..ar).map(|row| self.fmul(a[k * ar + row], b[col * br + k])).collect();
                            for row in 0..ar {
                                acc[row] = self.fadd(acc[row], prods[row]);
                            }
                        }
                        out.extend(acc);
                    }
                    return Ok(out);
                }
                _ => {}
            }
        }

        let sc = self.scalar_of(aty);
        let p = self.prec_of(out_ty);
        let n = a.len().max(b.len());
        // Vector-step-first float division so `vec2`/`vec4` divisions pack all `Frcp` / `Fmul`!
        if op == BinOp::Div && sc.is_float() && n > 1 {
            let invs: Vec<VReg> = if b.len() == 1 {
                let inv = self.un_p(AluOp::Frcp, b[0], SrcMod::NONE, OutMod::None, MirPrecision::F32);
                vec![inv; n]
            } else {
                (0..n)
                    .map(|i| self.un_p(AluOp::Frcp, b[i.min(b.len() - 1)], SrcMod::NONE, OutMod::None, MirPrecision::F32))
                    .collect()
            };
            return Ok((0..n)
                .map(|i| self.fmul_p(a[i.min(a.len() - 1)], invs[i], p))
                .collect());
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let x = a[i.min(a.len() - 1)];
            let y = b[i.min(b.len() - 1)];
            let r = match op {
                BinOp::Add if sc.is_float() => self.fadd_p(x, y, p),
                BinOp::Sub if sc.is_float() => self.fsub_p(x, y, p),
                BinOp::Mul if sc.is_float() => self.fmul_p(x, y, p),
                BinOp::Div if sc.is_float() => self.fdiv_p(x, y, p),
                BinOp::Rem if sc.is_float() => {
                    // x - y * trunc(x / y)
                    let q = self.fdiv_p(x, y, p);
                    let t = self.un_p(AluOp::Ftrunc, q, SrcMod::NONE, OutMod::None, p);
                    let prod = self.fmul_p(y, t, p);
                    self.fsub_p(x, prod, p)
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
        let p = self.prec_of(ty);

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
            Builtin::Abs if sc.is_float() => per_lane1(self, &vals[0], |s, x| s.fabs_p(x, p)),
            Builtin::Abs => per_lane1(self, &vals[0], |s, x| {
                let z = s.c_i32(0);
                let neg = s.bin(AluOp::Isub, z, x);
                s.bin(AluOp::Imax, x, neg)
            }),
            Builtin::Min if sc.is_float() => {
                per_lane2(self, &vals[0], &vals[1], |s, x, y| s.bin_p(AluOp::Fmin, x, y, p))
            }
            Builtin::Min => per_lane2(self, &vals[0], &vals[1], |s, x, y| {
                s.bin(if sc.is_signed() { AluOp::Imin } else { AluOp::Umin }, x, y)
            }),
            Builtin::Max if sc.is_float() => {
                per_lane2(self, &vals[0], &vals[1], |s, x, y| s.bin_p(AluOp::Fmax, x, y, p))
            }
            Builtin::Max => per_lane2(self, &vals[0], &vals[1], |s, x, y| {
                s.bin(if sc.is_signed() { AluOp::Imax } else { AluOp::Umax }, x, y)
            }),
            Builtin::Clamp if sc.is_float() => {
                // Vector-step-first so `vec2`/`vec4` clamps pack into 1 SIMD `Fmax` + 1 SIMD `Fmin`!
                let (xs, los, his) = (&vals[0], &vals[1], &vals[2]);
                let n = xs.len().max(los.len()).max(his.len());
                let t: Vec<VReg> = (0..n)
                    .map(|i| self.bin_p(AluOp::Fmax, xs[i.min(xs.len() - 1)], los[i.min(los.len() - 1)], p))
                    .collect();
                (0..n)
                    .map(|i| self.bin_p(AluOp::Fmin, t[i], his[i.min(his.len() - 1)], p))
                    .collect()
            }
            Builtin::Clamp => {
                let (xs, los, his) = (&vals[0], &vals[1], &vals[2]);
                let n = xs.len().max(los.len()).max(his.len());
                let (max_op, min_op) = if sc.is_signed() {
                    (AluOp::Imax, AluOp::Imin)
                } else {
                    (AluOp::Umax, AluOp::Umin)
                };
                let t: Vec<VReg> = (0..n)
                    .map(|i| self.bin(max_op, xs[i.min(xs.len() - 1)], los[i.min(los.len() - 1)]))
                    .collect();
                (0..n)
                    .map(|i| self.bin(min_op, t[i], his[i.min(his.len() - 1)]))
                    .collect()
            }
            Builtin::Floor => per_lane1(self, &vals[0], |s, x| s.un_p(AluOp::Ffloor, x, SrcMod::NONE, OutMod::None, p)),
            Builtin::Ceil => per_lane1(self, &vals[0], |s, x| s.un_p(AluOp::Fceil, x, SrcMod::NONE, OutMod::None, p)),
            Builtin::Round => per_lane1(self, &vals[0], |s, x| s.un_p(AluOp::Fround, x, SrcMod::NONE, OutMod::None, p)),
            Builtin::Trunc => per_lane1(self, &vals[0], |s, x| s.un_p(AluOp::Ftrunc, x, SrcMod::NONE, OutMod::None, p)),
            Builtin::Fract => {
                let xs = &vals[0];
                let fls: Vec<VReg> = xs
                    .iter()
                    .map(|&x| self.un_p(AluOp::Ffloor, x, SrcMod::NONE, OutMod::None, p))
                    .collect();
                (0..xs.len()).map(|i| self.fsub_p(xs[i], fls[i], p)).collect()
            }
            Builtin::Sign => per_lane1(self, &vals[0], |s, x| {
                let z32 = s.c_f32(0.0);
                let pos = s.bin(AluOp::Flt, z32, x);
                let neg = s.bin(AluOp::Flt, x, z32);
                let z = s.c_float(0.0, p);
                let one = s.c_float(1.0, p);
                let m1 = s.c_float(-1.0, p);
                let a = s.select_p(pos, one, z, p);
                s.select_p(neg, m1, a, p)
            }),
            Builtin::Step => per_lane2(self, &vals[0], &vals[1], |s, edge, x| {
                let ge = s.bin(AluOp::Fle, edge, x);
                let one = s.c_float(1.0, p);
                let zero = s.c_float(0.0, p);
                s.select_p(ge, one, zero, p)
            }),
            Builtin::Mix => {
                // Vector-step-first `a + (b - a) * t`: compiles `vec4`/`vec4h` color mix to
                // 1 SIMD `Fadd` + 1 SIMD `Fma` = 2 cycles total (up to 8-wide in `Bits16`!).
                let (as_, bs, ts) = (&vals[0], &vals[1], &vals[2]);
                let n = as_.len().max(bs.len()).max(ts.len());
                let ds: Vec<VReg> = (0..n)
                    .map(|i| self.fsub_p(bs[i.min(bs.len() - 1)], as_[i.min(as_.len() - 1)], p))
                    .collect();
                let ps: Vec<VReg> = (0..n)
                    .map(|i| self.fmul_p(ds[i], ts[i.min(ts.len() - 1)], p))
                    .collect();
                (0..n)
                    .map(|i| self.fadd_p(as_[i.min(as_.len() - 1)], ps[i], p))
                    .collect()
            }
            Builtin::Smoothstep => per_lane3(self, &vals[0], &vals[1], &vals[2], |s, e0, e1, x| {
                let num = s.fsub_p(x, e0, p);
                let den = s.fsub_p(e1, e0, p);
                let q = s.fdiv_p(num, den, p);
                let z = s.c_float(0.0, p);
                let one = s.c_float(1.0, p);
                let t0 = s.bin_p(AluOp::Fmax, q, z, p);
                let t = s.bin_p(AluOp::Fmin, t0, one, p);
                // t * t * (3.0 - 2.0 * t)
                let two = s.c_float(2.0, p);
                let three = s.c_float(3.0, p);
                let two_t = s.fmul_p(two, t, p);
                let s3 = s.fsub_p(three, two_t, p);
                let tt = s.fmul_p(t, t, p);
                s.fmul_p(tt, s3, p)
            }),
            Builtin::Fma => per_lane3(self, &vals[0], &vals[1], &vals[2], |s, a, b, c| {
                let prod = s.fmul_p(a, b, p);
                s.fadd_p(prod, c, p)
            }),
            Builtin::Sqrt => per_lane1(self, &vals[0], |s, x| s.un_p(AluOp::Fsqrt, x, SrcMod::NONE, OutMod::None, p)),
            Builtin::InverseSqrt => {
                per_lane1(self, &vals[0], |s, x| s.un_p(AluOp::Frsqrt, x, SrcMod::NONE, OutMod::None, p))
            }
            Builtin::Exp2 => per_lane1(self, &vals[0], |s, x| s.un_p(AluOp::Fexp2, x, SrcMod::NONE, OutMod::None, p)),
            Builtin::Exp => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::LOG2_E);
                let scaled = s.fmul(x, k);
                s.un_p(AluOp::Fexp2, scaled, SrcMod::NONE, OutMod::None, p)
            }),
            Builtin::Log2 => per_lane1(self, &vals[0], |s, x| s.un_p(AluOp::Flog2, x, SrcMod::NONE, OutMod::None, p)),
            Builtin::Log => per_lane1(self, &vals[0], |s, x| {
                let l2 = s.un(AluOp::Flog2, x, SrcMod::NONE, OutMod::None);
                let k = s.c_f32(core::f32::consts::LN_2);
                s.fmul_p(l2, k, p)
            }),
            Builtin::Pow => per_lane2(self, &vals[0], &vals[1], |s, x, y| {
                let lx = s.un(AluOp::Flog2, x, SrcMod::ABS, OutMod::None);
                let prod = s.fmul(y, lx);
                s.un_p(AluOp::Fexp2, prod, SrcMod::NONE, OutMod::None, p)
            }),
            Builtin::Sin => per_lane1(self, &vals[0], |s, x| {
                // The operand is radians / pi. `[UNKNOWN]` in the spec (section 7.2) until a sweep
                // confirms it.
                let inv_pi = s.c_f32(core::f32::consts::FRAC_1_PI);
                let arg = s.fmul(x, inv_pi);
                s.un_p(AluOp::Fsin, arg, SrcMod::NONE, OutMod::None, p)
            }),
            Builtin::Cos => per_lane1(self, &vals[0], |s, x| {
                let inv_pi = s.c_f32(core::f32::consts::FRAC_1_PI);
                let arg = s.fmul(x, inv_pi);
                s.un_p(AluOp::Fcos, arg, SrcMod::NONE, OutMod::None, p)
            }),
            Builtin::Tan => per_lane1(self, &vals[0], |s, x| {
                let inv_pi = s.c_f32(core::f32::consts::FRAC_1_PI);
                let arg = s.fmul(x, inv_pi);
                let sv = s.un(AluOp::Fsin, arg, SrcMod::NONE, OutMod::None);
                let cv = s.un(AluOp::Fcos, arg, SrcMod::NONE, OutMod::None);
                s.fdiv_p(sv, cv, p)
            }),
            Builtin::Radians => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_float(core::f32::consts::PI / 180.0, p);
                s.fmul_p(x, k, p)
            }),
            Builtin::Degrees => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_float(180.0 / core::f32::consts::PI, p);
                s.fmul_p(x, k, p)
            }),
            Builtin::Dot => {
                let mut sum = self.fmul_p(vals[0][0], vals[1][0], p);
                for i in 1..vals[0].len() {
                    let prod = self.fmul_p(vals[0][i], vals[1][i], p);
                    sum = self.fadd_p(sum, prod, p);
                }
                vec![sum]
            }
            Builtin::Length => {
                let mut sum = self.fmul(vals[0][0], vals[0][0]);
                for i in 1..vals[0].len() {
                    let prod = self.fmul(vals[0][i], vals[0][i]);
                    sum = self.fadd(sum, prod);
                }
                vec![self.un_p(AluOp::Fsqrt, sum, SrcMod::NONE, OutMod::None, p)]
            }
            Builtin::Distance => {
                let mut diff = Vec::with_capacity(vals[0].len());
                for i in 0..vals[0].len() {
                    diff.push(self.fsub(vals[0][i], vals[1][i]));
                }
                let mut sum = self.fmul(diff[0], diff[0]);
                for &d in &diff[1..] {
                    let prod = self.fmul(d, d);
                    sum = self.fadd(sum, prod);
                }
                vec![self.un_p(AluOp::Fsqrt, sum, SrcMod::NONE, OutMod::None, p)]
            }
            Builtin::Normalize => {
                let mut sum = self.fmul(vals[0][0], vals[0][0]);
                for &v in &vals[0][1..] {
                    let prod = self.fmul(v, v);
                    sum = self.fadd(sum, prod);
                }
                let inv = self.un(AluOp::Frsqrt, sum, SrcMod::NONE, OutMod::None);
                vals[0].iter().map(|&v| self.fmul_p(v, inv, p)).collect()
            }
            Builtin::Cross => {
                let (a, b) = (&vals[0], &vals[1]);
                let x = {
                    let p1 = self.fmul_p(a[1], b[2], p);
                    let p2 = self.fmul_p(a[2], b[1], p);
                    self.fsub_p(p1, p2, p)
                };
                let y = {
                    let p1 = self.fmul_p(a[2], b[0], p);
                    let p2 = self.fmul_p(a[0], b[2], p);
                    self.fsub_p(p1, p2, p)
                };
                let z = {
                    let p1 = self.fmul_p(a[0], b[1], p);
                    let p2 = self.fmul_p(a[1], b[0], p);
                    self.fsub_p(p1, p2, p)
                };
                vec![x, y, z]
            }
            Builtin::Dpdx | Builtin::Dpdy => {
                if self.stage != Stage::Fragment {
                    return Err("dFdx/dFdy are only valid in the fragment stage".into());
                }
                let dy = b == Builtin::Dpdy;
                per_lane1(self, &vals[0], |s, x| {
                    let dst = s.prog.vreg_with_prec(p);
                    s.prog.push(MirOp::Deriv { dy, dst, src: x });
                    dst
                })
            }
            Builtin::Atan => per_lane1(self, &vals[0], |s, x| {
                let r = s.approx_atan(x);
                if p == MirPrecision::F16 { let d = s.prog.vreg_with_prec(p); s.mov(d, r); d } else { r }
            }),
            Builtin::Atan2 => per_lane2(self, &vals[0], &vals[1], |s, y, x| {
                let r = s.approx_atan2(y, x);
                if p == MirPrecision::F16 { let d = s.prog.vreg_with_prec(p); s.mov(d, r); d } else { r }
            }),
            Builtin::Asin => per_lane1(self, &vals[0], |s, x| {
                let one = s.c_f32(1.0);
                let x2 = s.fmul(x, x);
                let d = s.fsub(one, x2);
                let sq = s.un(AluOp::Fsqrt, d, SrcMod::NONE, OutMod::None);
                let r = s.approx_atan2(x, sq);
                if p == MirPrecision::F16 { let out = s.prog.vreg_with_prec(p); s.mov(out, r); out } else { r }
            }),
            Builtin::Acos => per_lane1(self, &vals[0], |s, x| {
                let one = s.c_f32(1.0);
                let x2 = s.fmul(x, x);
                let d = s.fsub(one, x2);
                let sq = s.un(AluOp::Fsqrt, d, SrcMod::NONE, OutMod::None);
                let r = s.approx_atan2(sq, x);
                if p == MirPrecision::F16 { let out = s.prog.vreg_with_prec(p); s.mov(out, r); out } else { r }
            }),
            Builtin::Sinh => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::LOG2_E);
                let sx = s.fmul(x, k);
                let ep = s.un(AluOp::Fexp2, sx, SrcMod::NONE, OutMod::None);
                let nsx = s.fneg(sx);
                let em = s.un(AluOp::Fexp2, nsx, SrcMod::NONE, OutMod::None);
                let d = s.fsub(ep, em);
                let half = s.c_f32(0.5);
                s.fmul_p(d, half, p)
            }),
            Builtin::Cosh => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(core::f32::consts::LOG2_E);
                let sx = s.fmul(x, k);
                let ep = s.un(AluOp::Fexp2, sx, SrcMod::NONE, OutMod::None);
                let nsx = s.fneg(sx);
                let em = s.un(AluOp::Fexp2, nsx, SrcMod::NONE, OutMod::None);
                let sum = s.fadd(ep, em);
                let half = s.c_f32(0.5);
                s.fmul_p(sum, half, p)
            }),
            Builtin::Tanh => per_lane1(self, &vals[0], |s, x| {
                let k = s.c_f32(2.0 * core::f32::consts::LOG2_E);
                let e2x = s.fmul(x, k);
                let ex = s.un(AluOp::Fexp2, e2x, SrcMod::NONE, OutMod::None);
                let one = s.c_f32(1.0);
                let num = s.fsub(ex, one);
                let den = s.fadd(ex, one);
                s.fdiv_p(num, den, p)
            }),
            Builtin::Unpack4u8 | Builtin::Unpack4x8Unorm => {
                let w = vals[0][0];
                if let Some(v) = self.fetch_unpacked(w, PackedFormat::Rgba8Unorm) {
                    return Ok(v);
                }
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
            Builtin::Unpack2f16 | Builtin::Unpack2x16Float => {
                let w = vals[0][0];
                if let Some(v) = self.fetch_unpacked(w, PackedFormat::Rg16F) {
                    return Ok(v);
                }
                let mask16 = self.c_u32(0xFFFF);
                let lo = self.bin(AluOp::Iand, w, mask16);
                let sh16 = self.c_u32(16);
                let hi = self.bin(AluOp::Ushr, w, sh16);
                let flo = self.unpack_f16_scalar(lo);
                let fhi = self.unpack_f16_scalar(hi);
                vec![flo, fhi]
            }
            other => return Err(format!("unsupported ShaderIr builtin for Midgard: {other:?}")),
        })
    }

    /// Has vertex fetch expand `w` when it is a word of the vertex or instance record.
    fn fetch_unpacked(&mut self, w: VReg, format: PackedFormat) -> Option<Vec<VReg>> {
        let &(stream, word) = self.attr_words.get(&w)?;
        let attr = PackedAttribute { stream, word, format };
        let packed = &mut self.prog.packed_attributes;
        let at = packed.iter().position(|a| *a == attr).unwrap_or_else(|| {
            packed.push(attr);
            packed.len() - 1
        });
        let plain = self.info.geometry_words.div_ceil(4) + self.info.instance_words.div_ceil(4);
        let mut dsts = [None; 4];
        let lanes = match format {
            PackedFormat::Rg16F => 2,
            PackedFormat::Rgba8Unorm => 4,
        };
        for d in &mut dsts[..lanes] {
            *d = Some(self.prog.vreg());
        }
        self.prog.push(MirOp::LoadAttrVec4 { dsts, attr_index: (plain + at) as u16 });
        Some(dsts.into_iter().flatten().collect())
    }

    /// Branchless IEEE-754 binary16 (in low 16 bits of `h`) -> IEEE-754 binary32 (`f32`) unpack.
    fn unpack_f16_scalar(&mut self, h: VReg) -> VReg {
        let sign_mask = self.c_u32(0x8000);
        let sh16 = self.c_u32(16);
        let sign_bit = self.bin(AluOp::Iand, h, sign_mask);
        let sign = self.bin(AluOp::Ishl, sign_bit, sh16);

        let sh10 = self.c_u32(10);
        let exp_mask = self.c_u32(0x1F);
        let exp_raw = self.bin(AluOp::Ushr, h, sh10);
        let exp = self.bin(AluOp::Iand, exp_raw, exp_mask);

        let mant_mask = self.c_u32(0x03FF);
        let mant = self.bin(AluOp::Iand, h, mant_mask);

        // Normal path: sign | ((exp + 112) << 23) | (mant << 13).
        let bias = self.c_u32(112);
        let exp_adj = self.bin(AluOp::Iadd, exp, bias);
        let sh23 = self.c_u32(23);
        let exp_f32 = self.bin(AluOp::Ishl, exp_adj, sh23);
        let sh13 = self.c_u32(13);
        let mant_f32 = self.bin(AluOp::Ishl, mant, sh13);
        let se = self.bin(AluOp::Ior, sign, exp_f32);
        let norm = self.bin(AluOp::Ior, se, mant_f32);

        // Zero / subnormal path: sign | bitcast_u32(f32(mant) * 2^-24).
        let fm = self.un(AluOp::U2f, mant, SrcMod::NONE, OutMod::None);
        let sub_scale = self.c_f32(1.0 / 16_777_216.0);
        let sub_mag = self.fmul(fm, sub_scale);
        let sub = self.bin(AluOp::Ior, sign, sub_mag);

        let zero = self.c_u32(0);
        let is_zero_exp = self.bin(AluOp::Ieq, exp, zero);
        self.select(is_zero_exp, sub, norm)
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
            // A video texture is a plain 2D texture here, as on every HAL backend.
            (TextureType::Texture2d | TextureType::TextureVideo, false) | (TextureType::TextureDepth, true) => {}
            (t, _) => return Err(format!("Midgard samples 2D textures only, not {t:?}")),
        }
        let ExprKind::Global(g) = self.f.exprs[s.tex as usize].kind else {
            return Err("sampled texture must be a texture global".into());
        };
        // Descriptors are paired. The same image can have different
        // filtering or addressing at each sample site.
        let pair = self.info.textures.iter().position(|t| t.global == g && t.sampler == Some(s.sampler))
            .ok_or_else(|| format!("texture {g} with sampler {} missing from draw info", s.sampler))?;
        let pair = u16::try_from(pair).map_err(|_| "texture descriptor index exceeds u16")?;
        let coord = self.eval(s.coord)?;
        if coord.len() < 2 {
            return Err(format!("2D sample expected 2 coords, got {}", coord.len()));
        }
        let (op, extra) = match s.kind {
            SampleKind::Implicit => (TexOp::Sample2dImplicit, None),
            SampleKind::Lod => {
                let _ = self.eval(s.lod)?;
                // Every texture has one level, and a level-0 sample is then a plain sample without
                // a level operand, in either stage (`docs/hw-specs/rk3399-mali-t860-midgard.md`
                // section 7.5).
                (TexOp::Sample2dImplicit, None)
            }
            // `sample_video` reads level 0 without derivatives: the same single-mip sample.
            SampleKind::Video => (TexOp::Sample2dImplicit, None),
            // [PROVISIONAL]: the operands of these two are unknown (section 7.5).
            SampleKind::Grad => (TexOp::Sample2dGrad, None),
            SampleKind::CompareLevel0 => (TexOp::Sample2dShadow, Some(self.eval(s.reference)?[0])),
            SampleKind::Bias => return Err("lod-bias samples are not supported on Midgard yet".into()),
        };

        let mut regs = self.fresh_regs_for_ty(ty);
        regs.truncate(4);
        let mut dsts = [None; 4];
        for (i, &r) in regs.iter().enumerate() {
            dsts[i] = Some(r);
        }
        self.prog.push(MirOp::TexSample {
            op,
            vertex_stage: self.stage == Stage::Vertex,
            texture_idx: pair,
            sampler_idx: pair,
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

fn loop_has_outer_continue(stmts: &[Stmt]) -> bool {
    for s in stmts {
        match s {
            Stmt::Continue => return true,
            Stmt::If(_, a, b) => {
                if loop_has_outer_continue(a) || loop_has_outer_continue(b) {
                    return true;
                }
            }
            Stmt::For(..) | Stmt::Loop(_) => {}
            _ => {}
        }
    }
    false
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
