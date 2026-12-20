#![forbid(unsafe_code)]

//! GLSL constant evaluation, struct/type resolution, std140 uniform reflection,
//! per-function memory caps, and identifier collection.

use std::collections::HashMap;

use makepad_shader::shader_ir::round_up;
use makepad_web_types::{GpuError, WebGlActiveUniform};

use crate::glsl_ast::*;
use crate::glsl_check::{resolve_base_type, CheckedStruct, GlslType};
use crate::ShaderCompileLimits;

pub(crate) fn find_free_slots(used: &mut [bool], count: u32) -> Result<u32, GpuError> {
    let count = count.max(1) as usize;
    let mut start = 0;
    for end in 0..used.len() {
        if used[end] {
            start = end + 1;
        } else if end + 1 - start == count {
            used[start..=end].fill(true);
            return Ok(start as u32);
        }
    }
    Err(GpuError::ShaderCompile("shader exceeds maximum attribute/varying slots".into()))
}

pub(crate) fn collect_consts(unit: &GlslUnit, out: &mut HashMap<String, i64>) {
    for d in &unit.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if v.qualifiers.is_const {
                if let Some(init) = &v.init {
                    if let Some(val) = eval_const_i64(init, out) {
                        out.insert(v.name.clone(), val);
                    }
                }
            }
        }
    }
}

pub fn eval_const_i64(expr: &GlslExpr, consts: &HashMap<String, i64>) -> Option<i64> {
    match &expr.kind {
        GlslExprKind::IntLit(v) => Some(*v),
        GlslExprKind::UintLit(v) => Some(*v as i64),
        GlslExprKind::BoolLit(b) => Some(i64::from(*b)),
        GlslExprKind::Ident(n) => consts.get(n).copied(),
        GlslExprKind::Unary(op, inner) => {
            let v = eval_const_i64(inner, consts)?;
            match op {
                GlslUnaryOp::Pos => Some(v),
                GlslUnaryOp::Neg => Some(v.wrapping_neg()),
                GlslUnaryOp::Not => Some(i64::from(v == 0)),
                GlslUnaryOp::BitNot => Some(!v),
                _ => None,
            }
        }
        GlslExprKind::Binary(op, l, r) => {
            let a = eval_const_i64(l, consts)?;
            let b = eval_const_i64(r, consts)?;
            Some(match op {
                GlslBinOp::Shl => a.wrapping_shl(b as u32),
                GlslBinOp::Shr => a.wrapping_shr(b as u32),
                GlslBinOp::And => i64::from(a != 0 && b != 0),
                GlslBinOp::Or => i64::from(a != 0 || b != 0),
                GlslBinOp::Xor => i64::from((a != 0) != (b != 0)),
                _ => op.wrapping_i64(a, b).or_else(|| op.compare(a, b).map(i64::from))?,
            })
        }
        GlslExprKind::Ternary(c, t, f) => {
            let cv = eval_const_i64(c, consts)?;
            if cv != 0 { eval_const_i64(t, consts) } else { eval_const_i64(f, consts) }
        }
        GlslExprKind::Call { callee, args } if args.len() == 1 && matches!(callee.as_str(), "int" | "uint") => {
            eval_const_i64(&args[0], consts).or_else(|| eval_const_f64(&args[0], consts).map(|v| v as i64))
        }
        GlslExprKind::Comma(_, last) => eval_const_i64(last, consts),
        _ => None,
    }
}

/// Folds a constant scalar float expression, as array sizes like `int(max(1.0, 2.0))` need.
pub fn eval_const_f64(expr: &GlslExpr, consts: &HashMap<String, i64>) -> Option<f64> {
    let f = |e: &GlslExpr| eval_const_f64(e, consts);
    match &expr.kind {
        GlslExprKind::FloatLit(v) => Some(*v),
        GlslExprKind::Unary(GlslUnaryOp::Pos, inner) => f(inner),
        GlslExprKind::Unary(GlslUnaryOp::Neg, inner) => f(inner).map(|v| -v),
        GlslExprKind::Binary(op, l, r) => {
            let (a, b) = (f(l)?, f(r)?);
            match op {
                GlslBinOp::Add => Some(a + b),
                GlslBinOp::Sub => Some(a - b),
                GlslBinOp::Mul => Some(a * b),
                GlslBinOp::Div => Some(a / b),
                _ => None,
            }
        }
        GlslExprKind::Ternary(c, t, e) => {
            if eval_const_i64(c, consts)? != 0 { f(t) } else { f(e) }
        }
        GlslExprKind::Comma(_, last) => f(last),
        GlslExprKind::Call { callee, args } => {
            let v: Vec<f64> = args.iter().map(f).collect::<Option<_>>().or_else(|| {
                // `float(int)` is the one call here that takes a non-float.
                (callee == "float" && args.len() == 1).then(|| eval_const_i64(&args[0], consts).map(|i| vec![i as f64])).flatten()
            })?;
            Some(match (callee.as_str(), v.as_slice()) {
                ("float", [x]) => *x,
                ("inversesqrt", [x]) => 1.0 / x.sqrt(),
                ("atan", [y, x]) => y.atan2(*x),
                ("radians", [x]) => x.to_radians(),
                ("degrees", [x]) => x.to_degrees(),
                ("min", [a, b]) => a.min(*b),
                ("max", [a, b]) => a.max(*b),
                ("pow", [a, b]) => a.powf(*b),
                ("mod", [a, b]) => a - b * (a / b).floor(),
                ("step", [edge, x]) => if x < edge { 0.0 } else { 1.0 },
                ("clamp", [x, lo, hi]) => x.max(*lo).min(*hi),
                ("mix", [a, b, t]) => a * (1.0 - t) + b * t,
                ("length", [x]) => x.abs(),
                (name, [x]) => crate::operators::const_unary(name)?(*x),
                _ => return None,
            })
        }
        _ => None,
    }
}

/// Evaluates constant `ivec2`/`ivec3`/`ivec4` expressions to integer lane values.
pub(crate) fn eval_const_ivec(expr: &GlslExpr, consts: &HashMap<String, i64>) -> Option<Vec<i64>> {
    match &expr.kind {
        GlslExprKind::Call { callee, args } if matches!(callee.as_str(), "ivec2" | "ivec3" | "ivec4") => {
            let need = match callee.as_str() { "ivec2" => 2, "ivec3" => 3, _ => 4 };
            let mut lanes = Vec::new();
            for a in args {
                if let Some(v) = eval_const_i64(a, consts) {
                    lanes.push(v);
                } else if let Some(vs) = eval_const_ivec(a, consts) {
                    lanes.extend(vs);
                } else {
                    return None;
                }
            }
            if lanes.len() == 1 {
                return Some(vec![lanes[0]; need]);
            }
            (lanes.len() >= need).then(|| { lanes.truncate(need); lanes })
        }
        GlslExprKind::Unary(GlslUnaryOp::Pos, inner) => eval_const_ivec(inner, consts),
        GlslExprKind::Unary(GlslUnaryOp::Neg, inner) => {
            Some(eval_const_ivec(inner, consts)?.into_iter().map(i64::wrapping_neg).collect())
        }
        GlslExprKind::Binary(op @ (GlslBinOp::Add | GlslBinOp::Sub | GlslBinOp::Mul), l, r) => {
            let a = eval_const_ivec(l, consts)?;
            let b = eval_const_ivec(r, consts)?;
            if a.len() != b.len() { return None; }
            a.into_iter().zip(b).map(|(x, y)| op.wrapping_i64(x, y)).collect()
        }
        GlslExprKind::Ternary(c, t, f) => {
            let cv = eval_const_i64(c, consts)?;
            if cv != 0 { eval_const_ivec(t, consts) } else { eval_const_ivec(f, consts) }
        }
        _ => None,
    }
}

/// Whether `e` is a constant expression. The sequence operator yields one in GLSL ES 1.00
/// (`comma_const`) but never in 3.00.
pub(crate) fn is_const_expr(
    e: &GlslExpr,
    comma_const: bool,
    is_const_var: &impl Fn(&str) -> bool,
    is_user_fn: &impl Fn(&str) -> bool,
) -> bool {
    let rec = |x: &GlslExpr| is_const_expr(x, comma_const, is_const_var, is_user_fn);
    match &e.kind {
        GlslExprKind::BoolLit(_) | GlslExprKind::IntLit(_) | GlslExprKind::UintLit(_) | GlslExprKind::FloatLit(_) => true,
        GlslExprKind::Ident(n) => is_const_var(n),
        GlslExprKind::Unary(op, a) => {
            !matches!(op, GlslUnaryOp::PreInc | GlslUnaryOp::PreDec | GlslUnaryOp::PostInc | GlslUnaryOp::PostDec)
                && rec(a)
        }
        GlslExprKind::Binary(_, a, b) | GlslExprKind::Index(a, b) => {
            rec(a) && rec(b)
        }
        GlslExprKind::Ternary(c, t, f) => {
            rec(c)
                && rec(t)
                && rec(f)
        }
        GlslExprKind::Field(a, _) => rec(a),
        GlslExprKind::ArrayCtor { args, .. } => args.iter().all(rec),
        GlslExprKind::Call { callee, args } => {
            !is_user_fn(callee)
                && !callee.starts_with("texture")
                && !callee.starts_with("texelFetch")
                && !matches!(callee.as_str(), "dFdx" | "dFdy" | "fwidth" | "modf")
                && args.iter().all(rec)
        }
        GlslExprKind::MethodCall { method, args, .. } if method == "length" && args.is_empty() => true,
        GlslExprKind::Comma(a, b) => comma_const && rec(a) && rec(b),
        GlslExprKind::Assign(..) | GlslExprKind::MethodCall { .. } => false,
    }
}

pub(crate) fn disallowed_global_init(
    e: &GlslExpr,
    non_const: &std::collections::HashSet<String>,
    is_user_fn: &impl Fn(&str) -> bool,
) -> Option<&'static str> {
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
        match &cur.kind {
            GlslExprKind::Ident(n) if non_const.contains(n) => {
                return Some("non-constant built-in or interface variable not allowed in global initializer");
            }
            GlslExprKind::Assign(..) => return Some("assignment not allowed in global initializer"),
            GlslExprKind::Unary(GlslUnaryOp::PreInc | GlslUnaryOp::PreDec | GlslUnaryOp::PostInc | GlslUnaryOp::PostDec, _) => {
                return Some("increment/decrement not allowed in global initializer");
            }
            GlslExprKind::Call { callee, .. } => {
                if callee.starts_with("texture") || callee.starts_with("texelFetch")
                    || matches!(callee.as_str(), "dFdx" | "dFdy" | "fwidth")
                {
                    return Some("texture or derivative call not allowed in global initializer");
                }
                if is_user_fn(callee) {
                    return Some("user-defined function call not allowed in global initializer");
                }
            }
            _ => {}
        }
        cur.push_values(&mut stack);
    }
    None
}

pub(crate) fn collect_structs(
    unit: &GlslUnit,
    consts: &HashMap<String, i64>,
    structs: &mut Vec<CheckedStruct>,
    struct_map: &mut HashMap<String, usize>,
    limits: &ShaderCompileLimits,
) -> Result<(), GpuError> {
    for d in &unit.decls {
        if let GlslDecl::StructDef(sd) = d {
            if struct_map.contains_key(&sd.name) {
                continue;
            }
            if sd.fields.len() > limits.max_struct_fields {
                return Err(GpuError::ShaderCompile(format!(
                    "struct '{}' has {} fields, exceeding limit {}",
                    sd.name,
                    sd.fields.len(),
                    limits.max_struct_fields
                )));
            }
            let mut fields = Vec::with_capacity(sd.fields.len());
            for f in &sd.fields {
                let fty = resolve_type_spec(&f.ty, struct_map, consts)?;
                fields.push((f.name.clone(), fty));
            }
            let idx = structs.len();
            structs.push(CheckedStruct { name: sd.name.clone(), fields });
            struct_map.insert(sd.name.clone(), idx);
        }
    }
    Ok(())
}

pub fn resolve_type_spec(
    spec: &GlslTypeSpec,
    struct_map: &HashMap<String, usize>,
    consts: &HashMap<String, i64>,
) -> Result<GlslType, GpuError> {
    let base = resolve_base_type(&spec.base, struct_map)?;
    if let Some(len_expr) = &spec.array_len {
        let len = eval_const_i64(len_expr, consts).ok_or_else(|| {
            GpuError::ShaderCompile("GLSL array length must be a constant integer expression".into())
        })?;
        if len <= 0 || len > 4096 {
            return Err(GpuError::ShaderCompile(format!("invalid GLSL array length {len}")));
        }
        Ok(GlslType::Array(Box::new(base), len as u32))
    } else {
        Ok(base)
    }
}

pub(crate) fn std140_layout_checked(ty: &GlslType, structs: &[CheckedStruct]) -> Result<(u32, u32), GpuError> {
    const MAX_AGG_BYTES: u32 = 16 * 1024 * 1024;
    let ovf = || GpuError::ShaderCompile("GLSL aggregate layout size exceeds limit".into());
    Ok(match ty {
        GlslType::Bool | GlslType::Int | GlslType::Uint | GlslType::Float => (4, 4),
        GlslType::Vec(2) | GlslType::IVec(2) | GlslType::UVec(2) | GlslType::BVec(2) => (8, 8),
        GlslType::Vec(3) | GlslType::IVec(3) | GlslType::UVec(3) | GlslType::BVec(3) => (12, 16),
        GlslType::Vec(4) | GlslType::IVec(4) | GlslType::UVec(4) | GlslType::BVec(4) => (16, 16),
        GlslType::Mat(c, _) => (*c as u32 * 16, 16),
        GlslType::Array(elem, n) => {
            let (es, ea) = std140_layout_checked(elem, structs)?;
            let align = ea.max(16);
            let stride = es.checked_add(align - 1).ok_or_else(ovf)? / align * align;
            let sz = stride.checked_mul((*n).max(1)).ok_or_else(ovf)?;
            if sz > MAX_AGG_BYTES { return Err(ovf()); }
            (sz, align)
        }
        GlslType::Struct(idx) => {
            let mut off = 0u32;
            let mut align = 16u32;
            for (_, ft) in &structs[*idx].fields {
                let (fs, fa) = std140_layout_checked(ft, structs)?;
                off = off.checked_add(fa - 1).ok_or_else(ovf)? / fa * fa;
                off = off.checked_add(fs).ok_or_else(ovf)?;
                align = align.max(fa);
            }
            let sz = off.max(16).checked_add(align - 1).ok_or_else(ovf)? / align * align;
            if sz > MAX_AGG_BYTES { return Err(ovf()); }
            (sz, align)
        }
        _ => (4, 4),
    })
}

pub fn std140_layout(ty: &GlslType, structs: &[CheckedStruct]) -> (u32, u32) {
    match ty {
        GlslType::Bool | GlslType::Int | GlslType::Uint | GlslType::Float => (4, 4),
        GlslType::Vec(2) | GlslType::IVec(2) | GlslType::UVec(2) | GlslType::BVec(2) => (8, 8),
        GlslType::Vec(3) | GlslType::IVec(3) | GlslType::UVec(3) | GlslType::BVec(3) => (12, 16),
        GlslType::Vec(4) | GlslType::IVec(4) | GlslType::UVec(4) | GlslType::BVec(4) => (16, 16),
        GlslType::Mat(c, _) => (*c as u32 * 16, 16),
        GlslType::Array(elem, n) => {
            let (es, ea) = std140_layout(elem, structs);
            let align = ea.max(16);
            let stride = round_up(es, align);
            (stride.saturating_mul((*n).max(1)), align)
        }
        GlslType::Struct(idx) => {
            let mut off = 0u32;
            let mut align = 16u32;
            for (_, ft) in &structs[*idx].fields {
                let (fs, fa) = std140_layout(ft, structs);
                off = round_up(off, fa);
                off = off.saturating_add(fs);
                align = align.max(fa);
            }
            (round_up(off.max(16), align), align)
        }
        _ => (4, 4),
    }
}

pub(crate) fn reflect_uniform_members(
    prefix: &str,
    ty: &GlslType,
    base_offset: u32,
    block_index: i32,
    structs: &[CheckedStruct],
    next_loc: &mut i32,
    out: &mut Vec<WebGlActiveUniform>,
) -> Result<(), GpuError> {
    const MAX_REFLECTED_UNIFORMS: usize = 4096;
    if out.len() >= MAX_REFLECTED_UNIFORMS {
        return Err(GpuError::ShaderCompile("active uniform reflection count exceeds limit".into()));
    }
    match ty {
        GlslType::Struct(idx) => {
            let mut off = base_offset;
            for (fname, fty) in &structs[*idx].fields {
                let (fs, fa) = std140_layout_checked(fty, structs)?;
                off = off.checked_add(fa - 1).ok_or_else(|| GpuError::ShaderCompile("uniform offset overflow".into()))? / fa * fa;
                let name = format!("{prefix}.{fname}");
                reflect_uniform_members(&name, fty, off, block_index, structs, next_loc, out)?;
                off = off.checked_add(fs).ok_or_else(|| GpuError::ShaderCompile("uniform offset overflow".into()))?;
            }
        }
        GlslType::Array(elem, count) => {
            let (es, ea) = std140_layout_checked(elem, structs)?;
            let align = ea.max(16);
            let stride = es.checked_add(align - 1).ok_or_else(|| GpuError::ShaderCompile("uniform stride overflow".into()))? / align * align;
            if matches!(elem.as_ref(), GlslType::Struct(_) | GlslType::Array(..)) {
                for i in 0..*count {
                    let elem_name = format!("{prefix}[{i}]");
                    let elem_off = i.checked_mul(stride).and_then(|d| base_offset.checked_add(d))
                        .ok_or_else(|| GpuError::ShaderCompile("uniform offset overflow".into()))?;
                    reflect_uniform_members(
                        &elem_name,
                        elem,
                        elem_off,
                        block_index,
                        structs,
                        next_loc,
                        out,
                    )?;
                }
            } else if let Some(vt) = elem.to_var_type() {
                let loc = if block_index < 0 {
                    let l = *next_loc;
                    *next_loc += *count as i32;
                    l
                } else {
                    -1
                };
                let matrix_stride = if matches!(elem.as_ref(), GlslType::Mat(..)) { 16 } else { 0 };
                out.push(WebGlActiveUniform {
                    name: format!("{prefix}[0]"),
                    location: loc,
                    var_type: vt,
                    size: *count,
                    byte_offset: base_offset,
                    array_stride: stride,
                    matrix_stride,
                    block_index,
                    sampler_slot: None,
                });
            }
        }
        _ => {
            if let Some(vt) = ty.to_var_type() {
                let loc = if block_index < 0 {
                    let l = *next_loc;
                    *next_loc += 1;
                    l
                } else {
                    -1
                };
                let matrix_stride = if matches!(ty, GlslType::Mat(..)) { 16 } else { 0 };
                out.push(WebGlActiveUniform {
                    name: prefix.to_string(),
                    location: loc,
                    var_type: vt,
                    size: 1,
                    byte_offset: base_offset,
                    array_stride: 0,
                    matrix_stride,
                    block_index,
                    sampler_slot: None,
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_function_memory(
    unit: &GlslUnit,
    struct_map: &HashMap<String, usize>,
    structs: &[CheckedStruct],
    consts: &HashMap<String, i64>,
    limits: &ShaderCompileLimits,
) -> Result<(), GpuError> {
    let mut global_total = 0usize;
    for d in &unit.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if v.qualifiers.storage == GlslStorage::None {
                if let Ok(ty) = resolve_type_spec(&v.ty, struct_map, consts) {
                    let (sz, _) = std140_layout_checked(&ty, structs)?;
                    let sz = sz as usize;
                    if matches!(ty, GlslType::Array(..)) && sz > limits.max_local_array_bytes {
                        return Err(GpuError::ShaderCompile(format!(
                            "global array '{}' size {sz} exceeds limit {}", v.name, limits.max_local_array_bytes
                        )));
                    }
                    global_total = global_total.saturating_add(sz);
                    if global_total > limits.max_private_memory_bytes {
                        return Err(GpuError::ShaderCompile(format!(
                            "global private memory {global_total} exceeds limit {}", limits.max_private_memory_bytes
                        )));
                    }
                }
            }
        }
    }
    for d in &unit.decls {
        if let GlslDecl::Function(func) = d {
            if let Some(body) = &func.body {
                let mut total = global_total;
                check_stmts_mem(body, struct_map, structs, consts, limits, &mut total)?;
            }
        }
    }
    Ok(())
}

fn check_stmts_mem(
    stmts: &[GlslStmt],
    struct_map: &HashMap<String, usize>,
    structs: &[CheckedStruct],
    consts: &HashMap<String, i64>,
    limits: &ShaderCompileLimits,
    total: &mut usize,
) -> Result<(), GpuError> {
    for s in stmts {
        match s {
            GlslStmt::VarDecl(vars) => {
                for v in vars {
                    if let Ok(ty) = resolve_type_spec(&v.ty, struct_map, consts) {
                        let (sz, _) = std140_layout(&ty, structs);
                        let sz = sz as usize;
                        if matches!(ty, GlslType::Array(..)) && sz > limits.max_local_array_bytes {
                            return Err(GpuError::ShaderCompile(format!(
                                "local array '{}' size {sz} exceeds limit {}",
                                v.name, limits.max_local_array_bytes
                            )));
                        }
                        *total = total.saturating_add(sz);
                        if *total > limits.max_private_memory_bytes {
                            return Err(GpuError::ShaderCompile(format!(
                                "function private memory {total} exceeds limit {}",
                                limits.max_private_memory_bytes
                            )));
                        }
                    }
                }
            }
            GlslStmt::Block(b) => check_stmts_mem(b, struct_map, structs, consts, limits, total)?,
            GlslStmt::If { then_br, else_br, .. } => {
                check_stmts_mem(std::slice::from_ref(then_br.as_ref()), struct_map, structs, consts, limits, total)?;
                if let Some(eb) = else_br { check_stmts_mem(std::slice::from_ref(eb.as_ref()), struct_map, structs, consts, limits, total)?; }
            }
            GlslStmt::For { init, body, .. } => {
                if let Some(i) = init { check_stmts_mem(std::slice::from_ref(i.as_ref()), struct_map, structs, consts, limits, total)?; }
                check_stmts_mem(std::slice::from_ref(body.as_ref()), struct_map, structs, consts, limits, total)?;
            }
            GlslStmt::While { body, .. } | GlslStmt::DoWhile { body, .. } => {
                check_stmts_mem(std::slice::from_ref(body.as_ref()), struct_map, structs, consts, limits, total)?;
            }
            GlslStmt::Switch { cases, .. } => {
                for c in cases { check_stmts_mem(&c.stmts, struct_map, structs, consts, limits, total)?; }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn collect_unit_idents(unit: &GlslUnit) -> Vec<&str> {
    let mut out = Vec::new();
    visit_unit_exprs(unit, &mut |e| if let GlslExprKind::Ident(s) = &e.kind { out.push(s.as_str()) });
    out
}

/// Visits every expression in the functions of `unit`.
pub(crate) fn visit_unit_exprs<'a>(unit: &'a GlslUnit, visit: &mut dyn FnMut(&'a GlslExpr)) {
    let mut stmt_work: Vec<&GlslStmt> = Vec::new();
    let mut expr_work: Vec<&GlslExpr> = Vec::new();
    for d in &unit.decls {
        if let GlslDecl::Function(f) = d {
            if let Some(body) = &f.body {
                stmt_work.extend(body.iter());
            }
        }
    }
    while let Some(s) = stmt_work.pop() {
        match s {
            GlslStmt::Block(b) => stmt_work.extend(b.iter()),
            GlslStmt::VarDecl(vars) => {
                for v in vars {
                    if let Some(e) = &v.init { expr_work.push(e); }
                }
            }
            GlslStmt::Expr(e) | GlslStmt::Return(Some(e)) => expr_work.push(e),
            GlslStmt::If { cond, then_br, else_br } => {
                expr_work.push(cond);
                stmt_work.push(then_br);
                if let Some(eb) = else_br { stmt_work.push(eb); }
            }
            GlslStmt::For { init, cond, step, body } => {
                if let Some(i) = init { stmt_work.push(i); }
                if let Some(c) = cond { expr_work.push(c); }
                if let Some(st) = step { expr_work.push(st); }
                stmt_work.push(body);
            }
            GlslStmt::While { cond, body } | GlslStmt::DoWhile { body, cond } => {
                expr_work.push(cond);
                stmt_work.push(body);
            }
            GlslStmt::Switch { expr, cases } => {
                expr_work.push(expr);
                for c in cases { stmt_work.extend(c.stmts.iter()); }
            }
            _ => {}
        }
    }
    while let Some(expr) = expr_work.pop() {
        visit(expr);
        expr.push_values(&mut expr_work);
    }
}
