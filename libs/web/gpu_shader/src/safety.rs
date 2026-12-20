#![forbid(unsafe_code)]

//! Mandatory, unbypassable security transformations executed on every `IrModule`
//! before any backend codegen (MSL, SPIR-V, HLSL, GLSL ES 3.00):
//!
//! 1. Recursion / call-graph cycle rejection & complexity / memory caps.
//! 2. Loop-fuel `_mp_iter` injection (`WEB_SHADER_MAX_LOOP_ITERS = 1_048_576`).
//! 3. Fixed-array / vector / matrix / `TexLoad` (`texelFetch`/`textureLoad`) bounds clamping.
//! 4. Safe integer division & modulo (`denom == 0`, `INT_MIN / -1`).

use std::time::Instant;

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::GpuError;

use crate::{shader_ident_id, ShaderCompileLimits, WEB_SHADER_MAX_LOOP_ITERS};

pub fn run_safety_passes(
    m: &mut IrModule,
    limits: &ShaderCompileLimits,
    started: Instant,
) -> Result<(), GpuError> {
    check_deadline(started, limits)?;
    // 1. Complexity, memory, and call-graph cycle gate
    check_complexity_and_recursion(m, limits)?;

    // 2. Loop-fuel `_mp_iter` injection
    let iter_g = m.global(IrGlobalKind::IterCounter, shader_ident_id("_mp_iter"), TY_U32);
    for f in &mut m.functions {
        let mut body = std::mem::take(&mut f.body);
        inject_loop_fuel(f, iter_g, &mut body);
        f.body = body;
    }

    // 3. Fixed-array / vector / matrix / TexLoad bounds clamping
    clamp_indices_and_tex_loads(m);

    // 4. Safe integer division & modulo
    guard_integer_div_rem(m);

    // Final post-transform cap and wall-clock verification
    check_deadline(started, limits)?;
    let total_exprs: usize = m.functions.iter().map(|f| f.exprs.len()).sum();
    if total_exprs > limits.max_ir_exprs.saturating_mul(2) {
        return Err(GpuError::ShaderCompile(format!(
            "safety-hardened IR expression count {total_exprs} exceeded cap"
        )));
    }
    Ok(())
}

fn check_deadline(started: Instant, limits: &ShaderCompileLimits) -> Result<(), GpuError> {
    if started.elapsed().as_millis() as u64 > limits.max_compile_ms {
        return Err(GpuError::ShaderCompile(format!(
            "shader compile exceeded wall-clock cap ({} ms)",
            limits.max_compile_ms
        )));
    }
    Ok(())
}

fn check_complexity_and_recursion(m: &IrModule, limits: &ShaderCompileLimits) -> Result<(), GpuError> {
    if m.functions.len() > limits.max_ir_functions {
        return Err(GpuError::ShaderCompile(format!(
            "IR function count {} exceeds limit {}",
            m.functions.len(),
            limits.max_ir_functions
        )));
    }
    let total_exprs: usize = m.functions.iter().map(|f| f.exprs.len()).sum();
    if total_exprs > limits.max_ir_exprs {
        return Err(GpuError::ShaderCompile(format!(
            "IR expression count {total_exprs} exceeds limit {}",
            limits.max_ir_exprs
        )));
    }
    for s in &m.structs {
        if s.fields.len() > limits.max_struct_fields {
            return Err(GpuError::ShaderCompile(format!(
                "IR struct field count {} exceeds limit {}",
                s.fields.len(),
                limits.max_struct_fields
            )));
        }
    }

    let mut wg_bytes = 0usize;
    for g in &m.globals {
        if g.kind == IrGlobalKind::Io(IrIo::Workgroup) {
            let (sz, _) = ir_layout(m, g.ty);
            wg_bytes = wg_bytes.saturating_add(sz as usize);
            if wg_bytes > limits.max_workgroup_storage_bytes {
                return Err(GpuError::ShaderCompile(format!(
                    "workgroup storage {wg_bytes} exceeds limit {}",
                    limits.max_workgroup_storage_bytes
                )));
            }
        }
    }

    for f in &m.functions {
        let mut local_bytes = 0usize;
        for l in &f.locals {
            let (sz, _) = ir_layout(m, l.ty);
            let sz = sz as usize;
            if matches!(m.get(l.ty), IrTy::Array(_, n) if *n > 0) && sz > limits.max_local_array_bytes {
                return Err(GpuError::ShaderCompile(format!(
                    "local array size {sz} exceeds limit {}",
                    limits.max_local_array_bytes
                )));
            }
            local_bytes = local_bytes.saturating_add(sz);
            if local_bytes > limits.max_private_memory_bytes {
                return Err(GpuError::ShaderCompile(format!(
                    "function private memory {local_bytes} exceeds limit {}",
                    limits.max_private_memory_bytes
                )));
            }
        }
    }

    // 3-color DFS call-graph cycle detection (forbids direct & mutual recursion)
    let n = m.functions.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (fi, f) in m.functions.iter().enumerate() {
        let live = live_exprs(f);
        for (ei, e) in f.exprs.iter().enumerate() {
            if !live[ei] {
                continue;
            }
            if let ExprKind::Call(callee, _) = e.kind {
                let c = callee as usize;
                if c < n && !adj[fi].contains(&c) {
                    adj[fi].push(c);
                }
            }
        }
    }
    let mut color = vec![0u8; n]; // 0 = white, 1 = gray, 2 = black
    for start in 0..n {
        if color[start] == 0 && has_cycle(start, &adj, &mut color) {
            return Err(GpuError::ShaderCompile(format!(
                "recursion is forbidden in web shaders (cycle involving '{}')",
                m.functions[start].name
            )));
        }
    }
    Ok(())
}

fn has_cycle(u: usize, adj: &[Vec<usize>], color: &mut [u8]) -> bool {
    color[u] = 1;
    for &v in &adj[u] {
        if color[v] == 1 {
            return true;
        }
        if color[v] == 0 && has_cycle(v, adj, color) {
            return true;
        }
    }
    color[u] = 2;
    false
}

// --- Pass 2: Loop-fuel `_mp_iter` injection ---

fn inject_loop_fuel(f: &mut IrFunction, iter_g: GlobalId, stmts: &mut [Stmt]) {
    for stmt in stmts.iter_mut() {
        match stmt {
            Stmt::If(_, a, b) => {
                inject_loop_fuel(f, iter_g, a);
                inject_loop_fuel(f, iter_g, b);
            }
            Stmt::Loop(body) => {
                inject_loop_fuel(f, iter_g, body);
                let fuel = build_fuel_stmts(f, iter_g);
                body.splice(0..0, fuel);
            }
            Stmt::For(var, start, end, body) => {
                let v = *var;
                let s = *start;
                let e = *end;
                inject_loop_fuel(f, iter_g, body);
                if !is_statically_small_for(f, v, s, e, body) {
                    let fuel = build_fuel_stmts(f, iter_g);
                    body.splice(0..0, fuel);
                }
            }
            _ => {}
        }
    }
}

fn build_fuel_stmts(f: &mut IrFunction, iter_g: GlobalId) -> [Stmt; 2] {
    let g_lhs = f.expr(ExprKind::Global(iter_g), TY_U32);
    let one = f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
    let inc = Stmt::CompoundAssign(g_lhs, BinOp::Add, one);
    let g_chk = f.expr(ExprKind::Global(iter_g), TY_U32);
    let cap = f.expr(ExprKind::Lit(IrLit::U32(WEB_SHADER_MAX_LOOP_ITERS)), TY_U32);
    let over = f.expr(ExprKind::Binary(BinOp::Gt, g_chk, cap), TY_BOOL);
    let brk = Stmt::If(over, vec![Stmt::Break], Vec::new());
    [inc, brk]
}

fn is_statically_small_for(
    f: &IrFunction,
    var: LocalId,
    start: ExprId,
    end: ExprId,
    body: &[Stmt],
) -> bool {
    let s = match f.exprs[start as usize].kind {
        ExprKind::Lit(IrLit::U32(v)) => v as i64,
        ExprKind::Lit(IrLit::I32(v)) => v as i64,
        _ => return false,
    };
    let e = match f.exprs[end as usize].kind {
        ExprKind::Lit(IrLit::U32(v)) => v as i64,
        ExprKind::Lit(IrLit::I32(v)) => v as i64,
        _ => return false,
    };
    if e < s || (e - s) > 64 {
        return false;
    }
    !stmts_mutate_local(f, body, var)
}

fn stmts_mutate_local(f: &IrFunction, stmts: &[Stmt], var: LocalId) -> bool {
    stmts.iter().any(|s| match s {
        Stmt::Assign(p, _) | Stmt::CompoundAssign(p, _, _) => {
            matches!(f.exprs[*p as usize].kind, ExprKind::Local(l) if l == var)
        }
        Stmt::If(_, a, b) => stmts_mutate_local(f, a, var) || stmts_mutate_local(f, b, var),
        Stmt::For(_, _, _, b) | Stmt::Loop(b) => stmts_mutate_local(f, b, var),
        _ => false,
    })
}

// --- Pass 3: Bounds clamping for fixed arrays, vectors, matrices, and TexLoad ---

fn integer_zero_one(f: &mut IrFunction, unsigned: bool) -> [ExprId; 2] {
    [0, 1].map(|value| {
        if unsigned {
            f.expr(ExprKind::Lit(IrLit::U32(value)), TY_U32)
        } else {
            f.expr(ExprKind::Lit(IrLit::I32(value as i32)), TY_I32)
        }
    })
}

fn clamp_indices_and_tex_loads(m: &mut IrModule) {
    let vec2f = m.vec_ty(2, IrScalar::F32);
    let vec3f = m.vec_ty(3, IrScalar::F32);
    let ivec2 = m.vec_ty(2, IrScalar::I32);
    let ivec3 = m.vec_ty(3, IrScalar::I32);
    let uvec2 = m.vec_ty(2, IrScalar::U32);
    let uvec3 = m.vec_ty(3, IrScalar::U32);

    for f in &mut m.functions {
        let orig_len = f.exprs.len();
        for ei in 0..orig_len {
            match f.exprs[ei].kind {
                ExprKind::Index(base, idx) => {
                    let bty = f.exprs[base as usize].ty;
                    let bound = match &m.types[bty as usize] {
                        IrTy::Array(_, n) if *n > 0 => Some(*n),
                        IrTy::Vec(lanes, _) if *lanes > 0 => Some(*lanes as u32),
                        IrTy::Mat(cols, _) if *cols > 0 => Some(*cols as u32),
                        _ => None,
                    };
                    if let Some(len) = bound {
                        let clamped = build_clamped_index(f, idx, len - 1, &m.types);
                        f.exprs[ei].kind = ExprKind::Index(base, clamped);
                    }
                }
                ExprKind::TexLoad(tex, coord, layer, lod) => {
                    let tex_ty = f.exprs[tex as usize].ty;
                    let is_3d = matches!(m.types[tex_ty as usize], IrTy::Texture(TextureType::Texture3d));
                    let cty = f.exprs[coord as usize].ty;
                    let is_unsigned = matches!(m.types[cty as usize], IrTy::Vec(_, IrScalar::U32));
                    let (sz_f_ty, signed, unsigned) = if is_3d { (vec3f, ivec3, uvec3) } else { (vec2f, ivec2, uvec2) };
                    let sz_i_ty = if is_unsigned { unsigned } else { signed };
                    let [zero, one] = integer_zero_one(f, is_unsigned);
                    let one_val = f.expr(ExprKind::Construct(vec![one]), sz_i_ty);
                    let zero_val = f.expr(ExprKind::Construct(vec![zero]), sz_i_ty);
                    let sz_f = f.expr(ExprKind::TexSize(tex), sz_f_ty);
                    let sz_i = f.expr(ExprKind::Convert(sz_f), sz_i_ty);
                    let sz_m1 = f.expr(ExprKind::Binary(BinOp::Sub, sz_i, one_val), sz_i_ty);
                    let hi = f.expr(ExprKind::Builtin(Builtin::Max, vec![sz_m1, zero_val]), sz_i_ty);
                    let c_lo = f.expr(ExprKind::Builtin(Builtin::Max, vec![coord, zero_val]), sz_i_ty);
                    let clamped_coord = f.expr(ExprKind::Builtin(Builtin::Min, vec![c_lo, hi]), sz_i_ty);

                    let clamped_lod = if lod != NO_EXPR {
                        let lty = f.exprs[lod as usize].ty;
                        if lty == TY_U32 {
                            let max_lod = f.expr(ExprKind::Lit(IrLit::U32(15)), TY_U32);
                            f.expr(ExprKind::Builtin(Builtin::Min, vec![lod, max_lod]), TY_U32)
                        } else {
                            let z = f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32);
                            let max_lod = f.expr(ExprKind::Lit(IrLit::I32(15)), TY_I32);
                            let lo = f.expr(ExprKind::Builtin(Builtin::Max, vec![lod, z]), TY_I32);
                            f.expr(ExprKind::Builtin(Builtin::Min, vec![lo, max_lod]), TY_I32)
                        }
                    } else {
                        NO_EXPR
                    };
                    let clamped_layer = if layer != NO_EXPR {
                        let lty = f.exprs[layer as usize].ty;
                        if lty == TY_U32 {
                            layer
                        } else {
                            let z = f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32);
                            f.expr(ExprKind::Builtin(Builtin::Max, vec![layer, z]), TY_I32)
                        }
                    } else {
                        NO_EXPR
                    };
                    f.exprs[ei].kind = ExprKind::TexLoad(tex, clamped_coord, clamped_layer, clamped_lod);
                }
                _ => {}
            }
        }
    }
}

fn build_clamped_index(f: &mut IrFunction, idx: ExprId, max_idx: u32, types: &[IrTy]) -> ExprId {
    let it = f.exprs[idx as usize].ty;
    let hi = f.expr(ExprKind::Lit(IrLit::U32(max_idx)), TY_U32);
    match types[it as usize] {
        IrTy::Scalar(IrScalar::U32) => f.expr(ExprKind::Builtin(Builtin::Min, vec![idx, hi]), TY_U32),
        _ => {
            let zero = f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32);
            let idx_i = if it == TY_I32 { idx } else { f.expr(ExprKind::Convert(idx), TY_I32) };
            let non_neg = f.expr(ExprKind::Builtin(Builtin::Max, vec![idx_i, zero]), TY_I32);
            let as_u = f.expr(ExprKind::Convert(non_neg), TY_U32);
            f.expr(ExprKind::Builtin(Builtin::Min, vec![as_u, hi]), TY_U32)
        }
    }
}

// --- Pass 4: Safe integer division & modulo ---

fn guard_integer_div_rem(m: &mut IrModule) {
    // Pre-register bool vector types that may be needed
    let bvec_tys = [
        TY_BOOL,
        TY_BOOL,
        m.vec_ty(2, IrScalar::Bool),
        m.vec_ty(3, IrScalar::Bool),
        m.vec_ty(4, IrScalar::Bool),
    ];

    for f in &mut m.functions {
        let orig_len = f.exprs.len();
        for ei in 0..orig_len {
            if let ExprKind::Binary(op @ (BinOp::Div | BinOp::Rem), a, b) = f.exprs[ei].kind {
                let ty = f.exprs[ei].ty;
                let divisor = build_safe_divisor(f, a, b, ty, &m.types, &bvec_tys);
                f.exprs[ei].kind = ExprKind::Binary(op, a, divisor);
            }
        }
        let mut body = std::mem::take(&mut f.body);
        guard_compound_div_rem(f, &mut body, &m.types, &bvec_tys);
        f.body = body;
    }
}

fn guard_compound_div_rem(f: &mut IrFunction, stmts: &mut [Stmt], types: &[IrTy], bvec_tys: &[TyId; 5]) {
    for s in stmts.iter_mut() {
        match s {
            Stmt::CompoundAssign(p, BinOp::Div | BinOp::Rem, rhs) => {
                let pt = f.exprs[*p as usize].ty;
                *rhs = build_safe_divisor(f, *p, *rhs, pt, types, bvec_tys);
            }
            Stmt::If(_, a, b) => {
                guard_compound_div_rem(f, a, types, bvec_tys);
                guard_compound_div_rem(f, b, types, bvec_tys);
            }
            Stmt::For(_, _, _, b) | Stmt::Loop(b) => {
                guard_compound_div_rem(f, b, types, bvec_tys);
            }
            _ => {}
        }
    }
}

fn build_safe_divisor(
    f: &mut IrFunction,
    a: ExprId,
    b: ExprId,
    ty: TyId,
    types: &[IrTy],
    bvec_tys: &[TyId; 5],
) -> ExprId {
    let (scalar, lanes) = match types[ty as usize] {
        IrTy::Scalar(s) => (s, 1),
        IrTy::Vec(n, s) => (s, n as usize),
        _ => return b,
    };
    if !matches!(scalar, IrScalar::I32 | IrScalar::U32) { return b; }
    let cond_ty = bvec_tys[lanes];
    let [z, o] = integer_zero_one(f, scalar == IrScalar::U32);
    let splat = |f: &mut IrFunction, lit: ExprId| -> ExprId {
        if lanes > 1 { f.expr(ExprKind::Construct(vec![lit]), ty) } else { lit }
    };
    if scalar == IrScalar::U32 {
        let zv = splat(f, z);
        let ov = splat(f, o);
        let is_zero = f.expr(ExprKind::Binary(BinOp::Eq, b, zv), cond_ty);
        f.expr(ExprKind::Select(is_zero, ov, b), ty)
    } else {
        let m1 = f.expr(ExprKind::Lit(IrLit::I32(-1)), TY_I32);
        let imin = f.expr(ExprKind::Lit(IrLit::I32(i32::MIN)), TY_I32);
        let zv = splat(f, z);
        let ov = splat(f, o);
        let m1v = splat(f, m1);
        let iminv = splat(f, imin);
        let is_zero = f.expr(ExprKind::Binary(BinOp::Eq, b, zv), cond_ty);
        let is_min = f.expr(ExprKind::Binary(BinOp::Eq, a, iminv), cond_ty);
        let is_m1 = f.expr(ExprKind::Binary(BinOp::Eq, b, m1v), cond_ty);
        let is_ovf = f.expr(ExprKind::Binary(BinOp::LogicAnd, is_min, is_m1), cond_ty);
        let bad = f.expr(ExprKind::Binary(BinOp::LogicOr, is_zero, is_ovf), cond_ty);
        f.expr(ExprKind::Select(bad, ov, b), ty)
    }
}
