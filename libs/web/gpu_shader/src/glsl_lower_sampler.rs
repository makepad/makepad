#![forbid(unsafe_code)]

//! GLSL samplers are bindings fixed at compile time: every sampler expression resolves to one
//! texture global and sampler slot. A sampler array element resolves through a constant index
//! (bounds-checked); a constant-bound `for` loop whose body indexes a sampler array with its
//! loop index is unrolled so each copy sees the index as a constant; a helper function taking
//! `sampler*` parameters (or sampler array parameters) is lowered once per distinct set of
//! samplers its call sites pass, choosing the overload whose sampler kinds and value types
//! match the call. Unrolling and specialization charge the program's IR function, expression
//! and compile-time budget as they expand, and a helper that reaches itself is rejected.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::Instant;

use makepad_shader::shader_ir::*;
use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_check::{eval_const_i64, resolve_base_type, resolve_type_spec, GlslSamplerKind, GlslType};
use crate::glsl_lower::{glsl_to_ir_ty, LowerCtx, VarRef};
use crate::{shader_ident_id, ShaderCompileLimits};

/// A concrete sampler: texture global, sampler slot, kind and texture type.
pub(crate) type SamplerRef = (GlobalId, u32, GlslSamplerKind, TyId);

/// How a parameter of a sampler helper binds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamBind {
    Value,
    Sampler(GlslSamplerKind),
    SamplerArray(GlslSamplerKind),
}

/// A helper function with sampler parameters, lowered per call site's samplers.
pub(crate) struct SamplerFn<'f> {
    pub(crate) func: &'f GlslFunction,
    /// Positions of its sampler (and sampler array) parameters.
    pub(crate) sampler_params: Vec<usize>,
    binds: Vec<ParamBind>,
}

impl<'f> SamplerFn<'f> {
    pub(crate) fn of(func: &'f GlslFunction) -> Option<Self> {
        let binds: Vec<ParamBind> = func
            .params
            .iter()
            .map(|p| match resolve_base_type(&p.ty.base, &HashMap::new()) {
                Ok(GlslType::Sampler(k)) if p.ty.array_len.is_some() || p.ty.unsized_array => ParamBind::SamplerArray(k),
                Ok(GlslType::Sampler(k)) => ParamBind::Sampler(k),
                _ => ParamBind::Value,
            })
            .collect();
        let sampler_params: Vec<usize> = (0..binds.len()).filter(|&i| binds[i] != ParamBind::Value).collect();
        (!sampler_params.is_empty()).then_some(Self { func, sampler_params, binds })
    }
}

/// The IR budget of one program's lowering: functions, expressions and wall-clock time are
/// charged while loops unroll and helpers specialize, so a shader that would expand past the
/// limits fails before expanding. Also the sampler helpers being specialized (outermost
/// first), to reject recursion.
pub(crate) struct LowerBudget {
    limits: ShaderCompileLimits,
    started: Instant,
    /// Expressions of the functions lowered so far and of the functions whose lowering an
    /// unfinished specialization interrupted.
    exprs: Cell<usize>,
    active: RefCell<Vec<usize>>,
}

impl LowerBudget {
    pub(crate) fn new(limits: &ShaderCompileLimits, started: Instant) -> Self {
        Self { limits: *limits, started, exprs: Cell::new(0), active: RefCell::default() }
    }

    /// No limits: for lowering that neither unrolls nor specializes (private initializers).
    pub(crate) fn unbounded() -> Self {
        let limits = ShaderCompileLimits {
            max_ir_functions: usize::MAX,
            max_ir_exprs: usize::MAX,
            max_compile_ms: u64::MAX,
            ..ShaderCompileLimits::DEFAULT
        };
        Self::new(&limits, Instant::now())
    }

    /// Adds the expressions of a finished function.
    pub(crate) fn commit(&self, exprs: usize) {
        self.exprs.set(self.exprs.get().saturating_add(exprs));
    }

    fn uncommit(&self, exprs: usize) {
        self.exprs.set(self.exprs.get().saturating_sub(exprs));
    }

    fn check_deadline(&self) -> Result<(), GpuError> {
        if self.started.elapsed().as_millis() as u64 > self.limits.max_compile_ms {
            return Err(err(format!("shader compile exceeded wall-clock cap ({} ms)", self.limits.max_compile_ms)));
        }
        Ok(())
    }
}

/// Specializations made while lowering one stage: `(sampler function, texture globals)`.
pub(crate) type SpecCache = RefCell<HashMap<(usize, Vec<GlobalId>), FuncId>>;

/// Guard against constant loops that never end; real unrolls are bounded by the IR budget
/// (`LowerBudget`) charged per unrolled copy.
const MAX_UNROLL_ITERATIONS: usize = 65_536;

fn err(msg: String) -> GpuError {
    GpuError::ShaderCompile(msg)
}

/// Whether `pred` holds for `e` or any expression nested in it.
fn any_expr(e: &GlslExpr, pred: &mut dyn FnMut(&GlslExpr) -> bool) -> bool {
    if pred(e) {
        return true;
    }
    match &e.kind {
        GlslExprKind::Unary(_, a) | GlslExprKind::Field(a, _) => any_expr(a, pred),
        GlslExprKind::Binary(_, a, b)
        | GlslExprKind::Assign(_, a, b)
        | GlslExprKind::Comma(a, b)
        | GlslExprKind::Index(a, b) => any_expr(a, pred) || any_expr(b, pred),
        GlslExprKind::Ternary(a, b, c) => any_expr(a, pred) || any_expr(b, pred) || any_expr(c, pred),
        GlslExprKind::Call { args, .. } => args.iter().any(|a| any_expr(a, pred)),
        GlslExprKind::ArrayCtor { len, args, .. } => {
            len.as_deref().is_some_and(|l| any_expr(l, pred)) || args.iter().any(|a| any_expr(a, pred))
        }
        GlslExprKind::MethodCall { receiver, args, .. } => {
            any_expr(receiver, pred) || args.iter().any(|a| any_expr(a, pred))
        }
        _ => false,
    }
}

/// Whether `pred` holds for any expression of `s`.
fn any_expr_in(s: &GlslStmt, pred: &mut dyn FnMut(&GlslExpr) -> bool) -> bool {
    match s {
        GlslStmt::Block(list) => list.iter().any(|s| any_expr_in(s, pred)),
        GlslStmt::VarDecl(vars) => vars.iter().any(|v| v.init.as_ref().is_some_and(|e| any_expr(e, pred))),
        GlslStmt::Expr(e) | GlslStmt::Return(Some(e)) => any_expr(e, pred),
        GlslStmt::If { cond, then_br, else_br } => {
            any_expr(cond, pred) || any_expr_in(then_br, pred) || else_br.as_deref().is_some_and(|s| any_expr_in(s, pred))
        }
        GlslStmt::For { init, cond, step, body } => {
            init.as_deref().is_some_and(|s| any_expr_in(s, pred))
                || cond.as_ref().is_some_and(|e| any_expr(e, pred))
                || step.as_ref().is_some_and(|e| any_expr(e, pred))
                || any_expr_in(body, pred)
        }
        GlslStmt::While { cond, body } | GlslStmt::DoWhile { body, cond } => {
            any_expr(cond, pred) || any_expr_in(body, pred)
        }
        GlslStmt::Switch { expr, cases } => {
            any_expr(expr, pred)
                || cases.iter().any(|c| {
                    c.label.as_ref().is_some_and(|e| any_expr(e, pred)) || c.stmts.iter().any(|s| any_expr_in(s, pred))
                })
        }
        _ => false,
    }
}

fn is_ident(e: &GlslExpr, name: &str) -> bool {
    matches!(&e.kind, GlslExprKind::Ident(n) if n == name)
}

/// Whether `s` leaves an iteration of the loop it is the body of early (a `break` or
/// `continue` of that loop) or declares a variable named `name`.
fn jumps_or_shadows(s: &GlslStmt, name: &str, in_loop: bool, in_switch: bool) -> bool {
    let rec = |s: &GlslStmt, l, sw| jumps_or_shadows(s, name, l, sw);
    match s {
        GlslStmt::Break => !in_loop && !in_switch,
        GlslStmt::Continue => !in_loop,
        GlslStmt::Block(list) => list.iter().any(|s| rec(s, in_loop, in_switch)),
        GlslStmt::VarDecl(vars) => vars.iter().any(|v| v.name == name),
        GlslStmt::If { then_br, else_br, .. } => {
            rec(then_br, in_loop, in_switch) || else_br.as_deref().is_some_and(|s| rec(s, in_loop, in_switch))
        }
        GlslStmt::For { init, body, .. } => {
            init.as_deref().is_some_and(|s| rec(s, in_loop, in_switch)) || rec(body, true, in_switch)
        }
        GlslStmt::While { body, .. } | GlslStmt::DoWhile { body, .. } => rec(body, true, in_switch),
        GlslStmt::Switch { cases, .. } => cases.iter().any(|c| c.stmts.iter().any(|s| rec(s, in_loop, true))),
        _ => false,
    }
}

/// Whether `e` writes the variable `name`.
fn writes(e: &GlslExpr, name: &str) -> bool {
    use GlslUnaryOp::*;
    match &e.kind {
        GlslExprKind::Assign(_, lhs, _) => is_ident(lhs, name),
        GlslExprKind::Unary(PreInc | PreDec | PostInc | PostDec, a) => is_ident(a, name),
        _ => false,
    }
}

/// Builtins writing an argument (the positions they write).
fn builtin_out_args(name: &str) -> &'static [usize] {
    match name {
        "modf" | "frexp" => &[1],
        "uaddCarry" | "usubBorrow" => &[2],
        "umulExtended" | "imulExtended" => &[2, 3],
        _ => &[],
    }
}

impl<'a, 'b> LowerCtx<'a, 'b> {
    /// Fails once the program's lowered IR passes its function or expression limit or its
    /// compile deadline. Called per statement, per unrolled iteration and per specialization.
    pub(super) fn charge(&self) -> Result<(), GpuError> {
        let b = self.budget;
        let exprs = b.exprs.get().saturating_add(self.f.exprs.len());
        if exprs > b.limits.max_ir_exprs {
            return Err(err(format!("IR expression count {exprs} exceeds limit {} while lowering GLSL", b.limits.max_ir_exprs)));
        }
        if self.m.functions.len() > b.limits.max_ir_functions {
            return Err(err(format!(
                "IR function count {} exceeds limit {} while lowering GLSL",
                self.m.functions.len(),
                b.limits.max_ir_functions
            )));
        }
        b.check_deadline()
    }

    /// Whether `e` passes the variable `name` to a parameter the callee writes (`out` /
    /// `inout` of a user function of that name, or a builtin's output argument).
    fn passes_as_out(&self, e: &GlslExpr, name: &str) -> bool {
        let GlslExprKind::Call { callee, args } = &e.kind else { return false };
        args.iter().enumerate().any(|(i, a)| {
            is_ident(a, name)
                && (builtin_out_args(callee).contains(&i)
                    || self.fn_sigs.iter().any(|s| s.name == *callee && s.params.get(i).is_some_and(|p| p.1))
                    || self.sampler_fns.iter().any(|f| {
                        f.func.name == *callee
                            && f.func.params.get(i).is_some_and(|p| matches!(p.dir, GlslParamDir::Out | GlslParamDir::InOut))
                    }))
        })
    }

    /// The elements of the sampler array `n`: a sampler array parameter of the specialization
    /// being lowered, else a sampler uniform (array).
    fn sampler_array(&self, n: &str) -> Option<&Vec<SamplerRef>> {
        self.sampler_params.get(n).or_else(|| self.env.sampler_elems.get(n))
    }

    /// `e` as a constant, with the indices of the loops being unrolled as constants.
    pub(super) fn const_index(&self, e: &GlslExpr) -> Option<i64> {
        if self.loop_consts.is_empty() {
            return eval_const_i64(e, self.consts);
        }
        let mut consts = self.consts.clone();
        consts.extend(self.loop_consts.iter().cloned());
        eval_const_i64(e, &consts)
    }

    /// The concrete sampler `expr` names: a sampler uniform, a sampler parameter of the
    /// specialization being lowered, or a sampler array element at a constant index.
    pub(super) fn resolve_sampler(&self, expr: &GlslExpr) -> Result<SamplerRef, GpuError> {
        match &expr.kind {
            GlslExprKind::Ident(n) => {
                if let Some(s) = self.sampler_params.get(n) {
                    return s.first().copied().ok_or_else(|| err(format!("empty GLSL sampler array '{n}'")));
                }
                self.env.sampler_map.get(n).copied().ok_or_else(|| err(format!("unknown GLSL sampler '{n}'")))
            }
            GlslExprKind::Index(base, idx) => {
                let GlslExprKind::Ident(n) = &base.kind else {
                    return Err(err("GLSL sampler arrays are indexed by name".into()));
                };
                let elems = self.sampler_array(n).ok_or_else(|| err(format!("unknown GLSL sampler array '{n}'")))?;
                let i = self.const_index(idx).ok_or_else(|| {
                    err(format!(
                        "GLSL sampler array '{n}' must be indexed by a constant expression or the index of a constant-bound loop"
                    ))
                })?;
                usize::try_from(i).ok().and_then(|i| elems.get(i)).copied().ok_or_else(|| {
                    err(format!("GLSL sampler array index {i} is out of bounds for '{n}[{}]'", elems.len()))
                })
            }
            _ => Err(err("GLSL texture call expects a sampler uniform".into())),
        }
    }

    /// The elements of the sampler array an argument names (a whole array, by name).
    fn resolve_sampler_array(&self, expr: &GlslExpr) -> Result<Vec<SamplerRef>, GpuError> {
        match &expr.kind {
            GlslExprKind::Ident(n) => {
                self.sampler_array(n).cloned().ok_or_else(|| err(format!("unknown GLSL sampler array '{n}'")))
            }
            _ => Err(err("a GLSL sampler array argument must name a sampler array".into())),
        }
    }

    /// Unrolls `for (int i = A; cond(i); i++ / i-- / i += c / i -= c) body` with constant
    /// bounds when its body indexes a sampler array with `i`, never writes `i` (directly or
    /// through an `out` / `inout` argument) and never breaks or continues the loop. Returns
    /// false (lowering it as a loop) otherwise.
    pub(super) fn try_unroll_sampler_loop(
        &mut self,
        init: Option<&GlslStmt>,
        cond: Option<&GlslExpr>,
        step: Option<&GlslExpr>,
        body: &GlslStmt,
    ) -> Result<bool, GpuError> {
        let (Some(GlslStmt::VarDecl(vars)), Some(cond), Some(step)) = (init, cond, step) else { return Ok(false) };
        let [var] = vars.as_slice() else { return Ok(false) };
        let uint = match var.ty.base {
            GlslBaseType::Int => false,
            GlslBaseType::Uint => true,
            _ => return Ok(false),
        };
        let name = var.name.as_str();
        let mut indexes = |e: &GlslExpr| match &e.kind {
            GlslExprKind::Index(base, idx) => {
                matches!(&base.kind, GlslExprKind::Ident(n) if self.sampler_array(n).is_some())
                    && any_expr(idx, &mut |x| is_ident(x, name))
            }
            _ => false,
        };
        if var.ty.array_len.is_some() || !any_expr_in(body, &mut indexes) {
            return Ok(false);
        }
        if jumps_or_shadows(body, name, false, false)
            || any_expr_in(body, &mut |e| writes(e, name) || self.passes_as_out(e, name))
            || any_expr(cond, &mut |e| writes(e, name) || self.passes_as_out(e, name))
        {
            return Ok(false);
        }
        let delta = match &step.kind {
            GlslExprKind::Unary(GlslUnaryOp::PreInc | GlslUnaryOp::PostInc, a) if is_ident(a, name) => 1,
            GlslExprKind::Unary(GlslUnaryOp::PreDec | GlslUnaryOp::PostDec, a) if is_ident(a, name) => -1,
            GlslExprKind::Assign(op @ (GlslAssignOp::Add | GlslAssignOp::Sub), a, c) if is_ident(a, name) => {
                let Some(c) = self.const_index(c) else { return Ok(false) };
                if *op == GlslAssignOp::Add { c } else { c.wrapping_neg() }
            }
            _ => return Ok(false),
        };
        let Some(mut v) = var.init.as_ref().and_then(|e| self.const_index(e)) else { return Ok(false) };
        // Each unrolled copy makes at least its index literal: more copies than expressions
        // left in the budget cannot fit.
        let room = self.budget.limits.max_ir_exprs.saturating_sub(self.budget.exprs.get() + self.f.exprs.len());
        let mut values = Vec::new();
        loop {
            self.loop_consts.push((name.to_string(), v));
            let c = self.const_index(cond);
            self.loop_consts.pop();
            match c {
                Some(0) => break,
                Some(_) => {}
                None => return Ok(false),
            }
            if values.len() == MAX_UNROLL_ITERATIONS {
                return Err(err(format!(
                    "GLSL loop over '{name}' indexing a sampler array does not end within {MAX_UNROLL_ITERATIONS} iterations"
                )));
            }
            if values.len() >= room {
                return Err(err(format!(
                    "unrolling the GLSL loop over '{name}' exceeds the IR expression limit {}",
                    self.budget.limits.max_ir_exprs
                )));
            }
            if values.len() % 1024 == 1023 {
                self.budget.check_deadline()?;
            }
            values.push(v);
            v = v.wrapping_add(delta);
        }
        let ty = if uint { TY_U32 } else { TY_I32 };
        for v in values {
            self.charge()?;
            self.scopes.push(HashMap::new());
            let lit = if uint { IrLit::U32(v as u32) } else { IrLit::I32(v as i32) };
            let lit = self.f.expr(ExprKind::Lit(lit), ty);
            let lid = self.f.local(shader_ident_id(name), 0, ty, false, LocalKind::User);
            self.scopes.last_mut().expect("scope").insert(name.to_string(), VarRef::Local(lid, ty));
            self.stmts.push(Stmt::Local(lid, lit));
            self.loop_consts.push((name.to_string(), v));
            let r = self.lower_stmt(body);
            self.loop_consts.pop();
            self.scopes.pop();
            r?;
        }
        Ok(true)
    }

    /// The IR type of a value parameter.
    fn param_ty(&mut self, p: &GlslParam) -> Result<TyId, GpuError> {
        let g = resolve_type_spec(&p.ty, &self.env.checked.struct_map, self.consts)?;
        Ok(glsl_to_ir_ty(self.m, &g, &self.env.struct_tys))
    }

    /// The declared length of an array parameter, when it is a constant.
    fn array_len_of(&self, p: &GlslParam) -> Option<u32> {
        match resolve_type_spec(&p.ty, &self.env.checked.struct_map, self.consts) {
            Ok(GlslType::Array(_, n)) => Some(n),
            _ => None,
        }
    }

    /// A call of a helper taking sampler parameters, lowered as a call of its specialization
    /// for the samplers this call passes. Of the helpers of that name and arity, those whose
    /// sampler parameters take the call's samplers (same kind; arrays of the declared length)
    /// and whose value parameters take no sampler are candidates; the one whose value types
    /// match best wins. `None` when there is no candidate and a function of that name and
    /// arity without sampler parameters may take the call instead.
    pub(super) fn lower_sampler_fn_call(&mut self, callee: &str, args: &[GlslExpr]) -> Result<Option<ExprId>, GpuError> {
        let fns = self.sampler_fns;
        let cands: Vec<usize> =
            (0..fns.len()).filter(|&i| fns[i].func.name == callee && fns[i].binds.len() == args.len()).collect();
        if cands.is_empty() {
            return Ok(None);
        }
        // What each argument names as a sampler and as a sampler array (resolving has no effects).
        let one: Vec<Result<SamplerRef, GpuError>> = args.iter().map(|a| self.resolve_sampler(a)).collect();
        let many: Vec<Result<Vec<SamplerRef>, GpuError>> = args.iter().map(|a| self.resolve_sampler_array(a)).collect();
        let mut first_err = None;
        let mut fits = Vec::new();
        for &c in &cands {
            let mut fit = true;
            for (p, bind) in fns[c].binds.iter().enumerate() {
                fit &= match *bind {
                    ParamBind::Value => one[p].is_err() && many[p].is_err(),
                    ParamBind::Sampler(k) => match &one[p] {
                        Ok(s) => s.2 == k,
                        Err(e) => {
                            first_err.get_or_insert_with(|| e.clone());
                            false
                        }
                    },
                    ParamBind::SamplerArray(k) => match &many[p] {
                        Ok(v) => {
                            v.first().is_some_and(|s| s.2 == k)
                                && self.array_len_of(&fns[c].func.params[p]).is_none_or(|n| n as usize == v.len())
                        }
                        Err(e) => {
                            first_err.get_or_insert_with(|| e.clone());
                            false
                        }
                    },
                };
            }
            if fit {
                fits.push(c);
            }
        }
        if fits.is_empty() {
            if self.fn_sigs.iter().any(|s| s.name == callee && s.params.len() == args.len()) {
                return Ok(None);
            }
            return Err(first_err.unwrap_or_else(|| {
                err(format!("no overload of GLSL function '{callee}' takes these sampler arguments"))
            }));
        }
        // Value arguments sit at the same positions in every candidate; lower each once.
        let mut values: Vec<Option<ExprId>> = vec![None; args.len()];
        for (p, a) in args.iter().enumerate() {
            if fns[fits[0]].binds[p] == ParamBind::Value {
                values[p] = Some(self.lower_expr(a)?);
            }
        }
        let mut best = (fits[0], -1i64);
        for &c in &fits {
            let mut score = 0i64;
            for (p, param) in fns[c].func.params.iter().enumerate() {
                if let Some(e) = values[p] {
                    score += if self.param_ty(param)? == self.f.ty_of(e) { 2 } else { 1 };
                }
            }
            if score > best.1 {
                best = (c, score);
            }
        }
        let fi = best.0;
        if self.budget.active.borrow().contains(&fi) {
            return Err(err(format!("GLSL function '{callee}' calls itself; recursion is not allowed")));
        }
        let sf = &fns[fi];
        let bound: Vec<Vec<SamplerRef>> = sf
            .sampler_params
            .iter()
            .map(|&p| match sf.binds[p] {
                ParamBind::SamplerArray(_) => many[p].as_ref().map_or_else(|_| Vec::new(), Clone::clone),
                _ => one[p].as_ref().map_or_else(|_| Vec::new(), |s| vec![*s]),
            })
            .collect();
        let key = (fi, bound.iter().flatten().map(|s| s.0).collect::<Vec<_>>());
        let cached = self.spec_cache.borrow().get(&key).copied();
        let fid = match cached {
            Some(fid) => fid,
            None => self.specialize(fi, &bound, key)?,
        };
        let params: Vec<(TyId, bool)> = self.m.functions[fid as usize].params.iter().map(|p| (p.ty, p.inout)).collect();
        let ret = self.m.functions[fid as usize].ret;
        let mut call_args = Vec::with_capacity(params.len());
        for (&e, (pt, inout)) in values.iter().flatten().zip(params) {
            call_args.push(if inout { self.f.expr(ExprKind::AddrOf(e), pt) } else { self.coerce(e, pt) });
        }
        Ok(Some(self.f.expr(ExprKind::Call(fid, call_args), ret)))
    }

    /// Lowers sampler helper `fi` with its sampler (array) parameters bound to `samplers`.
    fn specialize(&mut self, fi: usize, samplers: &[Vec<SamplerRef>], key: (usize, Vec<GlobalId>)) -> Result<FuncId, GpuError> {
        let fns = self.sampler_fns;
        let sf = &fns[fi];
        let func = sf.func;
        let struct_map = &self.env.checked.struct_map;
        let ret_g = resolve_type_spec(&func.ret, struct_map, self.consts)?;
        let ret = glsl_to_ir_ty(self.m, &ret_g, &self.env.struct_tys);
        let mut ir_f = IrFunction::new(String::new(), ret);
        let mut scope = HashMap::new();
        let mut sampler_params = HashMap::new();
        for (pi, p) in func.params.iter().enumerate() {
            if let Some(si) = sf.sampler_params.iter().position(|&x| x == pi) {
                sampler_params.insert(p.name.clone(), samplers[si].clone());
                continue;
            }
            let pt_g = resolve_type_spec(&p.ty, struct_map, self.consts)?;
            let pt = glsl_to_ir_ty(self.m, &pt_g, &self.env.struct_tys);
            let inout = matches!(p.dir, GlslParamDir::Out | GlslParamDir::InOut);
            if !p.name.is_empty() {
                scope.insert(p.name.clone(), VarRef::Param(ir_f.params.len() as u32, pt, inout));
            }
            let pname = if p.name.is_empty() { format!("arg{pi}") } else { p.name.clone() };
            ir_f.params.push(IrParam { name: shader_ident_id(&pname), shadow: 0, ty: pt, inout });
        }
        let prefix = if self.stage == GlslStage::Vertex { "vs" } else { "fs" };
        let mut n = self.spec_cache.borrow().len();
        ir_f.name = loop {
            let name = format!("{prefix}_{}_sp{n}", func.name);
            if !self.m.functions.iter().any(|f| f.name == name) {
                break name;
            }
            n += 1;
        };
        let fid = self.m.functions.len() as FuncId;
        self.m.functions.push(IrFunction::new(ir_f.name.clone(), ret));
        self.spec_cache.borrow_mut().insert(key, fid);
        self.charge()?;
        // The caller's expressions so far count while the specialization lowers.
        let outer = self.f.exprs.len();
        self.budget.commit(outer);
        self.budget.active.borrow_mut().push(fi);
        let mut inner = LowerCtx {
            m: &mut *self.m,
            f: &mut ir_f,
            env: self.env,
            stage: self.stage,
            consts: self.consts,
            priv_vars: self.priv_vars,
            fn_sigs: self.fn_sigs,
            scopes: vec![scope],
            stmts: Vec::new(),
            sampler_params,
            loop_consts: Vec::new(),
            sampler_fns: self.sampler_fns,
            spec_cache: self.spec_cache,
            budget: self.budget,
        };
        let r = func.body.as_deref().unwrap_or(&[]).iter().try_for_each(|s| inner.lower_stmt(s));
        let stmts = inner.stmts;
        self.budget.active.borrow_mut().pop();
        r?;
        self.budget.uncommit(outer);
        self.budget.commit(ir_f.exprs.len());
        ir_f.body = stmts;
        self.m.functions[fid as usize] = ir_f;
        Ok(fid)
    }
}
