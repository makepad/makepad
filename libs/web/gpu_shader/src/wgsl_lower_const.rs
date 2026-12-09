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
use crate::wgsl_check::{resolve_wgsl_type, ConstVal, WgslType};
use crate::wgsl_const::{concretize, convert_to, CVal, ConstEval, ConstScope, Eval, Fault, MAX_CONST_LEAVES};
use crate::wgsl_lower::{WVar, WgslCtx};
use crate::wgsl_lower_expr::wgsl_to_ir_ty;

/// How deep module `const`s the evaluator cannot fold are lowered inline inside each other.
const MAX_INLINE_CONST_DEPTH: usize = 64;

/// The scalars a module's constants (or one function's) may hold together. Each value is
/// bounded by `MAX_CONST_LEAVES`; this bounds what many composite constants built from each
/// other hold before the IR limits apply.
const MAX_STORED_CONST_LEAVES: usize = 16 * MAX_CONST_LEAVES;

/// An override's specialised value as a constant of its type.
fn override_cval(v: ConstVal, ty: &WgslType) -> Option<CVal> {
    Some(match (ty, v) {
        (WgslType::Scalar(IrScalar::Bool), v) => CVal::Bool(v.as_i64() != 0),
        (WgslType::Scalar(IrScalar::I32), v) => CVal::I32(v.as_i64() as i32),
        (WgslType::Scalar(IrScalar::U32), v) => CVal::U32(v.as_i64() as u32),
        (WgslType::Scalar(IrScalar::F32), ConstVal::Float(f)) => CVal::F32(f as f32),
        (WgslType::Scalar(IrScalar::F32), v) => CVal::F32(v.as_f64() as f32),
        _ => return None,
    })
}

/// The value of a `const` declaration: its initializer converted to its declared type.
fn decl_value(eval: &ConstEval<'_>, scope: &dyn ConstScope, ty: Option<&WgslTypeExpr>, init: &WgslExpr) -> Eval<CVal> {
    let v = eval.eval(init)?;
    match ty {
        Some(te) => convert_to(&v, &scope.resolve(te).ok_or(Fault::NotConst)?),
        None => Ok(v),
    }
}

/// The module-level names a const-expression reads: the folded module `const`s and the
/// overrides' values (`vals`).
pub(crate) struct ModuleScope<'a> {
    pub(crate) ast: &'a WgslAst,
    pub(crate) aliases: &'a HashMap<String, WgslType>,
    pub(crate) struct_map: &'a HashMap<String, usize>,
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
    fn user_fn(&self, name: &str) -> bool {
        self.ast.functions.iter().any(|f| f.name == name)
    }
    fn is_override(&self, name: &str) -> bool {
        self.ast.overrides.iter().any(|o| o.name == name)
    }
}

impl ModuleScope<'_> {
    /// The overrides' values and the module `const`s the evaluator folds, by name
    /// (declarations come in any order). A const-expression error fails the module.
    pub(crate) fn module_const_values(&self) -> Result<HashMap<String, CVal>, GpuError> {
        let mut vals: HashMap<String, CVal> = HashMap::new();
        for ov in &self.ast.overrides {
            if let Some(v) = self.consts.get(&ov.name).and_then(|(v, ty)| override_cval(*v, ty)) {
                vals.insert(ov.name.clone(), v);
            }
        }
        let mut stored = 0usize;
        loop {
            let mut found = Vec::new();
            for c in self.ast.consts.iter().filter(|c| !vals.contains_key(&c.name)) {
                let scope = ModuleScope { vals: &vals, ..*self };
                let eval = ConstEval::new(&scope);
                match decl_value(&eval, &scope, c.ty.as_ref(), &c.init) {
                    Ok(v) => found.push((c.name.clone(), v)),
                    Err(Fault::Error(msg)) if !eval.override_seen.get() => {
                        return Err(GpuError::ShaderCompile(format!("WGSL const '{}': {msg}", c.name)));
                    }
                    Err(_) => {}
                }
            }
            if found.is_empty() {
                return Ok(vals);
            }
            for (name, v) in found {
                stored += v.leaves();
                if stored > MAX_STORED_CONST_LEAVES {
                    return Err(GpuError::ShaderCompile(format!(
                        "WGSL module constants hold more than {MAX_STORED_CONST_LEAVES} scalars"
                    )));
                }
                vals.insert(name, v);
            }
        }
    }

    /// A `@workgroup_size` dimension: a positive integer const- or override-expression. The
    /// error carries whether an override took part (then it is a pipeline-creation error).
    pub(crate) fn workgroup_dim(&self, e: &WgslExpr) -> Result<u32, (String, bool)> {
        let eval = ConstEval::new(self);
        let msg = match eval.eval(e) {
            Ok(CVal::AInt(x)) if (1..=i64::from(u32::MAX)).contains(&x) => return Ok(x as u32),
            Ok(CVal::I32(x)) if x >= 1 => return Ok(x as u32),
            Ok(CVal::U32(x)) if x >= 1 => return Ok(x),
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
            (v, eval.override_seen.get())
        };
        match v {
            Ok(v) => self.const_expr(&v),
            Err(Fault::NotConst) => Ok(None),
            Err(Fault::Error(msg)) => self.const_error(msg, override_seen).map(|()| None),
        }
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
                let ty = wgsl_to_ir_ty(self.m, &wt, &self.env.struct_tys, self.env.allow_f16);
                self.coerce(v, ty)
            }
            None => v,
        }))
    }

    /// `v` as an IR literal (see `const_ir`). The scalars folded composites expand to count
    /// towards the module's IR expression limit before they are built.
    pub(super) fn const_expr(&mut self, v: &CVal) -> Result<Option<ExprId>, GpuError> {
        if matches!(v, CVal::Vec(_) | CVal::Mat(_) | CVal::Array(_)) {
            let n = self.env.folded_exprs.get().saturating_add(v.leaves());
            if n > self.env.max_ir_exprs {
                return Err(GpuError::ShaderCompile(format!(
                    "WGSL constants expand to more than {} IR expressions",
                    self.env.max_ir_exprs
                )));
            }
            self.env.folded_exprs.set(n);
        }
        Ok(self.const_ir(v))
    }

    /// `v` as an IR literal: an abstract scalar stays abstract (its use site concretises it);
    /// composites take their concrete types. `None` for a value IR cannot hold (a struct).
    fn const_ir(&mut self, v: &CVal) -> Option<ExprId> {
        let lit = |f: &mut IrFunction, l: IrLit, ty: TyId| f.expr(ExprKind::Lit(l), ty);
        Some(match *v {
            CVal::Bool(b) => lit(self.f, IrLit::Bool(b), TY_BOOL),
            CVal::AInt(x) => lit(self.f, IrLit::AbstractInt(x), TY_AINT),
            CVal::AFloat(x) => lit(self.f, IrLit::AbstractFloat(x), TY_AFLOAT),
            CVal::I32(x) => lit(self.f, IrLit::I32(x), TY_I32),
            CVal::U32(x) => lit(self.f, IrLit::U32(x), TY_U32),
            CVal::F32(x) => lit(self.f, IrLit::F32(x), TY_F32),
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
            CVal::Struct(_) => return None,
        })
    }

    /// `array(e0, e1, ..)`: the element type is the common type of all the arguments: a
    /// concrete one when any is concrete, else AbstractFloat over AbstractInt, concretised.
    pub(super) fn lower_inferred_array(&mut self, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(self.lower_expr(a)?);
        }
        let Some(&first) = vals.first() else {
            return Err(GpuError::ShaderCompile("WGSL array() needs at least one element".into()));
        };
        let tys: Vec<TyId> = vals.iter().map(|&v| self.f.ty_of(v)).collect();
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
