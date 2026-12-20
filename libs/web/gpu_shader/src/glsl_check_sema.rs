#![forbid(unsafe_code)]

//! Single-stage semantic validator for GLSL ES 1.00 and GLSL ES 3.00 shaders.
//! Enforces strict typing (no implicit scalar/vector conversions), constructor rules,
//! reserved `webgl_`/`_webgl_` prefixes, ESSL 1.00 vs 3.00 feature gating,
//! `#extension` gating, precision restrictions, and writable-lvalue checks.

use std::collections::{HashMap, HashSet};

use makepad_web_types::{GpuError, GpuShaderStage, WebGlShaderVersion};

use crate::glsl_ast::*;
use crate::glsl_check::{eval_const_i64, resolve_base_type, resolve_type_spec, GlslType};
use crate::glsl_lex::Span;
use crate::glsl_raster::CLIP_DISTANCE;
use crate::ShaderCompileLimits;

#[derive(Clone)]
pub(super) struct VarInfo {
    pub(super) ty: GlslType,
    pub(super) writable: bool,
    pub(super) is_const: bool,
}

#[derive(Clone)]
pub(super) struct FnSig {
    pub(super) params: Vec<(GlslParamDir, GlslType)>,
    pub(super) const_params: Vec<bool>,
    pub(super) ret: GlslType,
    pub(super) has_prototype: bool,
    pub(super) defined: bool,
}

#[derive(Clone)]
pub(super) struct ExprVal {
    pub(super) ty: Option<GlslType>, // None for void
    pub(super) writable: bool,
}

pub(crate) fn check_glsl_stage(
    unit: &GlslUnit,
    stage: GpuShaderStage,
    version: WebGlShaderVersion,
    is_webgl2: bool,
    extensions: &[String],
    pragma_invariant_all: bool,
    limits: &ShaderCompileLimits,
) -> Result<(), GpuError> {
    if pragma_invariant_all && version == WebGlShaderVersion::Es300 && stage == GpuShaderStage::FRAGMENT {
        return Err(GpuError::ShaderCompile(
            "#pragma STDGL invariant(all) is invalid in ES 3.00 fragment shader".into(),
        ));
    }
    let mut c = SemaCtx::new(stage, version, is_webgl2, extensions);
    c.check_unit(unit, limits)
}

pub(super) struct SemaCtx {
    pub(super) stage: GpuShaderStage,
    pub(super) version: WebGlShaderVersion,
    pub(super) is_webgl2: bool,
    pub(super) exts: HashSet<String>,
    pub(super) structs: Vec<Vec<(String, GlslType)>>,
    pub(super) struct_map: HashMap<String, usize>,
    ubo_structs: HashSet<usize>,
    ubo_block_names: HashSet<String>,
    pub(super) consts: HashMap<String, i64>,
    pub(super) scopes: Vec<HashMap<String, VarInfo>>,
    pub(super) funcs: HashMap<String, Vec<FnSig>>,
    default_precisions: HashSet<GlslBaseType>,
    pub(super) non_const_init_vars: HashSet<String>,
    pub(super) decl_storage: HashMap<String, GlslStorage>,
    pub(super) cur_ret: Option<GlslType>,
    loop_depth: usize,
    /// Indices of the enclosing ES 1.00 `for` loops.
    pub(super) loop_indices: Vec<String>,
    switch_depth: usize,
    uses_frag_color: bool,
    uses_frag_data: bool,
}

impl SemaCtx {
    fn new(stage: GpuShaderStage, version: WebGlShaderVersion, is_webgl2: bool, extensions: &[String]) -> Self {
        let mut s = Self {
            stage,
            version,
            is_webgl2,
            exts: extensions.iter().cloned().collect(),
            structs: Vec::new(),
            struct_map: HashMap::new(),
            ubo_structs: HashSet::new(),
            ubo_block_names: HashSet::new(),
            consts: HashMap::new(),
            scopes: vec![HashMap::new()],
            funcs: HashMap::new(),
            default_precisions: HashSet::new(),
            non_const_init_vars: HashSet::new(),
            decl_storage: HashMap::new(),
            cur_ret: None,
            loop_indices: Vec::new(),
            loop_depth: 0,
            switch_depth: 0,
            uses_frag_color: false,
            uses_frag_data: false,
        };
        s.install_builtins();
        s
    }

    pub(super) fn es3(&self) -> bool { self.version == WebGlShaderVersion::Es300 }
    pub(super) fn frag(&self) -> bool { self.stage == GpuShaderStage::FRAGMENT }
    pub(super) fn vert(&self) -> bool { self.stage == GpuShaderStage::VERTEX }

    pub(super) fn err(&self, span: Span, msg: impl std::fmt::Display) -> GpuError {
        if span.line > 0 {
            GpuError::ShaderCompile(format!("GLSL line {}:{}: {msg}", span.line, span.col))
        } else {
            GpuError::ShaderCompile(format!("GLSL error: {msg}"))
        }
    }

    pub(super) fn check_ident_name(&self, name: &str, span: Span) -> Result<(), GpuError> {
        if name.starts_with("gl_") || name.starts_with("webgl_") || name.starts_with("_webgl_") {
            return Err(self.err(span, format!("reserved identifier '{name}'")));
        }
        let max_len = if self.is_webgl2 || self.es3() { 1024 } else { 256 };
        if name.len() > max_len {
            return Err(self.err(span, format!("identifier '{name}' exceeds {max_len} chars")));
        }
        Ok(())
    }

    pub(super) fn insert_ro(&mut self, name: &str, ty: GlslType) {
        self.scopes[0].insert(name.into(), VarInfo { ty, writable: false, is_const: false });
    }

    pub(super) fn insert_rw(&mut self, name: &str, ty: GlslType) {
        self.scopes[0].insert(name.into(), VarInfo { ty, writable: true, is_const: false });
    }

    pub(super) fn lookup_var(&self, name: &str) -> Option<&VarInfo> {
        for s in self.scopes.iter().rev() {
            if let Some(v) = s.get(name) { return Some(v); }
        }
        None
    }

    fn check_precision_target(&self, base: &GlslBaseType, span: Span) -> Result<(), GpuError> {
        if matches!(base, GlslBaseType::Bool | GlslBaseType::BVec(_) | GlslBaseType::Void | GlslBaseType::Struct(_)) {
            return Err(self.err(span, "precision qualifier cannot apply to boolean, void, or struct types"));
        }
        Ok(())
    }

    fn check_default_precision_target(&self, base: &GlslBaseType, span: Span) -> Result<(), GpuError> {
        let allowed = base.is_sampler() || matches!(base, GlslBaseType::Float | GlslBaseType::Int);
        if !allowed {
            return Err(self.err(span, "default precision statement only applies to float, int, or sampler types"));
        }
        Ok(())
    }

    // The two ES 1.00 sampler types keep their default precision in ES 3.00.
    fn is_es3_sampler(base: &GlslBaseType) -> bool {
        base.is_sampler() && !matches!(base, GlslBaseType::Sampler2d | GlslBaseType::SamplerCube)
    }

    /// The type of a declaration: fragment shaders have no default float precision.
    pub(super) fn check_decl_type(&self, spec: &GlslTypeSpec, span: Span) -> Result<GlslType, GpuError> {
        let floating = matches!(spec.base, GlslBaseType::Float | GlslBaseType::Vec(_) | GlslBaseType::Mat(..));
        if floating && self.frag() && !spec.has_precision && !self.default_precisions.contains(&GlslBaseType::Float) {
            return Err(self.err(span, "no precision given for a float type and no default float precision"));
        }
        self.check_type_spec(spec, span)
    }

    fn struct_nesting(&self, ty: &GlslType) -> usize {
        match ty {
            GlslType::Struct(idx) => 1 + self.structs[*idx].iter().map(|(_, ft)| self.struct_nesting(ft)).max().unwrap_or(0),
            GlslType::Array(elem, _) => self.struct_nesting(elem),
            _ => 0,
        }
    }

    pub(super) fn check_type_spec(&self, spec: &GlslTypeSpec, span: Span) -> Result<GlslType, GpuError> {
        if spec.has_precision {
            self.check_precision_target(&spec.base, span)?;
        }
        if !self.es3() {
            match &spec.base {
                GlslBaseType::Uint | GlslBaseType::UVec(_) => return Err(self.err(span, "'uint'/'uvec' requires #version 300 es")),
                GlslBaseType::Mat(c, r) if c != r => return Err(self.err(span, "non-square matrices require #version 300 es")),
                GlslBaseType::Sampler3d => {
                    if !self.exts.contains("GL_OES_texture_3D") {
                        return Err(self.err(span, "sampler3D requires #version 300 es or GL_OES_texture_3D"));
                    }
                }
                ty if Self::is_es3_sampler(ty) => {
                    return Err(self.err(span, "ES 3.00 sampler type requires #version 300 es"));
                }
                _ => {}
            }
        } else if Self::is_es3_sampler(&spec.base)
            && !spec.has_precision
            && !self.default_precisions.contains(&spec.base)
        {
            return Err(self.err(span, "sampler type has no default precision in ES 3.00"));
        }
        let comma_sized = self.es3() && spec.array_len.as_deref().is_some_and(|len| {
            !crate::glsl_check_reflect::is_const_expr(len, false, &|_| true, &|_| false)
        });
        if comma_sized {
            return Err(self.err(span, "array size must be a constant expression"));
        }
        resolve_type_spec(spec, &self.struct_map, &self.consts)
    }

    fn check_unit(&mut self, unit: &GlslUnit, limits: &ShaderCompileLimits) -> Result<(), GpuError> {
        for decl in &unit.decls {
            match decl {
                GlslDecl::Precision(_, bt) => {
                    self.check_default_precision_target(bt, Span::default())?;
                    self.default_precisions.insert(bt.clone());
                }
                GlslDecl::Invariant(name) => {
                    if self.lookup_var(name).is_none() {
                        return Err(self.err(Span::default(), format!("undeclared identifier '{name}' in invariant")));
                    }
                    if name == "gl_FrontFacing" {
                        return Err(self.err(Span::default(), "gl_FrontFacing cannot be invariant"));
                    }
                    if (self.es3() && self.frag())
                        || matches!(self.decl_storage.get(name), Some(GlslStorage::In | GlslStorage::Attribute | GlslStorage::Uniform))
                    {
                        return Err(self.err(Span::default(), format!("'invariant' cannot be applied to '{name}'")));
                    }
                }
                GlslDecl::StructDef(sd) => {
                    self.check_ident_name(&sd.name, sd.span)?;
                    if self.struct_map.contains_key(&sd.name) {
                        return Err(self.err(sd.span, format!("redefinition of struct '{}'", sd.name)));
                    }
                    if sd.fields.len() > limits.max_struct_fields {
                        return Err(self.err(sd.span, "struct field count exceeds limit"));
                    }
                    let mut fields = Vec::with_capacity(sd.fields.len());
                    let mut seen = HashSet::new();
                    for f in &sd.fields {
                        self.check_ident_name(&f.name, f.span)?;
                        if !seen.insert(f.name.clone()) {
                            return Err(self.err(f.span, format!("duplicate struct field '{}'", f.name)));
                        }
                        let ft = self.check_decl_type(&f.ty, f.span)?;
                        // WebGL caps struct nesting at four levels.
                        if self.struct_nesting(&ft) >= 4 {
                            return Err(self.err(f.span, "struct nesting exceeds four levels"));
                        }
                        fields.push((f.name.clone(), ft));
                    }
                    let idx = self.structs.len();
                    self.structs.push(fields);
                    self.struct_map.insert(sd.name.clone(), idx);
                }
                GlslDecl::UniformBlock(ub) => {
                    if !self.es3() {
                        return Err(self.err(ub.span, "uniform blocks require #version 300 es"));
                    }
                    if ub.layout_disallowed {
                        return Err(self.err(ub.span, "packed and shared uniform block layouts are disallowed"));
                    }
                    self.check_ident_name(&ub.block_name, ub.span)?;
                    if !self.ubo_block_names.insert(ub.block_name.clone()) {
                        return Err(self.err(ub.span, format!("redefinition of uniform block '{}'", ub.block_name)));
                    }
                    if let Some(inst) = &ub.instance_name { self.check_ident_name(inst, ub.span)?; }
                    let mut fields = Vec::new();
                    let mut seen_fields = HashSet::new();
                    for f in &ub.fields {
                        self.check_ident_name(&f.name, f.span)?;
                        if !seen_fields.insert(f.name.clone()) {
                            return Err(self.err(f.span, format!("duplicate uniform block member '{}'", f.name)));
                        }
                        fields.push((f.name.clone(), self.check_type_spec(&f.ty, f.span)?));
                    }
                    if let Some(inst) = &ub.instance_name {
                        let idx = self.structs.len();
                        self.structs.push(fields);
                        self.ubo_structs.insert(idx);
                        self.struct_map.insert(format!("_ubo_{}", ub.block_name), idx);
                        let mut ty = GlslType::Struct(idx);
                        if let Some(len_e) = &ub.array_len {
                            let len = eval_const_i64(len_e, &self.consts).ok_or_else(|| {
                                self.err(ub.span, "uniform block array length must be constant")
                            })?;
                            ty = GlslType::Array(Box::new(ty), len.max(1) as u32);
                        }
                        if self.scopes[0].contains_key(inst) {
                            return Err(self.err(ub.span, format!("redefinition of '{inst}'")));
                        }
                        self.scopes[0].insert(inst.clone(), VarInfo { ty, writable: false, is_const: false });
                    } else {
                        for (fname, fty) in fields {
                            if self.scopes[0].contains_key(&fname) {
                                return Err(self.err(ub.span, format!("redefinition of uniform block member '{fname}'")));
                            }
                            self.scopes[0].insert(fname, VarInfo { ty: fty, writable: false, is_const: false });
                        }
                    }
                }
                GlslDecl::GlobalVar(v) => self.check_global_var(v)?,
                GlslDecl::Function(f) => self.check_function(f)?,
            }
        }
        if self.uses_frag_color && self.uses_frag_data {
            return Err(self.err(Span::default(), "cannot write both gl_FragColor and gl_FragData"));
        }
        Ok(())
    }

    /// Runs `check` in a fresh scope; default precisions set inside end with it.
    pub(super) fn in_scope(&mut self, check: impl FnOnce(&mut Self) -> Result<(), GpuError>) -> Result<(), GpuError> {
        self.scopes.push(HashMap::new());
        let precisions = self.default_precisions.clone();
        let res = check(self);
        self.default_precisions = precisions;
        self.scopes.pop();
        res
    }

    /// A `for` loop inside its own scope, which the header shares with a braced body.
    fn check_for(&mut self, init: Option<&GlslStmt>, cond: Option<&GlslExpr>, step: Option<&GlslExpr>, body: &GlslStmt) -> Result<(), GpuError> {
        if let Some(i) = init { self.check_stmt(i)?; }
        if let Some(c) = cond {
            if self.check_expr(c)?.ty != Some(GlslType::Bool) {
                return Err(self.err(c.span, "'for' condition must be bool"));
            }
        }
        if let Some(st) = step { self.check_value_expr(st)?; }
        let limited = !self.es3();
        if limited {
            let index = self.check_limited_for(init, cond, step, body)?;
            self.loop_indices.push(index);
        }
        self.loop_depth += 1;
        let res = match body {
            GlslStmt::Block(stmts) => self.check_stmts(stmts),
            other => self.check_stmt(other),
        };
        self.loop_depth -= 1;
        if limited {
            self.loop_indices.pop();
        }
        res
    }

    pub(super) fn check_stmts(&mut self, stmts: &[GlslStmt]) -> Result<(), GpuError> {
        for s in stmts { self.check_stmt(s)?; }
        Ok(())
    }

    fn check_stmt(&mut self, stmt: &GlslStmt) -> Result<(), GpuError> {
        match stmt {
            GlslStmt::Empty => Ok(()),
            GlslStmt::Precision(_, bt) => {
                self.check_default_precision_target(bt, Span::default())?;
                self.default_precisions.insert(bt.clone());
                Ok(())
            }
            GlslStmt::Block(stmts) => self.in_scope(|c| c.check_stmts(stmts)),
            GlslStmt::VarDecl(vars) => {
                for v in vars {
                    self.check_ident_name(&v.name, v.span)?;
                    if self.scopes.last().is_some_and(|s| s.contains_key(&v.name)) {
                        return Err(self.err(v.span, format!("redeclaration of '{}'", v.name)));
                    }
                    let ty = self.check_decl_type(&v.ty, v.span)?;
                    if let Some(init) = &v.init {
                        self.check_initializer(v, &ty, init)?;
                    } else if v.qualifiers.is_const {
                        return Err(self.err(v.span, format!("const variable '{}' needs an initializer", v.name)));
                    }
                    self.scopes.last_mut().unwrap().insert(v.name.clone(), VarInfo {
                        ty,
                        writable: !v.qualifiers.is_const,
                        is_const: v.qualifiers.is_const,
                    });
                }
                Ok(())
            }
            GlslStmt::Expr(e) => { self.check_value_expr(e)?; Ok(()) }
            GlslStmt::If { cond, then_br, else_br } => {
                let cv = self.check_expr(cond)?;
                if cv.ty != Some(GlslType::Bool) {
                    return Err(self.err(cond.span, "'if' condition must be bool"));
                }
                self.in_scope(|c| c.check_stmt(then_br))?;
                if let Some(eb) = else_br { self.in_scope(|c| c.check_stmt(eb))?; }
                Ok(())
            }
            GlslStmt::For { init, cond, step, body } => self.in_scope(|c| c.check_for(init.as_deref(), cond.as_ref(), step.as_ref(), body)),
            GlslStmt::While { cond, body } | GlslStmt::DoWhile { body, cond } => {
                if !self.es3() {
                    return Err(self.err(cond.span, "GLSL ES 1.00 in WebGL only supports 'for' loops"));
                }
                let cv = self.check_expr(cond)?;
                if cv.ty != Some(GlslType::Bool) {
                    return Err(self.err(cond.span, "loop condition must be bool"));
                }
                self.loop_depth += 1;
                let res = self.in_scope(|c| c.check_stmt(body));
                self.loop_depth -= 1;
                res
            }
            GlslStmt::Switch { expr, cases } => {
                if !self.es3() { return Err(self.err(expr.span, "'switch' requires #version 300 es")); }
                let ev = self.check_expr(expr)?;
                if !matches!(ev.ty, Some(GlslType::Int | GlslType::Uint)) {
                    return Err(self.err(expr.span, "'switch' expression must be int or uint"));
                }
                self.switch_depth += 1;
                let mut res = Ok(());
                for c in cases {
                    if let Some(l) = &c.label {
                        let lv = self.check_expr(l)?;
                        if lv.ty != ev.ty {
                            res = Err(self.err(l.span, "'case' label type must match switch type"));
                            break;
                        }
                    }
                    res = self.check_stmts(&c.stmts);
                    if res.is_err() { break; }
                }
                self.switch_depth -= 1;
                res
            }
            GlslStmt::Break => {
                if self.loop_depth == 0 && self.switch_depth == 0 {
                    return Err(self.err(Span::default(), "'break' outside loop or switch"));
                }
                Ok(())
            }
            GlslStmt::Continue => {
                if self.loop_depth == 0 {
                    return Err(self.err(Span::default(), "'continue' outside loop"));
                }
                Ok(())
            }
            GlslStmt::Discard => {
                if !self.frag() { return Err(self.err(Span::default(), "'discard' only valid in fragment shader")); }
                Ok(())
            }
            GlslStmt::Return(val) => match (&self.cur_ret, val) {
                (None, None) => Ok(()),
                (Some(_), None) => Err(self.err(Span::default(), "missing return value")),
                (None, Some(e)) => Err(self.err(e.span, "void function cannot return a value")),
                (Some(expected), Some(e)) => {
                    let expected = expected.clone();
                    let ev = self.check_expr(e)?;
                    self.require_assign_type(&expected, &ev, e.span)
                }
            },
        }
    }

    fn is_ubo_expr_ty(&self, ty: &GlslType) -> bool {
        match ty {
            GlslType::Struct(idx) => self.ubo_structs.contains(idx),
            GlslType::Array(elem, _) => self.is_ubo_expr_ty(elem),
            _ => false,
        }
    }

    fn require_member_type(&self, val: &ExprVal, span: Span) -> Result<GlslType, GpuError> {
        val.ty.clone().ok_or_else(|| self.err(span, "void expression cannot be used here"))
    }

    fn require_type(&self, val: &ExprVal, span: Span) -> Result<GlslType, GpuError> {
        let ty = self.require_member_type(val, span)?;
        if self.is_ubo_expr_ty(&ty) {
            return Err(self.err(span, "interface block cannot be used as an expression"));
        }
        Ok(ty)
    }

    fn check_value_expr(&mut self, expr: &GlslExpr) -> Result<ExprVal, GpuError> {
        let val = self.check_expr(expr)?;
        if val.ty.as_ref().is_some_and(|t| self.is_ubo_expr_ty(t)) {
            return Err(self.err(expr.span, "interface block cannot be used as an expression"));
        }
        Ok(val)
    }

    fn contains_array_or_sampler(&self, ty: &GlslType) -> bool {
        match ty {
            GlslType::Array(..) | GlslType::Sampler(_) => true,
            GlslType::Struct(idx) => self.structs[*idx].iter().any(|(_, ft)| self.contains_array_or_sampler(ft)),
            _ => false,
        }
    }

    pub(super) fn check_initializer(&mut self, v: &GlslVarDecl, ty: &GlslType, init: &GlslExpr) -> Result<(), GpuError> {
        let value = self.check_expr(init)?;
        self.require_assign_type(ty, &value, init.span)?;
        if v.qualifiers.is_const {
            if !self.is_const(init) {
                return Err(self.err(init.span, "const variable initializer must be a constant expression"));
            }
            if let Some(cval) = eval_const_i64(init, &self.consts) {
                self.consts.insert(v.name.clone(), cval);
            }
        }
        Ok(())
    }

    fn require_assign_type(&self, lhs_ty: &GlslType, rhs: &ExprVal, span: Span) -> Result<(), GpuError> {
        let rt = self.require_type(rhs, span)?;
        if lhs_ty != &rt {
            return Err(self.err(span, format!("type mismatch: expected {:?}, got {:?}", lhs_ty, rt)));
        }
        if !self.es3() && self.contains_array_or_sampler(lhs_ty) {
            return Err(self.err(span, "cannot assign arrays, samplers, or structs containing arrays in ES 1.00"));
        }
        if lhs_ty.is_sampler() {
            return Err(self.err(span, "samplers cannot be assigned"));
        }
        Ok(())
    }

    pub(super) fn check_expr(&mut self, expr: &GlslExpr) -> Result<ExprVal, GpuError> {
        let val = match &expr.kind {
            GlslExprKind::BoolLit(_) => ExprVal { ty: Some(GlslType::Bool), writable: false },
            GlslExprKind::IntLit(_) => ExprVal { ty: Some(GlslType::Int), writable: false },
            GlslExprKind::UintLit(_) => {
                if !self.es3() { return Err(self.err(expr.span, "unsigned integer literals require #version 300 es")); }
                ExprVal { ty: Some(GlslType::Uint), writable: false }
            }
            GlslExprKind::FloatLit(_) => ExprVal { ty: Some(GlslType::Float), writable: false },
            GlslExprKind::Ident(name) => {
                if name == "gl_FragColor" { self.uses_frag_color = true; }
                if name == "gl_FragData" { self.uses_frag_data = true; }
                let info = self.lookup_var(name).ok_or_else(|| self.err(expr.span, format!("undeclared identifier '{name}'")))?;
                ExprVal { ty: Some(info.ty.clone()), writable: info.writable }
            }
            GlslExprKind::Comma(a, b) => {
                self.check_value_expr(a)?;
                let mut vb = self.check_value_expr(b)?;
                if self.es3() {
                    match &vb.ty {
                        None => return Err(self.err(expr.span, "sequence operator cannot operate on void")),
                        Some(rt) if self.contains_array_or_sampler(rt) => {
                            return Err(self.err(expr.span, "sequence operator cannot operate on arrays or structs containing arrays"));
                        }
                        _ => {}
                    }
                }
                vb.writable = false;
                vb
            }
            GlslExprKind::Unary(op, inner) => self.check_unary(*op, inner, expr.span)?,
            GlslExprKind::Binary(op, lhs, rhs) => self.check_binary(*op, lhs, rhs, expr.span)?,
            GlslExprKind::Assign(op, lhs, rhs) => self.check_assign(*op, lhs, rhs, expr.span)?,
            GlslExprKind::Ternary(c, t, f) => {
                let cv = self.check_expr(c)?;
                if cv.ty != Some(GlslType::Bool) {
                    return Err(self.err(c.span, "ternary condition must be bool"));
                }
                let tv = self.check_expr(t)?;
                let fv = self.check_expr(f)?;
                let tt = self.require_type(&tv, t.span)?;
                let ft = self.require_type(&fv, f.span)?;
                if tt != ft { return Err(self.err(expr.span, "ternary branches must have identical types")); }
                if self.contains_array_or_sampler(&tt) {
                    return Err(self.err(expr.span, "ternary operator cannot operate on arrays, samplers, or structs containing arrays"));
                }
                ExprVal { ty: Some(tt), writable: false }
            }
            GlslExprKind::Index(base, idx) => {
                let iv = self.check_expr(idx)?;
                let it = self.require_type(&iv, idx.span)?;
                if !matches!(it, GlslType::Int | GlslType::Uint) {
                    return Err(self.err(idx.span, "array/vector/matrix index must be integer"));
                }
                if !self.es3() && matches!(&base.kind, GlslExprKind::Ident(n) if n == "gl_FragData") && !self.exts.contains("GL_EXT_draw_buffers") {
                    if let Some(c) = eval_const_i64(idx, &self.consts) {
                        if c != 0 { return Err(self.err(idx.span, "gl_FragData[>0] requires GL_EXT_draw_buffers")); }
                    }
                }
                if matches!(&base.kind, GlslExprKind::Ident(n) if n == CLIP_DISTANCE)
                    && !self.decl_storage.contains_key(CLIP_DISTANCE) && !self.is_const(idx)
                {
                    return Err(self.err(idx.span, "gl_ClipDistance takes a constant index unless it is redeclared with a size"));
                }
                let bv = self.check_expr(base)?;
                let bt = self.require_member_type(&bv, base.span)?;
                if bt.is_sampler() && !self.is_sampler_index(idx) {
                    let name = match &base.kind { GlslExprKind::Ident(n) => n.as_str(), _ => "" };
                    return Err(self.err(idx.span, format!("sampler array '{name}' can only be indexed with a constant expression")));
                }
                if !self.es3() && self.frag() && matches!(bt, GlslType::Array(..)) && !self.is_sampler_index(idx) {
                    return Err(self.err(idx.span, "ES 1.00 fragment array index must be a constant-index-expression"));
                }
                if let Some(c) = eval_const_i64(idx, &self.consts) {
                    let max = match &bt {
                        GlslType::Array(_, n) => Some(i64::from(*n)),
                        GlslType::Vec(n) | GlslType::IVec(n) | GlslType::UVec(n) | GlslType::BVec(n) | GlslType::Mat(n, _) => Some(i64::from(*n)),
                        _ => None,
                    };
                    if let Some(m) = max {
                        if c < 0 || c >= m {
                            let label = match &base.kind {
                                GlslExprKind::Ident(n) => format!("'{n}' "),
                                _ => String::new(),
                            };
                            return Err(self.err(idx.span, format!("constant index {c} out of bounds for {label}[0, {m})")));
                        }
                    }
                }
                let elem = match bt {
                    GlslType::Array(e, _) => (*e).clone(),
                    GlslType::Vec(_) => GlslType::Float,
                    GlslType::IVec(_) => GlslType::Int,
                    GlslType::UVec(_) => GlslType::Uint,
                    GlslType::BVec(_) => GlslType::Bool,
                    GlslType::Mat(_, r) => GlslType::Vec(r),
                    _ => return Err(self.err(base.span, "cannot index non-indexable type")),
                };
                ExprVal { ty: Some(elem), writable: bv.writable }
            }
            GlslExprKind::Field(base, field) => self.check_field(base, field, expr.span)?,
            GlslExprKind::MethodCall { receiver, method, args } => {
                let rv = self.check_expr(receiver)?;
                let rt = self.require_member_type(&rv, receiver.span)?;
                if method == "length" && args.is_empty() && self.es3() && matches!(rt, GlslType::Array(..)) {
                    ExprVal { ty: Some(GlslType::Int), writable: false }
                } else {
                    return Err(self.err(expr.span, format!("unknown method '.{method}'")));
                }
            }
            GlslExprKind::Call { callee, args } => self.check_call(callee, args, expr.span)?,
            GlslExprKind::ArrayCtor { elem, len, args } => self.check_array_ctor(elem, len.as_deref(), args, expr.span)?,
        };
        Ok(val)
    }

    fn check_unary(&mut self, op: GlslUnaryOp, inner: &GlslExpr, span: Span) -> Result<ExprVal, GpuError> {
        let iv = self.check_expr(inner)?;
        let ty = self.require_type(&iv, inner.span)?;
        let numeric = matches!(ty, GlslType::Int | GlslType::Uint | GlslType::Float
            | GlslType::Vec(_) | GlslType::IVec(_) | GlslType::UVec(_) | GlslType::Mat(..));
        match op {
            GlslUnaryOp::Pos | GlslUnaryOp::Neg => {
                if !numeric { return Err(self.err(span, "unary +/- requires numeric type")); }
                Ok(ExprVal { ty: Some(ty), writable: false })
            }
            GlslUnaryOp::Not => {
                if ty != GlslType::Bool { return Err(self.err(span, "logical '!' requires bool")); }
                Ok(ExprVal { ty: Some(GlslType::Bool), writable: false })
            }
            GlslUnaryOp::BitNot => {
                if !self.es3() { return Err(self.err(span, "bitwise '~' requires #version 300 es")); }
                if !matches!(ty, GlslType::Int | GlslType::Uint | GlslType::IVec(_) | GlslType::UVec(_)) {
                    return Err(self.err(span, "bitwise '~' requires integer type"));
                }
                Ok(ExprVal { ty: Some(ty), writable: false })
            }
            GlslUnaryOp::PreInc | GlslUnaryOp::PreDec | GlslUnaryOp::PostInc | GlslUnaryOp::PostDec => {
                if !numeric { return Err(self.err(span, "++/-- requires numeric type")); }
                if !iv.writable {
                    return Err(self.err(span, "++/-- requires assignable lvalue"));
                }
                Ok(ExprVal { ty: Some(ty), writable: false })
            }
        }
    }

    fn binop_result(&self, op: GlslBinOp, lt: &GlslType, rt: &GlslType, span: Span) -> Result<GlslType, GpuError> {
        use GlslBinOp::*;
        if lt.is_sampler() || rt.is_sampler() {
            return Err(self.err(span, "operators cannot be applied to samplers"));
        }
        match op {
            And | Or | Xor => {
                if lt == &GlslType::Bool && rt == &GlslType::Bool { Ok(GlslType::Bool) }
                else { Err(self.err(span, "logical operator requires bool operands")) }
            }
            Lt | Le | Gt | Ge => {
                if lt == rt && matches!(lt, GlslType::Int | GlslType::Uint | GlslType::Float) { Ok(GlslType::Bool) }
                else { Err(self.err(span, "relational operator requires matching numeric scalar operands")) }
            }
            Eq | Ne => {
                if lt != rt { return Err(self.err(span, "==/!= operands must have identical types")); }
                if !self.es3() && self.contains_array_or_sampler(lt) {
                    return Err(self.err(span, "==/!= on arrays requires #version 300 es"));
                }
                Ok(GlslType::Bool)
            }
            Rem | BitAnd | BitOr | BitXor => {
                if !self.es3() { return Err(self.err(span, "integer/bitwise operator requires #version 300 es")); }
                self.int_vec_binop(lt, rt, span)
            }
            Shl | Shr => {
                if !self.es3() { return Err(self.err(span, "shift operator requires #version 300 es")); }
                match (lt, rt) {
                    (GlslType::Int | GlslType::Uint, GlslType::Int | GlslType::Uint) => Ok(lt.clone()),
                    (GlslType::IVec(_) | GlslType::UVec(_), GlslType::Int | GlslType::Uint) => Ok(lt.clone()),
                    (GlslType::IVec(n) | GlslType::UVec(n), GlslType::IVec(m) | GlslType::UVec(m)) if n == m => Ok(lt.clone()),
                    _ => Err(self.err(span, "invalid operands for shift operator")),
                }
            }
            Add | Sub | Div | Mul => self.arith_result(op == Mul, lt, rt, span),
        }
    }

    fn int_vec_binop(&self, lt: &GlslType, rt: &GlslType, span: Span) -> Result<GlslType, GpuError> {
        match (lt, rt) {
            (GlslType::Int, GlslType::Int) => Ok(GlslType::Int),
            (GlslType::Uint, GlslType::Uint) => Ok(GlslType::Uint),
            (GlslType::IVec(n), GlslType::IVec(m)) if n == m => Ok(GlslType::IVec(*n)),
            (GlslType::IVec(n), GlslType::Int) | (GlslType::Int, GlslType::IVec(n)) => Ok(GlslType::IVec(*n)),
            (GlslType::UVec(n), GlslType::UVec(m)) if n == m => Ok(GlslType::UVec(*n)),
            (GlslType::UVec(n), GlslType::Uint) | (GlslType::Uint, GlslType::UVec(n)) => Ok(GlslType::UVec(*n)),
            _ => Err(self.err(span, "operator requires matching int/uint scalar or vector operands")),
        }
    }

    fn arith_result(&self, is_mul: bool, lt: &GlslType, rt: &GlslType, span: Span) -> Result<GlslType, GpuError> {
        match (lt, rt) {
            (GlslType::Float, GlslType::Float) => Ok(GlslType::Float),
            (GlslType::Float, GlslType::Vec(n)) | (GlslType::Vec(n), GlslType::Float) => Ok(GlslType::Vec(*n)),
            (GlslType::Vec(n), GlslType::Vec(m)) if n == m => Ok(GlslType::Vec(*n)),
            (GlslType::Float, GlslType::Mat(c, r)) | (GlslType::Mat(c, r), GlslType::Float) => Ok(GlslType::Mat(*c, *r)),
            (GlslType::Mat(c1, r1), GlslType::Mat(c2, r2)) if !is_mul && c1 == c2 && r1 == r2 => Ok(GlslType::Mat(*c1, *r1)),
            (GlslType::Mat(k, r), GlslType::Mat(c, k2)) if is_mul && k == k2 => Ok(GlslType::Mat(*c, *r)),
            (GlslType::Mat(c, r), GlslType::Vec(n)) if is_mul && c == n => Ok(GlslType::Vec(*r)),
            (GlslType::Vec(n), GlslType::Mat(c, r)) if is_mul && r == n => Ok(GlslType::Vec(*c)),
            _ => self.int_vec_binop(lt, rt, span),
        }
    }

    fn check_binary(&mut self, op: GlslBinOp, lhs: &GlslExpr, rhs: &GlslExpr, span: Span) -> Result<ExprVal, GpuError> {
        let lv = self.check_expr(lhs)?;
        let rv = self.check_expr(rhs)?;
        let lt = self.require_type(&lv, lhs.span)?;
        let rt = self.require_type(&rv, rhs.span)?;
        let ty = self.binop_result(op, &lt, &rt, span)?;
        Ok(ExprVal { ty: Some(ty), writable: false })
    }

    fn check_assign(&mut self, op: GlslAssignOp, lhs: &GlslExpr, rhs: &GlslExpr, span: Span) -> Result<ExprVal, GpuError> {
        let lv = self.check_expr(lhs)?;
        if !lv.writable {
            return Err(self.err(lhs.span, "left-hand side of assignment is not a writable lvalue"));
        }
        let lt = self.require_type(&lv, lhs.span)?;
        let rv = self.check_expr(rhs)?;
        let rt = self.require_type(&rv, rhs.span)?;
        if let Some(bop) = op.compound() {
            let res_ty = self.binop_result(bop, &lt, &rt, span)?;
            if res_ty != lt {
                return Err(self.err(span, format!("compound assignment result {:?} does not match {:?}", res_ty, lt)));
            }
        } else {
            self.require_assign_type(&lt, &rv, span)?;
        }
        Ok(ExprVal { ty: Some(lt), writable: false })
    }

    fn check_field(&mut self, base: &GlslExpr, field: &str, span: Span) -> Result<ExprVal, GpuError> {
        let bv = self.check_expr(base)?;
        let bt = self.require_member_type(&bv, base.span)?;
        if let GlslType::Struct(idx) = bt {
            let ft = self.structs[idx].iter().find(|(n, _)| n == field).map(|(_, t)| t.clone())
                .ok_or_else(|| self.err(span, format!("unknown struct field '.{field}'")))?;
            return Ok(ExprVal { ty: Some(ft), writable: bv.writable });
        }
        let (lanes, scalar) = match bt {
            GlslType::Vec(n) => (n, GlslBaseType::Float),
            GlslType::IVec(n) => (n, GlslBaseType::Int),
            GlslType::UVec(n) => (n, GlslBaseType::Uint),
            GlslType::BVec(n) => (n, GlslBaseType::Bool),
            _ => return Err(self.err(span, format!("invalid field selection '.{field}'"))),
        };
        if field.is_empty() || field.len() > 4 {
            return Err(self.err(span, format!("invalid vector swizzle '.{field}'")));
        }
        let mut set_id = None;
        let mut used = [false; 4];
        let mut repeats = false;
        for b in field.bytes() {
            let (s, idx) = match b {
                b'x' => (0, 0), b'y' => (0, 1), b'z' => (0, 2), b'w' => (0, 3),
                b'r' => (1, 0), b'g' => (1, 1), b'b' => (1, 2), b'a' => (1, 3),
                b's' => (2, 0), b't' => (2, 1), b'p' => (2, 2), b'q' => (2, 3),
                _ => return Err(self.err(span, format!("invalid swizzle component in '.{field}'"))),
            };
            if idx >= lanes || set_id.is_some_and(|prev| prev != s) {
                return Err(self.err(span, format!("invalid swizzle '.{field}' for {lanes}-component vector")));
            }
            set_id = Some(s);
            repeats |= std::mem::replace(&mut used[idx as usize], true);
        }
        let out_ty = match (scalar, field.len()) {
            (GlslBaseType::Float, 1) => GlslType::Float, (GlslBaseType::Float, k) => GlslType::Vec(k as u8),
            (GlslBaseType::Int, 1) => GlslType::Int, (GlslBaseType::Int, k) => GlslType::IVec(k as u8),
            (GlslBaseType::Uint, 1) => GlslType::Uint, (GlslBaseType::Uint, k) => GlslType::UVec(k as u8),
            (_, 1) => GlslType::Bool, (_, k) => GlslType::BVec(k as u8),
        };
        Ok(ExprVal { ty: Some(out_ty), writable: bv.writable && !repeats })
    }

    fn check_array_ctor(&mut self, elem: &GlslBaseType, len: Option<&GlslExpr>, args: &[GlslExpr], span: Span) -> Result<ExprVal, GpuError> {
        if !self.es3() { return Err(self.err(span, "array constructors require #version 300 es")); }
        if args.is_empty() { return Err(self.err(span, "array constructor requires at least one argument")); }
        let et = resolve_base_type(elem, &self.struct_map)?;
        let n = if let Some(le) = len {
            eval_const_i64(le, &self.consts).ok_or_else(|| self.err(le.span, "array constructor length must be constant"))? as usize
        } else {
            args.len()
        };
        if n != args.len() {
            return Err(self.err(span, format!("array constructor expected {n} elements, got {}", args.len())));
        }
        for a in args {
            let av = self.check_expr(a)?;
            if self.require_type(&av, a.span)? != et {
                return Err(self.err(a.span, "array constructor element type mismatch"));
            }
        }
        Ok(ExprVal { ty: Some(GlslType::Array(Box::new(et), n as u32)), writable: false })
    }

    fn check_call(&mut self, callee: &str, args: &[GlslExpr], span: Span) -> Result<ExprVal, GpuError> {
        let mut vals = Vec::with_capacity(args.len());
        for a in args { vals.push(self.check_expr(a)?); }
        let mut arg_tys = Vec::with_capacity(vals.len());
        for (a, v) in args.iter().zip(vals.iter()) {
            arg_tys.push(self.require_type(v, a.span)?);
        }
        // Constructor calls: built-in types or struct names
        if let Some(bt) = GlslBaseType::constructor(callee, self.es3()) {
            let target = self.check_type_spec(&GlslTypeSpec { base: bt, array_len: None, unsized_array: false, has_precision: false }, span)?;
            return self.check_ctor(target, &arg_tys, span);
        }
        if let Some(&si) = self.struct_map.get(callee) {
            let fields = self.structs[si].clone();
            if fields.len() != arg_tys.len() || fields.iter().zip(arg_tys.iter()).any(|((_, ft), at)| ft != at) {
                return Err(self.err(span, format!("struct '{callee}' constructor argument mismatch")));
            }
            return Ok(ExprVal { ty: Some(GlslType::Struct(si)), writable: false });
        }
        // User functions
        if let Some(sigs) = self.funcs.get(callee) {
            for sig in sigs.clone() {
                if sig.params.len() == arg_tys.len() && sig.params.iter().zip(arg_tys.iter()).all(|((_, pt), at)| pt == at) {
                    for ((dir, _), (a, v)) in sig.params.iter().zip(args.iter().zip(vals.iter())) {
                        if matches!(dir, GlslParamDir::Out | GlslParamDir::InOut) && !v.writable {
                            return Err(self.err(a.span, "out/inout argument must be a writable lvalue"));
                        }
                    }
                    return Ok(ExprVal { ty: if sig.ret == GlslType::Void { None } else { Some(sig.ret) }, writable: false });
                }
            }
            // ES 1.00 lets a user function overload a built-in, so the built-ins still apply.
            if self.es3() {
                return Err(self.err(span, format!("no overload of '{callee}' takes these argument types")));
            }
        }
        if callee == "modf" && vals.len() == 2 && !vals[1].writable {
            return Err(self.err(args[1].span, "modf out argument must be a writable lvalue"));
        }
        if let Some(off_idx) = crate::glsl_check_builtins::texture_offset_arg_index(callee, args.len()) {
            let off_expr = &args[off_idx];
            let is_const = self.is_const(off_expr);
            if !is_const {
                return Err(self.err(off_expr.span, format!("'{callee}' offset argument must be a constant expression")));
            }
            if let Some(lanes) = crate::glsl_check_reflect::eval_const_ivec(off_expr, &self.consts) {
                if lanes.iter().any(|&v| !(-8..=7).contains(&v)) {
                    return Err(self.err(off_expr.span, format!("'{callee}' offset out of range [-8, 7]")));
                }
            }
        }
        if crate::glsl_raster::is_interpolate_at(callee) && self.interpolates_at() {
            let input = args.first().and_then(crate::glsl_raster::interpolant).filter(|name| {
                let whole = matches!(args[0].kind, GlslExprKind::Ident(_));
                self.decl_storage.get(*name) == Some(&GlslStorage::In)
                    && !self.scopes[1..].iter().any(|s| s.contains_key(*name))
                    && (whole || matches!(self.scopes[0].get(*name), Some(VarInfo { ty: GlslType::Array(..), .. })))
            });
            if input.is_none() {
                return Err(self.err(span, format!("'{callee}' takes a fragment input or an element of an input array")));
            }
        }
        self.check_builtin_call(callee, &arg_tys, span)
    }

    /// Whether the shader can call `interpolateAt*`.
    pub(super) fn interpolates_at(&self) -> bool {
        self.frag() && self.exts.contains("GL_OES_shader_multisample_interpolation")
    }
}
