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
use crate::glsl_check::{eval_const_i64, resolve_type_spec, GlslSamplerKind, GlslType};
use crate::glsl_lower::{glsl_to_ir_ty, LowerCtx, StageGlobal, VarRef};
use crate::{shader_ident_id, ShaderCompileLimits};

/// A concrete sampler: texture global, sampler slot, kind and texture type.
pub(crate) type SamplerRef = (GlobalId, u32, GlslSamplerKind, TyId);

/// Both interpretations of an argument. An array name may also denote its first sampler.
struct SamplerArg {
    one: Result<SamplerRef, GpuError>,
    many: Result<Vec<SamplerRef>, GpuError>,
}

impl SamplerArg {
    fn refs(&self, param: &GlslParam) -> Result<&[SamplerRef], &GpuError> {
        if param.ty.is_array() {
            self.many.as_deref()
        } else {
            self.one.as_ref().map(std::slice::from_ref)
        }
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

    /// Checks combined expression count and deadline while lowering UBO aggregates.
    pub(crate) fn step(&self, cur_exprs: usize) -> Result<(), GpuError> {
        if self.exprs.get().saturating_add(cur_exprs) > self.limits.max_ir_exprs {
            return Err(err(format!("shader exceeds max_ir_exprs ({})", self.limits.max_ir_exprs)));
        }
        self.check_deadline()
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
                        f.name == *callee
                            && f.params.get(i).is_some_and(|p| matches!(p.dir, GlslParamDir::Out | GlslParamDir::InOut))
                    }))
        })
    }

    /// Whether `path` names a sampler uniform this stage declares, not hidden by a local
    /// variable of its root's name.
    fn stage_sampler(&self, path: &str) -> bool {
        let root = path.split(['.', '[']).next().unwrap_or(path);
        self.lookup_var(root).is_none() && matches!(self.globals.get(path), Some(StageGlobal::Sampler))
    }

    /// The elements of the sampler array `n`: a sampler array parameter of the specialization
    /// being lowered, else a sampler uniform (array) of this stage.
    fn sampler_array(&self, n: &str) -> Option<&Vec<SamplerRef>> {
        self.sampler_params.get(n).or_else(|| self.env.sampler_elems.get(n).filter(|_| self.stage_sampler(n)))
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

    /// The name a sampler access path has as a binding: `u.s`, `u[1].s`, with indices
    /// that are constants here. Samplers held in structs are bound under these names.
    fn sampler_path(&self, e: &GlslExpr) -> Option<String> {
        match &e.kind {
            GlslExprKind::Ident(n) => Some(n.clone()),
            GlslExprKind::Field(base, field) => Some(format!("{}.{field}", self.sampler_path(base)?)),
            GlslExprKind::Index(base, idx) => Some(format!("{}[{}]", self.sampler_path(base)?, self.const_index(idx)?)),
            _ => None,
        }
    }

    /// Whether a sampler binding lives under the variable `root` (itself, or in the struct
    /// or array it names).
    fn holds_samplers(&self, root: &str) -> bool {
        let under = |n: &String| n.strip_prefix(root).is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '[']));
        self.sampler_params.keys().any(under)
            || (self.lookup_var(root).is_none()
                && self.globals.iter().any(|(n, g)| matches!(g, StageGlobal::Sampler) && under(n)))
    }

    /// The concrete sampler `expr` names: a sampler uniform, a sampler parameter of the
    /// specialization being lowered, or a sampler array element at a constant index.
    pub(super) fn resolve_sampler(&self, expr: &GlslExpr) -> Result<SamplerRef, GpuError> {
        if let Some(n) = self.sampler_path(expr) {
            if let Some(s) = self.sampler_params.get(&n) {
                return s.first().copied().ok_or_else(|| err(format!("empty GLSL sampler array '{n}'")));
            }
            if let Some(s) = self.env.sampler_map.get(&n).filter(|_| self.stage_sampler(&n)) {
                return Ok(*s);
            }
        }
        match &expr.kind {
            GlslExprKind::Ident(n) => Err(err(format!("unknown GLSL sampler '{n}'"))),
            GlslExprKind::Index(base, idx) => {
                let n = self.sampler_path(base).ok_or_else(|| err("GLSL sampler arrays are indexed by name".into()))?;
                let elems = self.sampler_array(&n).ok_or_else(|| err(format!("unknown GLSL sampler array '{n}'")))?;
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
        let n = self.sampler_path(expr).ok_or_else(|| err("a GLSL sampler array argument must name a sampler array".into()))?;
        self.sampler_array(&n).cloned().ok_or_else(|| err(format!("unknown GLSL sampler array '{n}'")))
    }

    /// The elements and index of a sampler array element whose index is not a constant here.
    fn dynamic_sampler<'e>(&self, expr: &'e GlslExpr) -> Option<(Vec<SamplerRef>, &'e GlslExpr)> {
        let GlslExprKind::Index(base, idx) = &expr.kind else { return None };
        if self.const_index(idx).is_some() {
            return None;
        }
        let elems = self.sampler_array(&self.sampler_path(base)?)?;
        (!elems.is_empty()).then(|| (elems.clone(), &**idx))
    }

    /// A texture builtin call. A sampler array element picked by a run-time index samples
    /// in the branch of its element; an index past the array takes the last element.
    pub(super) fn lower_texture_builtin(&mut self, name: &str, args: &[GlslExpr]) -> Result<ExprId, GpuError> {
        let s_arg = args.first().ok_or_else(|| err(format!("missing sampler arg for '{name}'")))?;
        let Some((elems, idx)) = self.dynamic_sampler(s_arg) else {
            let sampler = self.resolve_sampler(s_arg)?;
            return self.lower_texture_sample(sampler, name, args);
        };
        let i = self.lower_expr(idx)?;
        let i = self.coerce(i, TY_I32);
        let pick = self.f.local(shader_ident_id("smp_i"), 0, TY_I32, false, LocalKind::Temp);
        self.stmts.push(Stmt::Local(pick, i));
        let saved = std::mem::take(&mut self.stmts);
        let mut branches = Vec::with_capacity(elems.len());
        for s in elems {
            self.charge()?;
            let r = self.lower_texture_sample(s, name, args);
            let stmts = std::mem::take(&mut self.stmts);
            match r {
                Ok(e) => branches.push((e, stmts)),
                Err(e) => {
                    self.stmts = saved;
                    return Err(e);
                }
            }
        }
        self.stmts = saved;
        let ty = self.f.ty_of(branches[0].0);
        let res = self.f.local(shader_ident_id("smp"), 0, ty, true, LocalKind::Temp);
        let zero = self.zero_lit(ty);
        self.stmts.push(Stmt::Local(res, zero));
        let mut chain = Vec::new();
        for (k, (e, mut stmts)) in branches.into_iter().enumerate().rev() {
            let dst = self.f.expr(ExprKind::Local(res), ty);
            stmts.push(Stmt::Assign(dst, e));
            if chain.is_empty() {
                chain = stmts;
            } else {
                let at = self.f.expr(ExprKind::Local(pick), TY_I32);
                let lit = self.f.expr(ExprKind::Lit(IrLit::I32(k as i32)), TY_I32);
                let is_k = self.f.expr(ExprKind::Binary(BinOp::Eq, at, lit), TY_BOOL);
                chain = vec![Stmt::If(is_k, stmts, chain)];
            }
        }
        self.stmts.extend(chain);
        Ok(self.f.expr(ExprKind::Local(res), ty))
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
            GlslExprKind::Index(base, idx) => base.root_ident().is_some_and(|n| self.holds_samplers(n)) && ExprScope::All.any(idx, &mut |x| is_ident(x, name)),
            _ => false,
        };
        if var.ty.array_len.is_some() || !ExprScope::All.any_in(body, &mut indexes) {
            return Ok(false);
        }
        let mut modifies = |e: &GlslExpr| writes(e, name) || self.passes_as_out(e, name);
        if jumps_or_shadows(body, name, false, false)
            || ExprScope::All.any_in(body, &mut modifies)
            || ExprScope::All.any(cond, &mut modifies)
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
        let g = resolve_type_spec(&p.ty, self.struct_map(), self.consts)?;
        Ok(glsl_to_ir_ty(self.m, &g, &self.env.struct_tys))
    }

    /// The declared length of an array parameter, when it is a constant.
    fn array_len_of(&self, p: &GlslParam) -> Option<u32> {
        match resolve_type_spec(&p.ty, self.struct_map(), self.consts) {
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
        let mut candidates = fns.iter().enumerate()
            .filter(|(_, f)| f.name == callee && f.params.len() == args.len())
            .peekable();
        if candidates.peek().is_none() {
            return Ok(None);
        }
        // Resolution has no side effects. Keep the first error in overload and parameter order.
        let resolved: Vec<_> = args.iter().map(|arg| SamplerArg {
            one: self.resolve_sampler(arg),
            many: self.resolve_sampler_array(arg),
        }).collect();
        let mut first_err = None;
        let mut fits = Vec::new();
        for (index, func) in candidates {
            let mut fit = true;
            for (p, arg) in func.params.iter().zip(&resolved) {
                let Some(kind) = p.ty.base.sampler_kind() else {
                    fit &= arg.one.is_err() && arg.many.is_err();
                    continue;
                };
                match arg.refs(p) {
                    Ok(samplers) => {
                        fit &= samplers.first().is_some_and(|s| s.2 == kind)
                            && (!p.ty.is_array() || self.array_len_of(p).is_none_or(|n| n as usize == samplers.len()));
                    }
                    Err(e) => {
                        first_err.get_or_insert_with(|| e.clone());
                        fit = false;
                    }
                }
            }
            if fit {
                fits.push(index);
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
            if !fns[fits[0]].params[p].ty.base.is_sampler() {
                values[p] = Some(self.lower_expr(a)?);
            }
        }
        let mut best = (fits[0], -1i64);
        for &c in &fits {
            let mut score = 0i64;
            for (p, param) in fns[c].params.iter().enumerate() {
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
        let mut globals = Vec::new();
        for (param, arg) in fns[fi].params.iter().zip(&resolved) {
            if param.ty.base.is_sampler() {
                globals.extend(arg.refs(param).map_err(Clone::clone)?.iter().map(|s| s.0));
            }
        }
        let key = (fi, globals);
        let cached = self.spec_cache.borrow().get(&key).copied();
        let fid = match cached {
            Some(fid) => fid,
            None => self.specialize(fi, resolved, key)?,
        };
        let params: Vec<(TyId, bool)> = self.m.functions[fid as usize].params.iter().map(|p| (p.ty, p.inout)).collect();
        let ret = self.m.functions[fid as usize].ret;
        let mut call_args = Vec::with_capacity(params.len());
        for (&e, (pt, inout)) in values.iter().flatten().zip(params) {
            call_args.push(if inout { self.f.expr(ExprKind::AddrOf(e), pt) } else { self.coerce(e, pt) });
        }
        Ok(Some(self.f.expr(ExprKind::Call(fid, call_args), ret)))
    }

    /// Lower the selected helper, moving the samplers into its parameter scope.
    fn specialize(&mut self, fi: usize, args: Vec<SamplerArg>, key: (usize, Vec<GlobalId>)) -> Result<FuncId, GpuError> {
        let func = self.sampler_fns[fi];
        let struct_map = self.struct_map();
        let ret_g = resolve_type_spec(&func.ret, struct_map, self.consts)?;
        let ret = glsl_to_ir_ty(self.m, &ret_g, &self.env.struct_tys);
        let mut ir_f = IrFunction::new(String::new(), ret);
        let mut scope = HashMap::new();
        let mut stmts = Vec::new();
        let mut sampler_params = HashMap::new();
        for (pi, (p, arg)) in func.params.iter().zip(args).enumerate() {
            if p.ty.base.is_sampler() {
                let samplers = if p.ty.is_array() { arg.many? } else { vec![arg.one?] };
                sampler_params.insert(p.name.clone(), samplers);
                continue;
            }
            let index = ir_f.params.len();
            ir_f.params.push(p.ir_param(pi, self.param_ty(p)?));
            if !p.name.is_empty() {
                scope.insert(p.name.clone(), VarRef::parameter(&mut ir_f, &mut stmts, index, p.is_const));
            }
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
            globals: self.globals,
            fn_sigs: self.fn_sigs,
            scopes: vec![scope],
            stmts,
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
