#![forbid(unsafe_code)]

//! Const-expression folding for `WgslCtx`: module and function-scope `const` values, and
//! const-expressions, evaluated by `wgsl_const` and emitted as IR literals.
//!
//! An evaluation error is a shader-creation error. One that involves an override is a
//! pipeline-creation error instead: the module compile (`createShaderModule`) leaves it to the
//! runtime lowering, and the pipeline compile, which specialises the overrides, reports it.

use std::collections::HashMap;

use makepad_shader::shader_ir::*;
use makepad_web_types::GpuError;

use crate::wgsl_ast::*;
use crate::wgsl_check::{resolve_wgsl_type, CheckedWgslStruct, ConstVal, WgslType};
use crate::wgsl_const::{concretize, convert_to, float_of, CVal, ConstEval, ConstScope, Eval, Fault, Sk, MAX_CONST_LEAVES};
use crate::wgsl_const_fns::builtin;
use crate::wgsl_lower::{WVar, WgslCtx};
use crate::wgsl_lower_expr::wgsl_to_ir_ty;

/// How deep module `const`s the evaluator cannot fold are lowered inline inside each other.
const MAX_INLINE_CONST_DEPTH: usize = 64;

/// The scalars a module's constants (or one function's) may hold together. Each value is
/// bounded by `MAX_CONST_LEAVES`; this bounds what many composite constants built from each
/// other hold before the IR limits apply.
pub(crate) const MAX_STORED_CONST_LEAVES: usize = 16 * MAX_CONST_LEAVES;

/// An override's specialised value as a constant of its type.
pub(crate) fn override_cval(v: ConstVal, ty: &WgslType) -> Option<CVal> {
    Some(match (ty, v) {
        (WgslType::Scalar(IrScalar::Bool), v) => CVal::Bool(v.as_i64() != 0),
        (WgslType::Scalar(IrScalar::I32), v) => CVal::I32(v.as_i64() as i32),
        (WgslType::Scalar(IrScalar::U32), v) => CVal::U32(v.as_i64() as u32),
        (WgslType::Scalar(IrScalar::F32), ConstVal::Float(f)) => CVal::F32(f as f32),
        (WgslType::Scalar(IrScalar::F32), v) => CVal::F32(v.as_f64() as f32),
        (WgslType::Scalar(IrScalar::F16), v) => return float_of(Sk::F16, v.as_f64()).ok(),
        _ => return None,
    })
}

/// The value of a `const` declaration: its initializer converted to its declared type.
pub(crate) fn decl_value(eval: &ConstEval<'_>, scope: &dyn ConstScope, ty: Option<&WgslTypeExpr>, init: &WgslExpr) -> Eval<CVal> {
    let v = eval.eval(init)?;
    match ty {
        Some(te) => {
            let target = scope.resolve(te).ok_or(Fault::NotConst)?;
            match convert_to(&v, &target) {
                Err(Fault::NotConst) if !v.is_abstract() && matches!(target, WgslType::Scalar(_) | WgslType::Vec(..)) => {
                    Err(Fault::Error(format!("initializer does not match {target:?}")))
                }
                result => result,
            }
        }
        None => Ok(v),
    }
}

/// The module-level names a const-expression reads: the folded module `const`s and the
/// overrides' values (`vals`).
pub(crate) struct ModuleScope<'a> {
    pub(crate) ast: &'a WgslAst,
    pub(crate) aliases: &'a HashMap<String, WgslType>,
    pub(crate) struct_map: &'a HashMap<String, usize>,
    pub(crate) structs: &'a [CheckedWgslStruct],
    pub(crate) consts: &'a HashMap<String, (ConstVal, WgslType)>,
    pub(crate) vals: &'a HashMap<String, CVal>,
}

impl ConstScope for ModuleScope<'_> {
    fn ident(&self, name: &str) -> Option<&CVal> {
        self.vals.get(name)
    }
    fn resolve(&self, ty: &WgslTypeExpr) -> Option<WgslType> {
        resolve_wgsl_type(ty, self.aliases, self.struct_map, self.consts).ok()
    }
    fn structure(&self, index: usize) -> Option<&CheckedWgslStruct> {
        self.structs.get(index)
    }
    fn user_fn(&self, name: &str) -> bool {
        self.ast.functions.iter().any(|f| f.name == name)
    }
    fn is_override(&self, name: &str) -> bool {
        self.ast.overrides.iter().any(|o| o.name == name)
    }
}

impl ModuleScope<'_> {
    /// The value of module constant `c`, when the evaluator folds it. An error in it fails the
    /// module.
    pub(crate) fn const_value(&self, c: &WgslConstDecl) -> Result<Option<CVal>, GpuError> {
        match decl_value(&ConstEval::new(self), self, c.ty.as_ref(), &c.init) {
            Ok(v) => Ok(Some(v)),
            Err(Fault::Error(msg)) => Err(GpuError::ShaderCompile(format!("WGSL const '{}': {msg}", c.name))),
            Err(Fault::NotConst) => Ok(None),
        }
    }

    /// An override initializer's evaluation error: one another override takes part in fails
    /// only a pipeline whose entry point reads the override (`Ok(Some)`); else the module.
    pub(crate) fn override_init_error(&self, ov: &WgslOverrideDecl) -> Result<Option<String>, GpuError> {
        let Some(init) = &ov.init else { return Ok(None) };
        let eval = ConstEval::new(self);
        let mismatch = || GpuError::ShaderCompile(format!("WGSL override '{}' needs a matching scalar initializer", ov.name));
        let value = match eval.eval(init) {
            Ok(CVal::Vec(_) | CVal::Mat(_) | CVal::Array(_) | CVal::Struct(..) | CVal::Result(_)) => return Err(mismatch()),
            Ok(v) => match &ov.ty {
                Some(ty) => {
                    let ty = self.resolve(ty).ok_or_else(mismatch)?;
                    convert_to(&v, &ty)
                }
                None => concretize(&v),
            },
            Err(Fault::NotConst) => {
                // Zero-value constructors are normally left for runtime lowering.
                match &init.kind {
                    WgslExprKind::TypeCall { .. } => return Err(mismatch()),
                    WgslExprKind::Call { callee, .. } if self.struct_map.contains_key(callee)
                        || predeclared_alias(callee).is_some() => return Err(mismatch()),
                    WgslExprKind::Ident(n) if !self.consts.contains_key(n) => return Err(mismatch()),
                    _ => return Ok(None),
                }
            }
            Err(e) => Err(e),
        };
        match value {
            Err(Fault::NotConst) => Err(mismatch()),
            Err(Fault::Error(msg)) if eval.override_seen.get() => Ok(Some(format!("WGSL override '{}': {msg}", ov.name))),
            Err(Fault::Error(msg)) => Err(GpuError::ShaderCompile(format!("WGSL override '{}': {msg}", ov.name))),
            _ => Ok(None),
        }
    }

    /// A `@workgroup_size` dimension: a positive integer const- or override-expression. The
    /// error carries whether an override took part (then it is a pipeline-creation error).
    pub(crate) fn workgroup_dim(&self, e: &WgslExpr) -> Result<(u32, Sk), (String, bool)> {
        let eval = ConstEval::new(self);
        let msg = match eval.eval(e) {
            Ok(CVal::AInt(x)) if (1..=i64::from(u32::MAX)).contains(&x) => return Ok((x as u32, Sk::AInt)),
            Ok(CVal::I32(x)) if x >= 1 => return Ok((x as u32, Sk::I32)),
            Ok(CVal::U32(x)) if x >= 1 => return Ok((x, Sk::U32)),
            Ok(CVal::AInt(x)) => format!("@workgroup_size dimension {x} is not a positive u32"),
            Ok(CVal::I32(x)) => format!("@workgroup_size dimension {x} is not positive"),
            Ok(CVal::U32(_)) => "@workgroup_size dimension 0 is not positive".to_string(),
            Ok(_) => "@workgroup_size dimension is not an integer".to_string(),
            Err(Fault::Error(m)) => m,
            Err(Fault::NotConst) => "@workgroup_size dimension is not a const- or override-expression".to_string(),
        };
        Err((format!("WGSL {msg}"), eval.override_seen.get()))
    }
}

fn fails(name: &str, args: &[CVal]) -> bool {
    matches!(builtin(name, args), Err(Fault::Error(_)))
}

impl ConstScope for WgslCtx<'_, '_> {
    fn ident(&self, name: &str) -> Option<&CVal> {
        match self.lookup_var(name) {
            Some(WVar::Const(i)) => self.const_vals.get(i as usize),
            Some(_) => None,
            None => self.env.checked.const_values.get(name),
        }
    }
    fn resolve(&self, ty: &WgslTypeExpr) -> Option<WgslType> {
        let c = self.env.checked;
        resolve_wgsl_type(ty, &c.aliases, &c.struct_map, &c.consts).ok()
    }
    fn structure(&self, index: usize) -> Option<&CheckedWgslStruct> {
        self.env.checked.structs.get(index)
    }
    fn user_fn(&self, name: &str) -> bool {
        self.env.fn_map.contains_key(name)
    }
    fn is_override(&self, name: &str) -> bool {
        self.lookup_var(name).is_none() && self.env.checked.ast.overrides.iter().any(|o| o.name == name)
    }
}

impl WgslCtx<'_, '_> {
    /// An evaluation error: a shader-creation error, or with an override involved a
    /// pipeline-creation error (`Ok` in a module compile: the expression lowers as runtime code).
    fn const_error(&self, msg: String, override_seen: bool) -> Result<(), GpuError> {
        match (override_seen, self.env.pipeline) {
            (false, _) => Err(GpuError::ShaderCompile(format!("WGSL const-expression: {msg}"))),
            (true, true) => Err(GpuError::Validation(format!("WGSL override-expression: {msg}"))),
            (true, false) => Ok(()),
        }
    }

    /// `expr` folded to a literal when it is a const-expression (an abstract value must not
    /// reach a backend, and keeps its full precision).
    pub(super) fn try_fold(&mut self, expr: &WgslExpr) -> Result<Option<ExprId>, GpuError> {
        if !matches!(
            expr.kind,
            WgslExprKind::Unary(..)
                | WgslExprKind::Binary(..)
                | WgslExprKind::Call { .. }
                | WgslExprKind::TypeCall { .. }
                | WgslExprKind::Bitcast { .. }
                | WgslExprKind::Index(..)
                | WgslExprKind::Field(..)
        ) {
            return Ok(None);
        }
        let (v, override_seen) = {
            let eval = ConstEval::new(&*self);
            let v = eval.eval(expr);
            // Beside an override a number is concrete.
            let v = if eval.override_seen.get() { v.and_then(|v| concretize(&v)) } else { v };
            (v, eval.override_seen.get())
        };
        match v {
            Ok(v) => self.const_expr(&v),
            Err(Fault::NotConst) => Ok(None),
            Err(Fault::Error(msg)) => self.const_error(msg, override_seen).map(|()| None),
        }
    }

    /// Fails on a constant right operand `rhs` that no left operand of type `lhs` goes with.
    pub(super) fn check_right(&self, op: BinOp, lhs: TyId, rhs: &WgslExpr) -> Result<(), GpuError> {
        let msg = match (op, self.m.get(lhs)) {
            (BinOp::Div | BinOp::Rem, IrTy::Scalar(IrScalar::I32 | IrScalar::U32) | IrTy::Vec(_, IrScalar::I32 | IrScalar::U32)) => {
                "integer division by zero"
            }
            (BinOp::Shl | BinOp::Shr, _) => "a shift by 32 bits or more",
            _ => return Ok(()),
        };
        let eval = ConstEval::new(self);
        let Ok(v) = eval.eval(rhs) else { return Ok(()) };
        let bad = v.components().iter().filter_map(CVal::as_i128).any(|n| match op {
            BinOp::Div | BinOp::Rem => n == 0,
            _ => n >= 32,
        });
        if bad { self.const_error(msg.into(), eval.override_seen.get()) } else { Ok(()) }
    }

    /// Fails on constant arguments of `name`, on values of type `ty`, that are wrong whatever
    /// its other arguments are.
    pub(super) fn check_limits(&self, name: &str, args: &[WgslExpr], ty: TyId) -> Result<(), GpuError> {
        let eval = ConstEval::new(self);
        let value = |i: usize| eval.eval(&args[i]).ok();
        let bad = match name {
            "extractBits" | "insertBits" => {
                let bits = |i: usize| value(args.len() - i).and_then(|v| v.as_i128());
                bits(1).zip(bits(2)).is_some_and(|(count, offset)| offset + count > 32)
            }
            "ldexp" => {
                // The exponent bias of the type, plus one.
                let max = if self.m.scalar_of(ty) == Some(IrScalar::F16) { 16 } else { 128 };
                value(1).is_some_and(|v| v.components().iter().filter_map(CVal::as_i128).any(|n| n > max))
            }
            // The limits alone fail the evaluation, whatever the value between them.
            "clamp" => value(1).zip(value(2)).is_some_and(|(low, high)| fails(name, &[low.clone(), low, high])),
            "smoothstep" => value(0).zip(value(1)).is_some_and(|(low, high)| fails(name, &[low.clone(), high, low])),
            _ => false,
        };
        if bad { self.const_error(format!("{name} with these arguments"), eval.override_seen.get()) } else { Ok(()) }
    }

    /// Fails a pipeline whose constants put index `idx` outside of `len` elements.
    pub(super) fn check_index(&self, idx: &WgslExpr, len: Option<u32>) -> Result<(), GpuError> {
        if !self.env.pipeline { return Ok(()); }
        let Some(i) = ConstEval::new(self).eval(idx).ok().and_then(|v| v.as_i128()) else { return Ok(()) };
        if i >= 0 && len.is_none_or(|n| i < i128::from(n)) { return Ok(()); }
        Err(GpuError::Validation(format!("WGSL override-expression: index {i} is out of bounds")))
    }

    /// Registers function-scope `const name: ty = init` when its value folds.
    pub(super) fn try_const_decl(&mut self, name: &str, ty: Option<&WgslTypeExpr>, init: &WgslExpr) -> Result<bool, GpuError> {
        let (v, override_seen) = {
            let eval = ConstEval::new(&*self);
            (decl_value(&eval, &*self, ty, init), eval.override_seen.get())
        };
        let v = match v {
            Ok(v) => v,
            Err(Fault::NotConst) => return Ok(false),
            Err(Fault::Error(msg)) => return self.const_error(format!("const '{name}': {msg}"), override_seen).map(|()| false),
        };
        self.const_leaves += v.leaves();
        if self.const_leaves > MAX_STORED_CONST_LEAVES {
            return Err(GpuError::ShaderCompile(format!(
                "WGSL function constants hold more than {MAX_STORED_CONST_LEAVES} scalars"
            )));
        }
        let i = self.const_vals.len() as u32;
        self.const_vals.push(v);
        self.scopes.last_mut().unwrap().insert(name.to_string(), WVar::Const(i));
        Ok(true)
    }

    /// A module `const` as an expression: its folded value, else its initializer lowered in
    /// place, in module scope (a function's names do not reach it).
    pub(super) fn module_const_expr(&mut self, name: &str) -> Result<Option<ExprId>, GpuError> {
        if let Some(v) = self.env.checked.const_values.get(name) {
            if let Some(e) = self.const_expr(v)? {
                return Ok(Some(e));
            }
        }
        let checked = self.env.checked;
        let Some(decl) = checked.ast.consts.iter().find(|c| c.name == name) else { return Ok(None) };
        if self.inline_consts.iter().any(|n| n == name) {
            return Err(GpuError::ShaderCompile(format!("WGSL const '{name}' is defined in terms of itself")));
        }
        if self.inline_consts.len() >= MAX_INLINE_CONST_DEPTH {
            return Err(GpuError::ShaderCompile(format!(
                "WGSL const '{name}' nests more than {MAX_INLINE_CONST_DEPTH} constants deep"
            )));
        }
        self.inline_consts.push(name.to_string());
        let scopes = std::mem::replace(&mut self.scopes, vec![HashMap::new()]);
        let v = self.lower_expr(&decl.init);
        self.scopes = scopes;
        self.inline_consts.pop();
        let v = v?;
        Ok(Some(match &decl.ty {
            Some(te) => {
                let wt = resolve_wgsl_type(te, &checked.aliases, &checked.struct_map, &checked.consts)?;
                let ty = wgsl_to_ir_ty(self.m, &wt, self.env.struct_tys, self.env.allow_f16);
                self.coerce(v, ty)
            }
            None => v,
        }))
    }

    /// `v` as an IR literal (see `const_ir`). The scalars folded composites expand to count
    /// towards the module's IR expression limit before they are built.
    pub(super) fn const_expr(&mut self, v: &CVal) -> Result<Option<ExprId>, GpuError> {
        if matches!(v, CVal::Vec(_) | CVal::Mat(_) | CVal::Array(_) | CVal::Struct(..)) {
            let n = self.env.folded_exprs.get().saturating_add(v.leaves());
            if n > self.env.max_ir_exprs {
                return Err(GpuError::ShaderCompile(format!(
                    "WGSL constants expand to more than {} IR expressions",
                    self.env.max_ir_exprs
                )));
            }
            self.env.folded_exprs.set(n);
            if v.is_abstract() {
                // `coerce` converts the value itself to the type of its destination.
                let e = match concretize(v) {
                    Ok(v) => self.const_ir(&v),
                    Err(_) => self.unfit_ir(v),
                };
                if let Some(e) = e { self.abstracts.insert(e, v.clone()); }
                return Ok(e);
            }
        }
        Ok(self.const_ir(v))
    }

    /// The stand-in for an abstract composite too large for its default type.
    fn unfit_ir(&mut self, v: &CVal) -> Option<ExprId> {
        let mut leaf = v;
        let mut of = Vec::new();
        while let CVal::Vec(parts) | CVal::Mat(parts) | CVal::Array(parts) = leaf {
            of.push((leaf, parts.len()));
            leaf = parts.first()?;
        }
        let scalar = if matches!(leaf, CVal::AInt(_)) { IrScalar::I32 } else { IrScalar::F32 };
        let mut ty = scalar.ty_id();
        for (v, n) in of.into_iter().rev() {
            ty = match v {
                CVal::Vec(_) => self.m.vec_ty(n as u8, scalar),
                CVal::Mat(_) => self.m.ty(IrTy::Mat(n as u8, self.m.lanes(ty) as u8)),
                _ => self.m.ty(IrTy::Array(ty, n as u32)),
            };
        }
        Some(self.f.expr(ExprKind::Construct(Vec::new()), ty))
    }

    /// `v` as an IR literal: an abstract scalar stays abstract (its use site concretises it);
    /// composites take their concrete types. `None` for a value IR cannot hold (a builtin's struct).
    pub(super) fn const_ir(&mut self, v: &CVal) -> Option<ExprId> {
        let lit = |f: &mut IrFunction, l: IrLit, ty: TyId| f.expr(ExprKind::Lit(l), ty);
        Some(match *v {
            CVal::Bool(b) => lit(self.f, IrLit::Bool(b), TY_BOOL),
            CVal::AInt(x) => lit(self.f, IrLit::AbstractInt(x), TY_AINT),
            CVal::AFloat(x) => lit(self.f, IrLit::AbstractFloat(x), TY_AFLOAT),
            CVal::I32(x) => lit(self.f, IrLit::I32(x), TY_I32),
            CVal::U32(x) => lit(self.f, IrLit::U32(x), TY_U32),
            CVal::F16(x) if self.env.allow_f16 => lit(self.f, IrLit::F16(x), TY_F16),
            CVal::F32(x) | CVal::F16(x) => lit(self.f, IrLit::F32(x), TY_F32),
            CVal::Vec(_) | CVal::Mat(_) | CVal::Array(_) => {
                let c = concretize(v).ok()?;
                let (CVal::Vec(parts) | CVal::Mat(parts) | CVal::Array(parts)) = &c else { return None };
                let parts: Vec<ExprId> = parts.iter().map(|p| self.const_ir(p)).collect::<Option<_>>()?;
                let first = self.f.ty_of(*parts.first()?);
                let ty = match c {
                    CVal::Vec(_) => self.m.vec_ty(parts.len() as u8, self.m.scalar_of(first)?),
                    CVal::Mat(_) => {
                        let rows = self.m.lanes(first) as u8;
                        self.m.ty(IrTy::Mat(parts.len() as u8, rows))
                    }
                    _ => self.m.ty(IrTy::Array(first, parts.len() as u32)),
                };
                self.f.expr(ExprKind::Construct(parts), ty)
            }
            CVal::Struct(i, ref fields) => {
                let parts = fields.iter().map(|v| self.const_ir(v)).collect::<Option<_>>()?;
                let ty = self.env.struct_tys[i];
                let parts = self.env.ir_struct_args(self.m, self.f, ty, parts);
                self.f.expr(ExprKind::Construct(parts), ty)
            }
            CVal::Result(_) => return None,
        })
    }

    /// `array(e0, e1, ..)`: the element type is the common type of all the arguments: a
    /// concrete one when any is concrete, else AbstractFloat over AbstractInt, concretised.
    pub(super) fn lower_inferred_array(&mut self, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        let vals = self.lower_operands(args, false)?;
        let Some(&first) = vals.first() else {
            return Err(GpuError::ShaderCompile("WGSL array() needs at least one element".into()));
        };
        // An abstract vector or matrix has its default type only until it meets a concrete one.
        let concrete = vals.iter().find(|v| !self.abstracts.contains_key(v)).map(|&v| self.f.ty_of(v));
        let tys: Vec<TyId> = match concrete.filter(|&ty| !self.m.is_abstract(ty)) {
            Some(ty) => vec![ty],
            None => vals.iter().map(|&v| self.f.ty_of(v)).collect(),
        };
        let rank = |t: TyId| match t {
            TY_AINT => 0,
            TY_AFLOAT => 1,
            _ => 2,
        };
        let best = tys.iter().copied().max_by_key(|&t| rank(t)).unwrap_or(self.f.ty_of(first));
        let mut et = best;
        for &t in &tys {
            et = self.common_type(et, t);
        }
        let et = self.concretize_ty(et);
        let vals: Vec<ExprId> = vals.into_iter().map(|v| self.coerce(v, et)).collect();
        let ty = self.m.ty(IrTy::Array(et, vals.len() as u32));
        Ok(self.f.expr(ExprKind::Construct(vals), ty))
    }
}
