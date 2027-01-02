//! Reuse Makepad's scalar draw MIR before target instruction selection.
//! The stage ABI reserves du0/du2 for the geometry and instance arrays and
//! du4 for the tightly packed uniform bank. Indices into these arrays are words.
use makepad_os_amd_isa::{lower_draw_stage, AmdStage, MirAluOp, MirOp, MirProg, TexSampleKind};
use makepad_shader::{makepad_live_id::LiveId, shader_ir::*,
    shader_ir_draw::{SassDrawInfo, SASS_ATTR_GENERIC, SASS_ATTR_VERTEX_ID, SASS_MAX_ATTRIBUTES}};
use crate::apple9_lower;
use crate::binary::{AgxArch, AgxStage, Blend, DrawOptions, GEOMETRY_BASE, INSTANCE_BASE, UNIFORM_BASE};
use crate::encode::*;
use crate::regalloc::{optimize_mir, prune, Allocation, Blocks};

fn r(word: u8) -> Register { Register::new(word).expect("reserved AGX register") }
fn imm(i: u8) -> Source { Source::Immediate(i) }

// The shared MIR represents floating arithmetic in f32. Preserve the rounding
// point of each half-precision result before that type information disappears.
// `reuse_values` reduces each one to a pair of conversions on Apple9, or to
// nothing where the operation cannot leave the f16 range.
fn half_rounder(ir: &mut IrModule, lanes: u8, half: TyId, wide: TyId) -> FuncId {
    let pair = ir.vec_ty(2, IrScalar::F32);
    let mut f = IrFunction::new(format!("__agx_half{lanes}"), half);
    f.params.push(IrParam { name: LiveId(0), shadow: 0, ty: wide, inout: false });
    let x = f.expr(ExprKind::Param(0), wide);
    let zero = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
    let mut rounded = Vec::new();
    for i in (0..lanes).step_by(2) {
        let a = if lanes == 1 { x } else { f.expr(ExprKind::Swizzle(x, [i,0,0,0], 1), TY_F32) };
        let b = if i+1 == lanes { zero } else { f.expr(ExprKind::Swizzle(x, [i+1,0,0,0], 1), TY_F32) };
        let v = f.expr(ExprKind::Construct(vec![a,b]), pair);
        let packed = f.expr(ExprKind::Builtin(Builtin::PackHalf2, vec![v]), TY_U32);
        let both = f.expr(ExprKind::Builtin(Builtin::Unpack2x16Float, vec![packed]), pair);
        for j in 0..(lanes-i).min(2) {
            rounded.push(f.expr(ExprKind::Swizzle(both, [j,0,0,0], 1), TY_F16));
        }
    }
    let result = if lanes == 1 { rounded[0] } else { f.expr(ExprKind::Construct(rounded), half) };
    f.body.push(Stmt::Return(result));
    let id = ir.functions.len() as FuncId;
    ir.functions.push(f);
    id
}

fn prepare_half(ir: &mut IrModule, entry: FuncId) -> Result<(), String> {
    let mut helpers = [None; 4];
    for fi in ir.reachable(entry) {
        let fi = fi as usize;
        let live = live_exprs(&ir.functions[fi]);
        for (i, used) in live.into_iter().enumerate() {
            if !used { continue; }
            let Expr { ty, mut kind } = ir.functions[fi].exprs[i].clone();
            let half = ir.scalar_of(ty) == Some(IrScalar::F16);
            if let ExprKind::Convert(src) = kind {
                let from = ir.functions[fi].ty_of(src);
                if ir.scalar_of(from) == Some(IrScalar::F16) {
                    let wide = ir.with_scalar(from, IrScalar::F32);
                    // The widened value already has f32 bits after half_rounder.
                    let widened = ir.functions[fi].expr(ExprKind::Bitcast(src), wide);
                    kind = ExprKind::Convert(widened);
                    ir.functions[fi].exprs[i].kind = kind.clone();
                }
            }
            if !half || !matches!(kind, ExprKind::Unary(..) | ExprKind::Binary(..) | ExprKind::Convert(_)
                | ExprKind::Lit(_) | ExprKind::Builtin(..) | ExprKind::Construct(_)) { continue; }
            let lanes = ir.lanes(ty) as u8;
            if !(1..=4).contains(&lanes) { return Err("unsupported half-float shape".into()); }
            let wide = ir.with_scalar(ty, IrScalar::F32);
            let helper = *helpers[(lanes-1) as usize].get_or_insert_with(|| half_rounder(ir, lanes, ty, wide));
            let f = &mut ir.functions[fi];
            let value = f.expr(kind, wide);
            f.exprs[i].kind = ExprKind::Call(helper, vec![value]);
        }
    }
    Ok(())
}

// A vector assignment reads its entire right hand side before overwriting
// any component. The scalar MIR emits stores in lane order.
fn snapshot_overlapping_assignments(f: &mut IrFunction, body: &mut Vec<Stmt>, types: &[IrTy]) {
    fn root(f: &IrFunction, mut e: ExprId) -> Option<(bool, u32)> {
        loop {
            match f.exprs[e as usize].kind {
                ExprKind::Local(l) => return Some((false,l)),
                ExprKind::Global(g) => return Some((true,g)),
                ExprKind::Swizzle(a, ..) | ExprKind::Field(a, _) | ExprKind::Index(a, _) => e = a,
                _ => return None,
            }
        }
    }
    let mut stack = Vec::new();
    for mut stmt in std::mem::take(body) {
        match &mut stmt {
            Stmt::If(_, a, b) => {
                snapshot_overlapping_assignments(f, a, types);
                snapshot_overlapping_assignments(f, b, types);
            }
            Stmt::For(_, _, _, block) | Stmt::Loop(block) => snapshot_overlapping_assignments(f, block, types),
            Stmt::Assign(lhs, rhs) if matches!(types[f.ty_of(*rhs) as usize],
                IrTy::Vec(..) | IrTy::Mat(..) | IrTy::Array(..) | IrTy::Struct(_)) => {
                if let Some(place) = root(f, *lhs) {
                    stack.clear();
                    stack.push(*rhs);
                    let mut seen = std::collections::BTreeSet::new();
                    while let Some(e) = stack.pop() {
                        if e == NO_EXPR || !seen.insert(e) { continue; }
                        if root(f, e) == Some(place) {
                            let ty = f.ty_of(*rhs);
                            let tmp = f.local(LiveId(0), 0, ty, false, LocalKind::Temp);
                            body.push(Stmt::Local(tmp, *rhs));
                            *rhs = f.expr(ExprKind::Local(tmp), ty);
                            break;
                        }
                        expr_children(&f.exprs[e as usize].kind, &mut stack);
                    }
                }
            }
            _ => {}
        }
        body.push(stmt);
    }
}

pub(crate) fn stage(
    ir: &IrModule,
    info: &SassDrawInfo,
    vertex: bool,
    options: DrawOptions,
    apple9_varyings: &[(u8, u8)],
) -> Result<AgxStage, String> {
    let (entry, stage) = if vertex { (info.vertex, AmdStage::Vertex) } else { (info.fragment, AmdStage::Fragment) };
    let mut m = ir.clone();
    prepare_half(&mut m, entry)?;
    makepad_shader::shader_ir_precise::lower_precise(&mut m, true);
    makepad_shader::shader_ir_inline::inline_entry(&mut m, entry, crate::MAX_ENTRY_EXPRS)?;
    makepad_shader::shader_ir_compute::prune_const_ifs(&mut m, entry);
    makepad_shader::shader_ir_opt::optimize_entry(&mut m, entry,
        makepad_shader::shader_ir_opt::IrOptOptions { fast_math: !ir.precise });
    let f = &mut m.functions[entry as usize];
    let mut body = std::mem::take(&mut f.body);
    snapshot_overlapping_assignments(f, &mut body, &m.types);
    f.body = body;
    // The shared draw MIR builder imports generic attributes and InstanceIndex.
    // Give VertexIndex its own input past the last legal stream attribute, then
    // select the native system register before any load optimization.
    let mut mir = if vertex && info.vs_in.iter().any(|l| l.addr == SASS_ATTR_VERTEX_ID) {
        let mut inputs = info.clone();
        for lane in &mut inputs.vs_in {
            if lane.addr == SASS_ATTR_VERTEX_ID {
                lane.addr = SASS_ATTR_GENERIC + 16 * SASS_MAX_ATTRIBUTES as u32;
            }
        }
        let mut mir = lower_draw_stage(&m, entry, stage, &inputs)?;
        for op in &mut mir.ops {
            if let MirOp::LoadAttrVec4 { attr_index, dsts: [Some(dst), None, None, None], .. } = *op {
                if usize::from(attr_index) == SASS_MAX_ATTRIBUTES {
                    *op = MirOp::LoadVertexId { dst };
                }
            }
        }
        mir
    } else {
        lower_draw_stage(&m, entry, stage, info)?
    };
    prune(&mut mir)?;
    match options.arch {
        AgxArch::Apple9 => {
            crate::regalloc::reuse_values(&mut mir)?;
            optimize_mir(&mut mir, false)?;
            prune(&mut mir)?;
            let max_regs = apple_agx::apple9::isa::APPLE9_GPR_COUNT;
            // Batching reads lengthens live ranges. Keep the source order rather than spill.
            let mut batched = mir.clone();
            crate::schedule::batch_reads(&mut batched)?;
            let allocation = match Allocation::new_with_limit(&batched, max_regs) {
                Ok(a) => {
                    mir = batched;
                    a
                }
                Err(_) => match Allocation::new_with_limit(&mir, max_regs) {
                    Ok(a) => a,
                    Err(_) => {
                        optimize_mir(&mut mir, true)?;
                        prune(&mut mir)?;
                        Allocation::new_with_spill(&mir, max_regs, 4)?
                    }
                }
            };
            apple9_lower::emit_stage(&mir, &allocation, info, vertex, options, apple9_varyings)
        }
        AgxArch::Agx2 => {
            let allocation = Allocation::new(&mir)?;
            let mut p = Program::default();
            let mut emitter = Emitter { p: &mut p, allocation: &allocation, info, options, last_store: None };
            emitter.emit(&mir)?;
            let uses_derivatives = !vertex
                && mir.ops.iter().any(|op| {
                    matches!(
                        op,
                        MirOp::Deriv { .. }
                            | MirOp::TexSample { kind: TexSampleKind::Implicit, .. }
                    )
                });
            Ok(AgxStage {
                code: p.finish(),
                registers: allocation.count,
                uses_discard: mir.uses_discard,
                uses_derivatives,
                publication_count: 0,
                scratch_bytes: 0,
                exports: Vec::new(),
            })
        }
    }
}

struct Emitter<'a> {
    p: &'a mut Program,
    allocation: &'a Allocation,
    info: &'a SassDrawInfo,
    options: DrawOptions,
    last_store: Option<usize>,
}

impl Emitter<'_> {
    fn emit(&mut self, mir: &MirProg) -> Result<(), String> {
        use MirOp::*;
        let ops = &mir.ops;
        self.last_store = ops.iter().rposition(|op| matches!(op, ExportPos { .. } | ExportParam { .. }));
        let branches = ops.iter().any(|op| matches!(op, Discard | Jump(_) | BranchIfZero { .. } | BranchIfNonZero { .. }));
        self.p.init_exec();
        if !branches {
            for (i, op) in ops.iter().enumerate() { self.op(i, op)?; }
            return Ok(());
        }

        // Each lane carries its next basic block in r12. Guarding blocks with
        // the hardware execution mask reconverges arbitrary forward edges at
        // their destination, including early returns from inlined functions.
        let blocks = Blocks::new(mir)?;
        let starts = &blocks.starts;
        let target = |l| u32::try_from(blocks.target(l)?).map_err(|_| String::from("too many AGX blocks"));
        let mut has_loop = false;
        for (i, op) in ops.iter().enumerate() {
            if let Jump(l) | BranchIfZero { target: l, .. } | BranchIfNonZero { target: l, .. } = op {
                has_loop |= starts[blocks.target(*l)?] <= i;
            }
        }
        self.p.mov_imm(r(12), 0);
        let mut loop_head = 0;
        if has_loop {
            self.p.exec(Exec::If, Compare::Equal, false, true, imm(0), imm(0));
            loop_head = self.p.position();
            self.p.pop_exec();
        }
        for (block, range) in starts.windows(2).enumerate() {
            let next = u32::try_from(block + 1).map_err(|_| "too many AGX blocks")?;
            self.p.mov_imm(r(13), block as u32);
            self.p.exec(Exec::If, Compare::Equal, false, true, r(12).into(), r(13).into());
            let skip = self.p.jump(false);
            self.p.mov_imm(r(12), next);
            for (i, op) in ops.iter().enumerate().take(range[1]).skip(range[0]) {
                match *op {
                    Discard => {
                        self.p.mov_imm(r(12), (starts.len() - 1) as u32);
                        self.p.pixwait();
                        self.p.discard();
                    }
                    Jump(l) => self.p.mov_imm(r(12), target(l)?),
                    BranchIfZero { cond, target: l } | BranchIfNonZero { cond, target: l } => {
                        self.p.mov_imm(r(13), target(l)?);
                        let (yes, no) = if matches!(op, BranchIfZero { .. }) { (r(13), r(12)) } else { (r(12), r(13)) };
                        self.p.select(Compare::Equal, r(12), self.allocation.get(cond).into(), imm(0), yes, no);
                    }
                    _ => self.op(i, op)?,
                }
            }
            self.p.resolve(skip, self.p.position())?;
            self.p.pop_exec();
        }
        if has_loop {
            self.p.mov_imm(r(13), (starts.len() - 1) as u32);
            self.p.exec(Exec::If, Compare::Equal, true, true, r(12).into(), r(13).into());
            let back = self.p.jump(true);
            self.p.resolve(back, loop_head)?;
            self.p.pop_exec();
        }
        Ok(())
    }

    fn op(&mut self, index: usize, op: &MirOp) -> Result<(), String> {
        use MirOp::*;
        let reg = |v| self.allocation.get(v);
        match *op {
            Const { dst, bits } => self.p.mov_imm(reg(dst), bits),
            Mov { dst, src } => self.p.copy(reg(dst), reg(src).into()),
            Unary { op, dst, src } => unary(self.p, op, reg(dst), reg(src))?,
            Binary { op, dst, a, b } => binary(self.p, op, reg(dst), reg(a), reg(b))?,
            Fma { dst, a, b, c } => self.p.float(FloatOp::Fma, reg(dst), reg(a).into(), reg(b).into(), reg(c).into()),
            Select { dst, cond, a, b } => self.p.select(Compare::Equal, reg(dst), reg(cond).into(), imm(0), reg(b), reg(a)),
            LoadVertexId { dst } => self.p.copy(reg(dst), r(5).into()),
            LoadInstanceId { dst } => self.p.copy(reg(dst), r(6).into()),
            LoadUniform { dst, byte_offset } => {
                self.p.mov_imm(r(1), byte_offset / 4);
                self.p.device(false, reg(dst), UNIFORM_BASE, r(1), 1)?;
                self.p.wait();
            }
            LoadAttrVec4 { dsts, is_instance, word_offset, .. } => {
                let (base, id, stride) = if is_instance { (INSTANCE_BASE, r(6), self.info.instance_words) }
                    else { (GEOMETRY_BASE, r(5), self.info.geometry_words) };
                let n = dsts.iter().rposition(Option::is_some).ok_or("empty attribute fetch")? + 1;
                if usize::from(word_offset) + n > stride { return Err("attribute crosses its record".into()); }
                self.p.mov_imm(r(1), stride as u32);
                self.p.mov_imm(r(2), u32::from(word_offset));
                self.p.imad(r(1), id.into(), r(1).into(), r(2).into());
                self.p.device(false, r(7), base, r(1), n as u8)?;
                self.p.wait();
                for (i, v) in dsts.iter().enumerate() {
                    if let Some(v) = v { self.p.copy(reg(*v), r(7 + i as u8).into()); }
                }
            }
            InterpVarying { dst, param_idx, chan, mode } => {
                self.p.iter(reg(dst), 1 + 4 * param_idx + chan, mode == makepad_os_amd_isa::InterpMode::Perspective);
            }
            TexSample { kind: TexSampleKind::Implicit, tex_slot, samp_slot, coord_x, coord_y, dsts, .. } => {
                self.p.copy(r(1), reg(coord_x).into());
                self.p.copy(r(2), reg(coord_y).into());
                self.p.sample(r(7), r(1), u8::try_from(tex_slot).map_err(|_| "AGX texture slot overflow")?,
                    u8::try_from(samp_slot).map_err(|_| "AGX sampler slot overflow")?)?;
                self.p.wait();
                for (i, v) in dsts.iter().enumerate() {
                    if let Some(v) = v { self.p.copy(reg(*v), r(7 + i as u8).into()); }
                }
            }
            Deriv { dy, dst, src } => self.p.unary(if dy { crate::encode::Unary::Dfdy } else { crate::encode::Unary::Dfdx }, reg(dst), reg(src).into()),
            ExportPos { xyzw } | ExportParam { xyzw, .. } => {
                let base = match op { ExportParam { param_idx, .. } => 4 + 4 * param_idx, _ => 0 };
                let end = xyzw.iter().rposition(Option::is_some);
                for (i, v) in xyzw.iter().enumerate() {
                    if let Some(v) = v { self.p.st_var(reg(*v), base + i as u8, Some(index) == self.last_store && Some(i) == end); }
                }
            }
            ExportMrt { target: 0, rgba } => {
                for (i, v) in rgba.into_iter().enumerate() {
                    let d = r(7 + i as u8);
                    match v { Some(v) => self.p.copy(d, reg(v).into()), None => self.p.mov_imm(d, 0) }
                }
                self.p.pixwait();
                let straight = match self.options.blend {
                    None | Some(Blend::PREMULTIPLIED) => false,
                    Some(Blend::STRAIGHT) => true,
                    Some(_) => return Err("AGX2 blends premultiplied or straight only".into()),
                };
                if self.options.blend.is_some() {
                    self.p.tile(true, r(1), self.options.format)?;
                    self.p.mov_imm(r(11), 1.0f32.to_bits());
                    self.p.sub(r(11), r(11).into(), r(10).into());
                    for i in 0..4 {
                        let d = r(7+i);
                        if straight && i < 3 {
                            self.p.float(FloatOp::Multiply, d, d.into(), r(10).into(), imm(0));
                        }
                        self.p.float(FloatOp::Fma, d, r(1+i).into(), r(11).into(), d.into());
                    }
                }
                self.p.tile(false, r(7), self.options.format)?;
            }
            Label(_) => {}
            _ => return Err(format!("unsupported AGX draw operation: {op:?}")),
        }
        Ok(())
    }
}

fn binary(p: &mut Program, op: MirAluOp, d: Register, a: Register, b: Register) -> Result<(), String> {
    use MirAluOp::*;
    let (x, y) = (a.into(), b.into());
    match op {
        Fadd | Fmul => p.float(if op == Fadd { FloatOp::Add } else { FloatOp::Multiply }, d, x, y, imm(0)),
        Fsub => p.sub(d, x, y),
        Iadd | Isub => p.iadd(d, x, y, op == Isub),
        Imul => p.imad(d, x, y, imm(0)),
        Iand | Ior | Ixor => p.bitop(match op { Iand => Logic::And, Ior => Logic::Or, _ => Logic::Xor }, d, x, y),
        Ishl | Ishr | Ushr => p.shift(match op { Ishl => Shift::Left, Ishr => Shift::SignedRight, _ => Shift::Right }, d, x, y),
        Fmin | Fmax | Imin | Imax | Umin | Umax => {
            let cmp = match op { Fmin => Compare::FloatMin, Fmax => Compare::FloatMax,
                Imin => Compare::SignedLess, Imax => Compare::SignedGreater,
                Umin => Compare::UnsignedLess, _ => Compare::UnsignedGreater };
            p.select(cmp, d, x, y, a, b);
        }
        Feq | Fne | Flt | Fle | Ieq | Ine | Ilt | Ile | Ult | Ule => {
            let cmp = match op { Feq | Fne => Compare::FloatEqual, Flt => Compare::FloatLess, Fle => Compare::FloatLessEqual,
                Ieq | Ine => Compare::Equal, Ilt => Compare::SignedLess, Ile => Compare::SignedGreater,
                Ult => Compare::UnsignedLess, _ => Compare::UnsignedGreater };
            let invert = matches!(op, Fne | Ine | Ile | Ule);
            p.mov_imm(r(1), u32::MAX);
            p.mov_imm(r(2), 0);
            let (yes, no) = if invert { (r(2), r(1)) } else { (r(1), r(2)) };
            p.select(cmp, d, x, y, yes, no);
        }
        _ => return Err(format!("invalid AGX binary operator {op:?}")),
    }
    Ok(())
}

fn unary(p: &mut Program, op: MirAluOp, d: Register, a: Register) -> Result<(), String> {
    use MirAluOp::*;
    let x = a.into();
    match op {
        Fmov | Fabs | Fneg => p.fmov(d, true, x, op == Fabs, op == Fneg, false),
        F16ToF32 => p.fmov(d, true, Source::Half(a), false, false, false),
        F32ToF16 => {
            p.mov_imm(d, 0);
            p.fmov(d, false, x, false, false, false);
        }
        Ffloor | Fceil | Fround | Ftrunc | Frcp | Frsqrt | Fexp2 | Flog2 => {
            let u = match op { Ffloor => Unary::Floor, Fceil => Unary::Ceil, Fround => Unary::Round,
                Ftrunc => Unary::Trunc, Frcp => Unary::Rcp, Frsqrt => Unary::Rsqrt,
                Fexp2 => Unary::Exp2, _ => Unary::Log2 };
            p.unary(u, d, x);
        }
        Ffract => { p.unary(Unary::Floor, r(1), x); p.sub(d, x, r(1).into()); }
        Fsqrt => {
            p.unary(Unary::Rsqrt, r(1), x);
            p.float(FloatOp::Multiply, d, x, r(1).into(), imm(0));
            p.select(Compare::FloatEqual, d, x, imm(0), a, d);
            p.mov_imm(r(1), f32::INFINITY.to_bits());
            p.select(Compare::FloatEqual, d, x, r(1).into(), a, d);
        }
        Inot => p.bitop(Logic::Invert, d, x, imm(0)),
        F2i | F2u | I2f | U2f => {
            let mode = match op { F2i => Conversion::FloatToSigned, F2u => Conversion::FloatToUnsigned,
                I2f => Conversion::SignedToFloat, _ => Conversion::UnsignedToFloat };
            p.convert(mode, d, x);
        }
        FsinTurns | FcosTurns => sine(p, d, a, op == FcosTurns),
        _ => return Err(format!("invalid AGX unary operator {op:?}")),
    }
    Ok(())
}

// Fold turns into [-1/4, 1/4] before evaluating sin(x) on [-pi/2, pi/2].
fn sine(p: &mut Program, d: Register, a: Register, cosine: bool) {
    p.unary(Unary::Round, r(1), a.into());
    p.sub(r(1), a.into(), r(1).into());
    if cosine {
        p.float(FloatOp::Add, r(1), r(1).into(), imm(0x10), imm(0));
        p.unary(Unary::Round, r(2), r(1).into());
        p.sub(r(1), r(1).into(), r(2).into());
    }
    p.fmov(r(2), true, r(1).into(), true, false, false);
    p.sub(r(3), imm(0x20), r(2).into());
    p.select(Compare::FloatMin, r(2), r(2).into(), r(3).into(), r(2), r(3));
    p.fmov(r(3), true, r(2).into(), false, true, false);
    p.select(Compare::FloatLess, r(2), r(1).into(), imm(0), r(3), r(2));
    p.mov_imm(r(3), std::f32::consts::TAU.to_bits());
    p.float(FloatOp::Multiply, r(2), r(2).into(), r(3).into(), imm(0));
    p.float(FloatOp::Multiply, r(3), r(2).into(), r(2).into(), imm(0));
    p.mov_imm(d, (-1.0f32/39916800.0).to_bits());
    for c in [1.0f32/362880.0, -1.0/5040.0, 1.0/120.0, -1.0/6.0, 1.0] {
        p.mov_imm(r(4), c.to_bits());
        p.float(FloatOp::Fma, d, d.into(), r(3).into(), r(4).into());
    }
    p.float(FloatOp::Multiply, d, d.into(), r(2).into(), imm(0));
}
