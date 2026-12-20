#![forbid(unsafe_code)]

//! GLSL `std140` uniform-buffer addressing and helper-uniform loads for lowering.

use makepad_shader::shader_ir::*;
use makepad_web_types::GpuError;

use crate::glsl_ast::{GlslExpr, GlslExprKind, GlslUnaryOp};
use crate::glsl_check::{std140_layout, GlslType};
use crate::glsl_lower::{glsl_to_ir_ty, LowerCtx, SharedEnv};
use crate::glsl_lower_sampler::LowerBudget;

#[derive(Clone)]
pub(super) struct UboLocation {
    pub(super) global: GlobalId,
    pub(super) ubo_ty: TyId,
    pub(super) arr_ty: TyId,
    pub(super) chunk_base: u32,
    pub(super) chunk_dyn: Option<ExprId>,
    pub(super) byte_rem: u32,
    pub(super) ty: GlslType,
    pub(super) row_major: bool,
}

fn read_ubo_chunk(
    f: &mut IrFunction,
    env: &SharedEnv<'_>,
    loc: &UboLocation,
    add_chunks: u32,
) -> ExprId {
    let chunk_off = loc.chunk_base + add_chunks;
    let idx = match (loc.chunk_dyn, chunk_off) {
        (None, c) => f.expr(ExprKind::Lit(IrLit::U32(c)), TY_U32),
        (Some(d), 0) => d,
        (Some(d), c) => {
            let k = f.expr(ExprKind::Lit(IrLit::U32(c)), TY_U32);
            f.expr(ExprKind::Binary(BinOp::Add, d, k), TY_U32)
        }
    };
    let u = f.expr(ExprKind::Global(loc.global), loc.ubo_ty);
    let arr = f.expr(ExprKind::Field(u, 0), loc.arr_ty);
    f.expr(ExprKind::Index(arr, idx), env.uvec4)
}

fn read_ubo_word(
    f: &mut IrFunction,
    env: &SharedEnv<'_>,
    loc: &UboLocation,
    extra_words: u32,
) -> ExprId {
    let total = (loc.byte_rem / 4) + extra_words;
    let chunk = read_ubo_chunk(f, env, loc, total / 4);
    let lane = (total % 4) as u8;
    f.expr(ExprKind::Swizzle(chunk, [lane, 0, 0, 0], 1), TY_U32)
}

fn decode_ubo_word(f: &mut IrFunction, word: ExprId, scalar: IrScalar) -> ExprId {
    match scalar {
        IrScalar::U32 => word,
        IrScalar::I32 | IrScalar::F32 => f.expr(ExprKind::Bitcast(word), scalar.ty_id()),
        IrScalar::Bool => {
            let z = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
            f.expr(ExprKind::Binary(BinOp::Ne, word, z), TY_BOOL)
        }
        _ => word,
    }
}

pub(super) enum UboStep<'a> {
    Field(&'a str),
    Index(&'a GlslExpr),
}

pub(super) fn validate_ubo_steps(
    env: &SharedEnv<'_>,
    steps: &[UboStep<'_>],
    mut ty: GlslType,
    mut row_major: bool,
    mut ubo_idx: Option<usize>,
) -> Result<bool, GpuError> {
    for step in steps.iter().rev() {
        match step {
            UboStep::Field(field) => {
                let GlslType::Struct(si) = ty else { return Ok(false); };
                let found = if let Some(ui) = ubo_idx.take() {
                    env.checked.ubos[ui].fields.iter().find(|f| f.0 == *field).map(|f| (f.1.clone(), f.3))
                } else {
                    env.checked.structs[si].fields.iter().find(|f| f.0 == *field).map(|f| (f.1.clone(), false))
                };
                let Some((fty, frm)) = found else {
                    return Err(GpuError::ShaderCompile(format!("unknown uniform struct field '.{field}'")));
                };
                ty = fty;
                row_major = frm;
            }
            UboStep::Index(_) => match &ty {
                GlslType::Array(elem, _) => ty = (**elem).clone(),
                GlslType::Mat(..) if row_major => return Ok(false),
                GlslType::Mat(_, rows) => ty = GlslType::Vec(*rows),
                _ => return Ok(false),
            },
        }
    }
    Ok(true)
}

pub(super) fn clamp_ubo_index(f: &mut IrFunction, iv: ExprId, max_idx: u32, stride_chunks: u32) -> ExprId {
    let clamped_u = if f.ty_of(iv) == TY_U32 {
        let m = f.expr(ExprKind::Lit(IrLit::U32(max_idx)), TY_U32);
        f.expr(ExprKind::Builtin(Builtin::Min, vec![iv, m]), TY_U32)
    } else {
        let iv = if f.ty_of(iv) == TY_I32 { iv } else { f.expr(ExprKind::Convert(iv), TY_I32) };
        let z = f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32);
        let m = f.expr(ExprKind::Lit(IrLit::I32(max_idx as i32)), TY_I32);
        let lo = f.expr(ExprKind::Builtin(Builtin::Max, vec![iv, z]), TY_I32);
        let cl = f.expr(ExprKind::Builtin(Builtin::Min, vec![lo, m]), TY_I32);
        f.expr(ExprKind::Convert(cl), TY_U32)
    };
    if stride_chunks == 1 {
        clamped_u
    } else {
        let sc = f.expr(ExprKind::Lit(IrLit::U32(stride_chunks)), TY_U32);
        f.expr(ExprKind::Binary(BinOp::Mul, clamped_u, sc), TY_U32)
    }
}

/// Loads a GLSL `std140` value from a `uvec4[N]`-backed uniform buffer at `loc`.
pub(super) fn load_std140_value(
    m: &mut IrModule,
    f: &mut IrFunction,
    env: &SharedEnv<'_>,
    loc: &UboLocation,
    budget: &LowerBudget,
) -> Result<ExprId, GpuError> {
    budget.step(f.exprs.len())?;
    Ok(match &loc.ty {
        GlslType::Bool => {
            let w = read_ubo_word(f, env, loc, 0);
            decode_ubo_word(f, w, IrScalar::Bool)
        }
        GlslType::Int => {
            let w = read_ubo_word(f, env, loc, 0);
            decode_ubo_word(f, w, IrScalar::I32)
        }
        GlslType::Uint => read_ubo_word(f, env, loc, 0),
        GlslType::Float => {
            let w = read_ubo_word(f, env, loc, 0);
            decode_ubo_word(f, w, IrScalar::F32)
        }
        GlslType::BVec(n) => {
            let vt = m.vec_ty(*n, IrScalar::Bool);
            let lanes = (0..*n as u32)
                .map(|k| {
                    let w = read_ubo_word(f, env, loc, k);
                    decode_ubo_word(f, w, IrScalar::Bool)
                })
                .collect();
            f.expr(ExprKind::Construct(lanes), vt)
        }
        GlslType::Vec(n) | GlslType::IVec(n) | GlslType::UVec(n) => {
            let scalar = match &loc.ty {
                GlslType::Vec(_) => IrScalar::F32,
                GlslType::IVec(_) => IrScalar::I32,
                _ => IrScalar::U32,
            };
            let vt = m.vec_ty(*n, scalar);
            let base_word = loc.byte_rem / 4;
            if base_word + (*n as u32) <= 4 {
                let chunk = read_ubo_chunk(f, env, loc, 0);
                let uv = if *n == 4 && base_word == 0 {
                    chunk
                } else {
                    let mut sw = [0u8; 4];
                    for k in 0..(*n as usize) {
                        sw[k] = base_word as u8 + k as u8;
                    }
                    let uvt = m.vec_ty(*n, IrScalar::U32);
                    f.expr(ExprKind::Swizzle(chunk, sw, *n), uvt)
                };
                if scalar == IrScalar::U32 {
                    uv
                } else {
                    f.expr(ExprKind::Bitcast(uv), vt)
                }
            } else {
                let lanes = (0..*n as u32)
                    .map(|k| {
                        let w = read_ubo_word(f, env, loc, k);
                        decode_ubo_word(f, w, scalar)
                    })
                    .collect();
                f.expr(ExprKind::Construct(lanes), vt)
            }
        }
        GlslType::Mat(c, r) if loc.row_major => {
            let mt = m.ty(IrTy::Mat(*c, *r));
            let mut row_vecs = Vec::with_capacity(*r as usize);
            for row in 0..*r as u32 {
                let row_loc = UboLocation {
                    chunk_base: loc.chunk_base + row,
                    byte_rem: 0,
                    ty: GlslType::Vec(*c),
                    row_major: false,
                    ..*loc
                };
                row_vecs.push(load_std140_value(m, f, env, &row_loc, budget)?);
            }
            let mut cols = Vec::with_capacity(*c as usize);
            let col_ty = m.vec_ty(*r, IrScalar::F32);
            for ci in 0..*c {
                let elems = row_vecs
                    .iter()
                    .map(|&rv| f.expr(ExprKind::Swizzle(rv, [ci, 0, 0, 0], 1), TY_F32))
                    .collect();
                cols.push(f.expr(ExprKind::Construct(elems), col_ty));
            }
            f.expr(ExprKind::Construct(cols), mt)
        }
        GlslType::Mat(c, r) => {
            let mt = m.ty(IrTy::Mat(*c, *r));
            let mut cols = Vec::with_capacity(*c as usize);
            for k in 0..*c as u32 {
                let col_loc = UboLocation {
                    chunk_base: loc.chunk_base + k,
                    byte_rem: 0,
                    ty: GlslType::Vec(*r),
                    ..*loc
                };
                cols.push(load_std140_value(m, f, env, &col_loc, budget)?);
            }
            f.expr(ExprKind::Construct(cols), mt)
        }
        GlslType::Array(elem, count) => {
            let arr_ty = glsl_to_ir_ty(m, &loc.ty, &env.struct_tys);
            let (es, ea) = std140_layout(elem, &env.checked.structs);
            let stride_chunks = round_up(es, ea.max(16)) / 16;
            let mut elems = Vec::with_capacity((*count as usize).min(256));
            for k in 0..*count {
                let el_loc = UboLocation {
                    chunk_base: loc.chunk_base + k * stride_chunks,
                    byte_rem: 0,
                    ty: (**elem).clone(),
                    ..*loc
                };
                elems.push(load_std140_value(m, f, env, &el_loc, budget)?);
            }
            f.expr(ExprKind::Construct(elems), arr_ty)
        }
        GlslType::Struct(si) => {
            let sty = env.struct_tys[*si];
            let fields = env.checked.structs[*si].fields.clone();
            let mut vals = Vec::with_capacity(fields.len());
            let mut off = 0u32;
            for (_, fty) in fields {
                let (fs, fa) = std140_layout(&fty, &env.checked.structs);
                off = round_up(off, fa);
                let total_rem = loc.byte_rem + off;
                let floc = UboLocation {
                    chunk_base: loc.chunk_base + total_rem / 16,
                    byte_rem: total_rem % 16,
                    ty: fty,
                    ..*loc
                };
                vals.push(load_std140_value(m, f, env, &floc, budget)?);
                off += fs;
            }
            f.expr(ExprKind::Construct(vals), sty)
        }
        _ => f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32),
    })
}

pub(super) fn load_mp_rt(f: &mut IrFunction, env: &SharedEnv<'_>) -> ExprId {
    let uni = f.expr(ExprKind::Global(env.mp_uni_g), env.mp_uni_ty);
    f.expr(ExprKind::Field(uni, env.rt_ir_idx), env.vec4f)
}

pub(super) fn load_mp_frag_y(f: &mut IrFunction, env: &SharedEnv<'_>) -> ExprId {
    let uni = f.expr(ExprKind::Global(env.mp_uni_g), env.mp_uni_ty);
    f.expr(ExprKind::Field(uni, env.frag_y_ir_idx), env.vec2f)
}

pub(super) fn ast_has_effects(e: &GlslExpr) -> bool {
    match &e.kind {
        GlslExprKind::Call { .. } | GlslExprKind::MethodCall { .. } | GlslExprKind::Assign(..) => true,
        GlslExprKind::Unary(op, inner) => {
            matches!(op, GlslUnaryOp::PreInc | GlslUnaryOp::PreDec | GlslUnaryOp::PostInc | GlslUnaryOp::PostDec)
                || ast_has_effects(inner)
        }
        GlslExprKind::Binary(_, a, b) | GlslExprKind::Comma(a, b) | GlslExprKind::Index(a, b) => {
            ast_has_effects(a) || ast_has_effects(b)
        }
        GlslExprKind::Ternary(c, t, f) => ast_has_effects(c) || ast_has_effects(t) || ast_has_effects(f),
        GlslExprKind::Field(a, _) => ast_has_effects(a),
        GlslExprKind::ArrayCtor { args, .. } => args.iter().any(ast_has_effects),
        _ => false,
    }
}

/// Whether evaluating `e` calls a function.
fn calls(f: &IrFunction, e: ExprId) -> bool {
    if e == NO_EXPR {
        return false;
    }
    let any = |es: &[ExprId]| es.iter().any(|&x| calls(f, x));
    match &f.exprs[e as usize].kind {
        ExprKind::Call(..) => true,
        ExprKind::Field(a, _)
        | ExprKind::Swizzle(a, ..)
        | ExprKind::Deref(a)
        | ExprKind::Unary(_, a)
        | ExprKind::Convert(a)
        | ExprKind::Bitcast(a)
        | ExprKind::AddrOf(a)
        | ExprKind::TexSize(a) => calls(f, *a),
        ExprKind::Index(a, b) | ExprKind::Binary(_, a, b) => any(&[*a, *b]),
        ExprKind::Select(a, b, c) | ExprKind::DepthClip(a, b, c) => any(&[*a, *b, *c]),
        ExprKind::TexLoad(a, b, c, d) => any(&[*a, *b, *c, *d]),
        ExprKind::Construct(args) | ExprKind::Builtin(_, args) => any(args),
        ExprKind::Sample(s) => any(&[s.tex, s.coord, s.lod, s.dx, s.dy, s.reference]),
        _ => false,
    }
}

impl<'a, 'b> LowerCtx<'a, 'b> {
    /// Evaluates `e` for its effects alone. Assignments are statements already, so only
    /// calls remain: a call stands as a statement, a value built from calls goes to a
    /// temporary (no backend reads `type(name);` as an expression), anything else is dropped.
    pub(super) fn discard_value(&mut self, e: ExprId) {
        if !calls(self.f, e) {
            return;
        }
        if matches!(self.f.exprs[e as usize].kind, ExprKind::Call(..)) {
            self.stmts.push(Stmt::Expr(e));
        } else {
            let ty = self.f.ty_of(e);
            let unused = self.f.local(crate::shader_ident_id("unused"), 0, ty, false, LocalKind::Temp);
            self.stmts.push(Stmt::Local(unused, e));
        }
    }
}

