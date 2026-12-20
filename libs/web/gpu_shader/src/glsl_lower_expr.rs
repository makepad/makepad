#![forbid(unsafe_code)]

//! GLSL expression, constructor, call, and type-coercion lowering for `LowerCtx`.

use makepad_shader::shader_ir::*;
use makepad_web_types::{GpuError, WebGlShaderVersion};

use crate::glsl_ast::*;
use crate::glsl_check::{eval_const_i64, resolve_base_type, std140_layout, GlslType};
use crate::glsl_lower::{glsl_to_ir_ty, FnSig, LowerCtx, StageGlobal, VarRef};
use crate::glsl_lower_ubo::{
    ast_has_effects, clamp_ubo_index, load_mp_rt, load_std140_value, validate_ubo_steps,
    UboLocation, UboStep,
};
use crate::shader_ident_id;

impl<'a, 'b> LowerCtx<'a, 'b> {
    fn try_ubo_path(&mut self, expr: &GlslExpr) -> Result<Option<UboLocation>, GpuError> {
        let mut steps = Vec::new();
        let mut cur = expr;
        loop {
            match &cur.kind {
                GlslExprKind::Field(base, field) => {
                    steps.push(UboStep::Field(field));
                    cur = base;
                }
                GlslExprKind::Index(base, idx) => {
                    steps.push(UboStep::Index(idx));
                    cur = base;
                }
                GlslExprKind::Ident(name) => {
                    if self.lookup_var(name).is_some() {
                        return Ok(None);
                    }
                    let globals = self.globals;
                    let (mut loc, mut ubo_idx) = if let (Some(arr_ty), Some(StageGlobal::Loose(off, ty))) = (self.env.mp_arr_ty, globals.get(name)) {
                        (UboLocation {
                            global: self.env.mp_uni_g, ubo_ty: self.env.mp_uni_ty, arr_ty,
                            chunk_base: off / 16, chunk_dyn: None, byte_rem: off % 16, ty: ty.clone(), row_major: false,
                        }, None)
                    } else if let Some(&StageGlobal::Block(ui)) = globals.get(name) {
                        let ui = match self.env.checked.ubos[ui].array_elem {
                            Some((_, len)) => {
                                let elem = match steps.pop() {
                                    Some(UboStep::Index(idx)) => self.const_index(idx).filter(|i| (0..len as i64).contains(i)),
                                    _ => None,
                                };
                                let Some(elem) = elem else {
                                    return Err(GpuError::ShaderCompile(format!(
                                        "uniform block array '{name}' takes a constant index below {len}"
                                    )));
                                };
                                ui + elem as usize
                            }
                            None => ui,
                        };
                        let (g, sty, arr_ty) = self.env.ubo_globals[ui];
                        let si = self.env.checked.ubos[ui].struct_idx;
                        (UboLocation {
                            global: g, ubo_ty: sty, arr_ty,
                            chunk_base: 0, chunk_dyn: None, byte_rem: 0, ty: GlslType::Struct(si), row_major: false,
                        }, Some(ui))
                    } else if let Some(&StageGlobal::BlockField(ui, off, ref ty, row_major)) = globals.get(name) {
                        let (g, sty, arr_ty) = self.env.ubo_globals[ui];
                        (UboLocation {
                            global: g, ubo_ty: sty, arr_ty,
                            chunk_base: off / 16, chunk_dyn: None, byte_rem: off % 16, ty: ty.clone(), row_major,
                        }, None)
                    } else {
                        return Ok(None);
                    };
                    if !validate_ubo_steps(self.env, &steps, loc.ty.clone(), loc.row_major, ubo_idx)? {
                        return Ok(None);
                    }
                    for step in steps.into_iter().rev() {
                        match step {
                            UboStep::Field(field) => {
                                let GlslType::Struct(si) = loc.ty else { return Ok(None); };
                                let mut off = 0u32;
                                let mut found = None;
                                let mut field_rm = false;
                                if let Some(ui) = ubo_idx.take() {
                                    for (fname, fty, foff, rm) in &self.env.checked.ubos[ui].fields {
                                        if fname == field {
                                            loc.chunk_base = foff / 16;
                                            loc.byte_rem = foff % 16;
                                            found = Some(fty.clone());
                                            field_rm = *rm;
                                            break;
                                        }
                                    }
                                } else {
                                    for (fname, fty) in &self.env.checked.structs[si].fields {
                                        let (fs, fa) = std140_layout(fty, &self.env.checked.structs);
                                        off = round_up(off, fa);
                                        if fname == field {
                                            let total_rem = loc.byte_rem + off;
                                            loc.chunk_base += total_rem / 16;
                                            loc.byte_rem = total_rem % 16;
                                            found = Some(fty.clone());
                                            break;
                                        }
                                        off += fs;
                                    }
                                }
                                let Some(fty) = found else {
                                    return Err(GpuError::ShaderCompile(format!("unknown uniform struct field '.{field}'")));
                                };
                                loc.ty = fty;
                                loc.row_major = field_rm;
                            }
                            UboStep::Index(idx) => {
                                let (stride_chunks, max_idx, elem_ty) = match &loc.ty {
                                    GlslType::Array(elem, count) => {
                                        let (es, ea) = std140_layout(elem, &self.env.checked.structs);
                                        (round_up(es, ea.max(16)) / 16, count.saturating_sub(1), (**elem).clone())
                                    }
                                    GlslType::Mat(..) if loc.row_major => return Ok(None),
                                    GlslType::Mat(cols, rows) => (1, (*cols as u32).saturating_sub(1), GlslType::Vec(*rows)),
                                    _ => return Ok(None),
                                };
                                let iv = self.lower_expr(idx)?;
                                match self.f.exprs[iv as usize].kind {
                                    ExprKind::Lit(IrLit::I32(c)) => loc.chunk_base += (c.max(0) as u32).min(max_idx) * stride_chunks,
                                    ExprKind::Lit(IrLit::U32(c)) => loc.chunk_base += c.min(max_idx) * stride_chunks,
                                    _ => {
                                        let delta = clamp_ubo_index(self.f, iv, max_idx, stride_chunks);
                                        loc.chunk_dyn = Some(match loc.chunk_dyn {
                                            None => delta,
                                            Some(prev) => self.f.expr(ExprKind::Binary(BinOp::Add, prev, delta), TY_U32),
                                        });
                                    }
                                }
                                loc.byte_rem = 0;
                                loc.ty = elem_ty;
                            }
                        }
                    }
                    loc.ty = self.own_type(loc.ty);
                    return Ok(Some(loc));
                }
                _ => return Ok(None),
            }
        }
    }

    pub(super) fn lower_expr(&mut self, expr: &GlslExpr) -> Result<ExprId, GpuError> {
        if matches!(expr.kind, GlslExprKind::Ident(_) | GlslExprKind::Field(..) | GlslExprKind::Index(..)) {
            if let Some(loc) = self.try_ubo_path(expr)? {
                return load_std140_value(self.m, self.f, self.env, &loc, self.budget);
            }
        }
        match &expr.kind {
            GlslExprKind::BoolLit(b) => Ok(self.f.expr(ExprKind::Lit(IrLit::Bool(*b)), TY_BOOL)),
            GlslExprKind::IntLit(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::I32(*v as i32)), TY_I32)),
            GlslExprKind::UintLit(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::U32(*v as u32)), TY_U32)),
            GlslExprKind::FloatLit(v) => Ok(self.float_literal(*v as f32)),
            GlslExprKind::Ident(name) => self.lower_ident(name),
            GlslExprKind::Comma(a, b) => {
                let ea = self.lower_expr(a)?;
                self.discard_value(ea);
                self.lower_expr(b)
            }
            GlslExprKind::Unary(op, inner) => self.lower_unary(*op, inner),
            GlslExprKind::Binary(op, lhs, rhs) => self.lower_binary(*op, lhs, rhs),
            GlslExprKind::Assign(op, lhs, rhs) => self.lower_assign(*op, lhs, rhs),
            GlslExprKind::Ternary(c, t, f_br) => {
                let ce = self.lower_expr(c)?;
                let ce = self.coerce(ce, TY_BOOL);
                let saved = std::mem::take(&mut self.stmts);
                let te = self.lower_expr(t)?;
                let mut t_stmts = std::mem::take(&mut self.stmts);
                let fe = self.lower_expr(f_br)?;
                let mut f_stmts = std::mem::replace(&mut self.stmts, saved);
                let ty = self.common_type(self.f.ty_of(te), self.f.ty_of(fe));
                let te = self.coerce(te, ty);
                let fe = self.coerce(fe, ty);
                if t_stmts.is_empty() && f_stmts.is_empty() && !ast_has_effects(t) && !ast_has_effects(f_br) {
                    Ok(self.f.expr(ExprKind::Select(ce, te, fe), ty))
                } else {
                    let res = self.f.local(shader_ident_id("tern"), 0, ty, true, LocalKind::Temp);
                    let z = self.zero_lit(ty);
                    self.stmts.push(Stmt::Local(res, z));
                    let tr = self.f.expr(ExprKind::Local(res), ty);
                    t_stmts.push(Stmt::Assign(tr, te));
                    let fr = self.f.expr(ExprKind::Local(res), ty);
                    f_stmts.push(Stmt::Assign(fr, fe));
                    self.stmts.push(Stmt::If(ce, t_stmts, f_stmts));
                    Ok(self.f.expr(ExprKind::Local(res), ty))
                }
            }
            GlslExprKind::Index(base, idx) => {
                let mut b = self.lower_expr(base)?;
                if matches!(self.f.exprs[b as usize].kind, ExprKind::Construct(..) | ExprKind::Call(..)) {
                    let bt = self.f.ty_of(b);
                    let tmp = self.f.local(shader_ident_id("idx_b"), 0, bt, false, LocalKind::Temp);
                    self.stmts.push(Stmt::Local(tmp, b));
                    b = self.f.expr(ExprKind::Local(tmp), bt);
                }
                let i = self.lower_expr(idx)?;
                let elem_ty = self.indexed_type(b)?;
                Ok(self.f.expr(ExprKind::Index(b, i), elem_ty))
            }
            GlslExprKind::Field(base, field) => {
                let b = self.lower_expr(base)?;
                crate::lower::field::<true>(self.m, self.f, b, field)
            }
            GlslExprKind::MethodCall { receiver, method, .. } if method == "length" => {
                if let Some(loc) = self.try_ubo_path(receiver)? {
                    let len = match loc.ty {
                        GlslType::Array(_, n) => n as i32,
                        GlslType::Vec(n) | GlslType::IVec(n) | GlslType::UVec(n) | GlslType::BVec(n) => n as i32,
                        GlslType::Mat(c, _) => c as i32,
                        _ => 1,
                    };
                    return Ok(self.f.expr(ExprKind::Lit(IrLit::I32(len)), TY_I32));
                }
                let r = self.lower_expr(receiver)?;
                if matches!(self.f.exprs[r as usize].kind, ExprKind::Call(..)) {
                    self.stmts.push(Stmt::Expr(r));
                }
                let len = match self.m.get(self.f.ty_of(r)) {
                    IrTy::Array(_, n) => *n as i32,
                    IrTy::Vec(n, _) => *n as i32,
                    IrTy::Mat(c, _) => *c as i32,
                    _ => 1,
                };
                Ok(self.f.expr(ExprKind::Lit(IrLit::I32(len)), TY_I32))
            }
            GlslExprKind::MethodCall { method, .. } => {
                Err(GpuError::ShaderCompile(format!("unsupported GLSL method '.{method}()'")))
            }
            GlslExprKind::ArrayCtor { elem, len, args } => {
                let et = resolve_base_type(elem, self.struct_map())?;
                let elem_ty = glsl_to_ir_ty(self.m, &et, &self.env.struct_tys);
                let count = match len {
                    Some(le) => eval_const_i64(le, self.consts).unwrap_or(args.len() as i64).max(1) as u32,
                    None => args.len().max(1) as u32,
                };
                let arr_ty = self.m.ty(IrTy::Array(elem_ty, count));
                let mut ir_args = Vec::with_capacity(args.len());
                for a in args {
                    let e = self.lower_expr(a)?;
                    ir_args.push(self.coerce(e, elem_ty));
                }
                Ok(self.f.expr(ExprKind::Construct(ir_args), arr_ty))
            }
            GlslExprKind::Call { callee, args } => self.lower_call(callee, args),
        }
    }

    fn lower_ident(&mut self, name: &str) -> Result<ExprId, GpuError> {
        if let Some(v) = self.lookup_var(name) {
            return Ok(match v {
                VarRef::Local(id, ty) => self.f.expr(ExprKind::Local(id), ty),
                VarRef::Param(idx, ty, false) => self.f.expr(ExprKind::Param(idx), ty),
                VarRef::Param(idx, ty, true) => {
                    let p = self.f.expr(ExprKind::Param(idx), ty);
                    self.f.expr(ExprKind::Deref(p), ty)
                }
            });
        }
        match name {
            "gl_Position" => return Ok(self.f.expr(ExprKind::Global(self.env.vtx_pos_g), self.env.vec4f)),
            "gl_FragCoord" => return Ok(self.f.expr(ExprKind::Global(self.env.frag_pos_g), self.env.vec4f)),
            "gl_FrontFacing" => {
                if let Some(g) = self.env.front_facing_g {
                    return Ok(self.f.expr(ExprKind::Global(g), TY_BOOL));
                }
                return Ok(self.f.expr(ExprKind::Lit(IrLit::Bool(true)), TY_BOOL));
            }
            "gl_PointSize" => {
                if let Some(g) = self.env.point_size_g {
                    return Ok(self.f.expr(ExprKind::Global(g), TY_F32));
                }
                return Ok(self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32));
            }
            "gl_PointCoord" => {
                if let Some(g) = self.env.point_coord_g {
                    return Ok(self.f.expr(ExprKind::Global(g), self.env.vec2f));
                }
                let z = self.f.expr(ExprKind::Lit(IrLit::F32(0.5)), TY_F32);
                return Ok(self.f.expr(ExprKind::Construct(vec![z, z]), self.env.vec2f));
            }
            "gl_FragDepth" | "gl_FragDepthEXT" => {
                if let Some(g) = self.env.frag_depth_g {
                    return Ok(self.f.expr(ExprKind::Global(g), TY_F32));
                }
            }
            "gl_DrawID" => {
                let uni = self.f.expr(ExprKind::Global(self.env.mp_uni_g), self.env.mp_uni_ty);
                return Ok(self.f.expr(ExprKind::Field(uni, self.env.draw_id_idx), TY_I32));
            }
            "gl_VertexID" => {
                if let Some(g) = self.env.vertex_id_g {
                    return Ok(self.f.expr(ExprKind::Global(g), TY_I32));
                }
                return Ok(self.f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32));
            }
            "gl_InstanceID" => {
                if let Some(g) = self.env.instance_id_g {
                    return Ok(self.f.expr(ExprKind::Global(g), TY_I32));
                }
                return Ok(self.f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32));
            }
            "gl_FragColor" => {
                if let Some((_, g, ty, _)) = self.env.frag_out_globals.first() {
                    return Ok(self.f.expr(ExprKind::Global(*g), *ty));
                }
            }
            "gl_DepthRange" => {
                if let Some(dr_ty) = self.env.depth_range_ty {
                    let rt = load_mp_rt(self.f, self.env);
                    let near = self.f.expr(ExprKind::Swizzle(rt, [2, 0, 0, 0], 1), TY_F32);
                    let far = self.f.expr(ExprKind::Swizzle(rt, [3, 0, 0, 0], 1), TY_F32);
                    let diff = self.f.expr(ExprKind::Binary(BinOp::Sub, far, near), TY_F32);
                    return Ok(self.f.expr(ExprKind::Construct(vec![near, far, diff]), dr_ty));
                }
            }
            _ => {}
        }
        let es3 = self.env.checked.version == WebGlShaderVersion::Es300;
        let draw_buffers = self.stage == GlslStage::Fragment && self.env.checked.fs_draw_buffers_ext;
        if let Some(value) = crate::glsl_keywords::builtin_int_const(name, es3, draw_buffers) {
            return Ok(self.f.expr(ExprKind::Lit(IrLit::I32(value as i32)), TY_I32));
        }
        match self.globals.get(name) {
            Some(&StageGlobal::Var(g, ty)) => return Ok(self.f.expr(ExprKind::Global(g), ty)),
            Some(StageGlobal::Sampler) => {
                if let Some(&(g, _, _, ty)) = self.env.sampler_map.get(name) {
                    return Ok(self.f.expr(ExprKind::Global(g), ty));
                }
            }
            _ => {}
        }
        Err(GpuError::ShaderCompile(format!("GLSL undeclared identifier '{name}'")))
    }

    fn indexed_type(&mut self, base: ExprId) -> Result<TyId, GpuError> {
        crate::lower::indexed_type(self.m, self.f.ty_of(base)).map(|(elem, _)| elem)
            .ok_or_else(|| GpuError::ShaderCompile("cannot index non-indexable GLSL expression".into()))
    }

    pub(super) fn lower_lvalue_once(&mut self, expr: &GlslExpr) -> Result<ExprId, GpuError> {
        match &expr.kind {
            GlslExprKind::Index(base, idx) => {
                let b = self.lower_lvalue_once(base)?;
                let i = self.lower_expr(idx)?;
                let it = self.f.ty_of(i);
                let iv = if matches!(self.f.exprs[i as usize].kind, ExprKind::Lit(_) | ExprKind::Local(_) | ExprKind::Param(_)) {
                    i
                } else {
                    let tmp = self.f.local(shader_ident_id("lv_i"), 0, it, false, LocalKind::Temp);
                    self.stmts.push(Stmt::Local(tmp, i));
                    self.f.expr(ExprKind::Local(tmp), it)
                };
                let elem_ty = self.indexed_type(b)?;
                // A shuffled vector is a value, so writing through it would
                // modify a temporary. Remap the index onto the original place.
                let (base, index) = if let ExprKind::Swizzle(base, lanes, n) = self.f.exprs[b as usize].kind {
                    let indices = lanes[..n as usize].iter().map(|&lane| {
                        self.f.expr(ExprKind::Lit(IrLit::U32(u32::from(lane))), TY_U32)
                    }).collect();
                    let map = self.f.expr(ExprKind::Construct(indices), self.m.vec_ty(n, IrScalar::U32));
                    (base, self.f.expr(ExprKind::Index(map, iv), TY_U32))
                } else {
                    (b, iv)
                };
                Ok(self.f.expr(ExprKind::Index(base, index), elem_ty))
            }
            GlslExprKind::Field(base, field) => {
                let b = self.lower_lvalue_once(base)?;
                crate::lower::field::<true>(self.m, self.f, b, field)
            }
            _ => self.lower_expr(expr),
        }
    }

    pub(super) fn float_literal(&mut self, value: f32) -> ExprId {
        if value.is_infinite() || value.to_bits() == (-0.0f32).to_bits() {
            // Preserve the sign and representation without floating-point operations.
            let bits = self.f.expr(ExprKind::Lit(IrLit::U32(value.to_bits())), TY_U32);
            self.f.expr(ExprKind::Bitcast(bits), TY_F32)
        } else {
            self.f.expr(ExprKind::Lit(IrLit::F32(value)), TY_F32)
        }
    }

    fn lower_unary(&mut self, op: GlslUnaryOp, inner: &GlslExpr) -> Result<ExprId, GpuError> {
        if let (GlslUnaryOp::Neg, GlslExprKind::FloatLit(v)) = (op, &inner.kind) {
            return Ok(self.float_literal(-(*v as f32)));
        }
        if matches!(op, GlslUnaryOp::PreInc | GlslUnaryOp::PreDec | GlslUnaryOp::PostInc | GlslUnaryOp::PostDec) {
            let e = self.lower_lvalue_once(inner)?;
            let ty = self.f.ty_of(e);
            let one = self.one_lit(ty);
            let bop = if matches!(op, GlslUnaryOp::PreInc | GlslUnaryOp::PostInc) { BinOp::Add } else { BinOp::Sub };
            return match op {
                GlslUnaryOp::PreInc | GlslUnaryOp::PreDec => {
                    self.stmts.push(Stmt::CompoundAssign(e, bop, one));
                    Ok(e)
                }
                _ => {
                    let tmp = self.f.local(shader_ident_id("post"), 0, ty, false, LocalKind::Temp);
                    self.stmts.push(Stmt::Local(tmp, e));
                    self.stmts.push(Stmt::CompoundAssign(e, bop, one));
                    Ok(self.f.expr(ExprKind::Local(tmp), ty))
                }
            };
        }
        let e = self.lower_expr(inner)?;
        let ty = self.f.ty_of(e);
        match op {
            GlslUnaryOp::Pos => Ok(e),
            GlslUnaryOp::Neg => Ok(self.f.expr(ExprKind::Unary(UnOp::Neg, e), ty)),
            GlslUnaryOp::Not => Ok(self.f.expr(ExprKind::Unary(UnOp::Not, e), ty)),
            GlslUnaryOp::BitNot => Ok(self.f.expr(ExprKind::Unary(UnOp::BitNot, e), ty)),
            _ => unreachable!(),
        }
    }

    fn lower_binary(&mut self, op: GlslBinOp, lhs: &GlslExpr, rhs: &GlslExpr) -> Result<ExprId, GpuError> {
        if matches!(op, GlslBinOp::And | GlslBinOp::Or) {
            let a = self.lower_expr(lhs)?;
            let a = self.coerce(a, TY_BOOL);
            let saved = std::mem::take(&mut self.stmts);
            let b = self.lower_expr(rhs)?;
            let mut r_stmts = std::mem::replace(&mut self.stmts, saved);
            let b = self.coerce(b, TY_BOOL);
            // Sequence calls and writes on either side. The right operand
            // must observe the left operand's result before being evaluated.
            if r_stmts.is_empty() && !ast_has_effects(lhs) && !ast_has_effects(rhs) {
                let ir_op = if op == GlslBinOp::And { BinOp::LogicAnd } else { BinOp::LogicOr };
                return Ok(self.f.expr(ExprKind::Binary(ir_op, a, b), TY_BOOL));
            }
            let res = self.f.local(shader_ident_id("sc"), 0, TY_BOOL, true, LocalKind::Temp);
            self.stmts.push(Stmt::Local(res, a));
            let cur = self.f.expr(ExprKind::Local(res), TY_BOOL);
            let cond = if op == GlslBinOp::And { cur } else { self.f.expr(ExprKind::Unary(UnOp::Not, cur), TY_BOOL) };
            let dst = self.f.expr(ExprKind::Local(res), TY_BOOL);
            r_stmts.push(Stmt::Assign(dst, b));
            self.stmts.push(Stmt::If(cond, r_stmts, Vec::new()));
            return Ok(self.f.expr(ExprKind::Local(res), TY_BOOL));
        }
        let a = self.lower_expr(lhs)?;
        let b = self.lower_expr(rhs)?;
        let at = self.f.ty_of(a);
        let bt = self.f.ty_of(b);
        let ir_op = op.ir();
        if ir_op == BinOp::Div || (at != bt && matches!(ir_op, BinOp::Add | BinOp::Sub)) {
            if let Some(result) = self.matrix_components(ir_op, a, b) { return Ok(result); }
        }
        if ir_op == BinOp::Mul {
            if let Some((result, left, right)) = crate::matrix::product_types::<true>(self.m, at, bt) {
                let a = left.map_or(a, |ty| self.coerce(a, ty));
                let b = right.map_or(b, |ty| self.coerce(b, ty));
                return Ok(self.f.expr(ExprKind::Binary(ir_op, a, b), result));
            }
        }
        if matches!(ir_op, BinOp::Eq | BinOp::Ne) {
            if matches!(self.m.get(at), IrTy::Vec(..)) {
                let cmp_ty = self.m.with_scalar(at, IrScalar::Bool);
                let b = self.coerce(b, at);
                let cmp = self.f.expr(ExprKind::Binary(ir_op, a, b), cmp_ty);
                let lanes = self.m.lanes(at);
                return Ok(self.reduce_bvec(cmp, lanes, ir_op == BinOp::Eq));
            }
            if matches!(self.m.get(at), IrTy::Array(..) | IrTy::Struct(..) | IrTy::Mat(..)) && at == bt {
                let la = self.f.local(shader_ident_id("eq_l"), 0, at, false, LocalKind::Temp);
                self.stmts.push(Stmt::Local(la, a));
                let lb = self.f.local(shader_ident_id("eq_r"), 0, at, false, LocalKind::Temp);
                self.stmts.push(Stmt::Local(lb, b));
                let ae = self.f.expr(ExprKind::Local(la), at);
                let be = self.f.expr(ExprKind::Local(lb), at);
                return Ok(self.lower_composite_eq(ae, be, at, ir_op == BinOp::Eq));
            }
        }
        if matches!(ir_op, BinOp::Shl | BinOp::Shr) {
            // The shift count never changes the signedness of the result.
            return Ok(self.f.expr(ExprKind::Binary(ir_op, a, b), at));
        }
        let target = self.common_type(at, bt);
        let (a, b) = (self.coerce(a, target), self.coerce(b, target));
        let res_ty = if ir_op.is_compare() || matches!(ir_op, BinOp::LogicAnd | BinOp::LogicOr) {
            TY_BOOL
        } else {
            target
        };
        Ok(self.f.expr(ExprKind::Binary(ir_op, a, b), res_ty))
    }

    fn lower_assign(&mut self, op: GlslAssignOp, lhs: &GlslExpr, rhs: &GlslExpr) -> Result<ExprId, GpuError> {
        let p = self.lower_lvalue_once(lhs)?;
        let pt = self.f.ty_of(p);
        let v = self.lower_expr(rhs)?;
        let Some(binary) = op.compound() else {
            let v = self.coerce(v, pt);
            self.stmts.push(Stmt::Assign(p, v));
            return Ok(p);
        };
        let bop = binary.ir();
        if bop == BinOp::Div || (pt != self.f.ty_of(v) && matches!(bop, BinOp::Add | BinOp::Sub)) {
            if let Some(result) = self.matrix_components(bop, p, v) {
                self.stmts.push(Stmt::Assign(p, result));
                return Ok(p);
            }
        }
        // `a *= m` multiplies with the matrix on the right, spelled out for every backend.
        if bop == BinOp::Mul && matches!(self.m.get(self.f.ty_of(v)), IrTy::Mat(..)) {
            let product = self.f.expr(ExprKind::Binary(BinOp::Mul, p, v), pt);
            self.stmts.push(Stmt::Assign(p, product));
            return Ok(p);
        }
        let v = if bop == BinOp::Mul && matches!(self.m.get(pt), IrTy::Mat(..)) {
            v
        } else if matches!(bop, BinOp::Shl | BinOp::Shr) {
            v
        } else {
            self.coerce(v, pt)
        };
        self.stmts.push(Stmt::CompoundAssign(p, bop, v));
        Ok(p)
    }

    fn lower_call(&mut self, callee: &str, args: &[GlslExpr]) -> Result<ExprId, GpuError> {
        // A user struct or function may carry the name of a type from the other language version.
        let user_named = self.struct_map().contains_key(callee) || self.fn_sigs.iter().any(|s| s.name == callee);
        if let Some(bt) = GlslBaseType::from_builtin_name(callee).filter(|_| !user_named) {
            let gty = resolve_base_type(&bt, self.struct_map())?;
            let ty = glsl_to_ir_ty(self.m, &gty, &self.env.struct_tys);
            return self.lower_ctor(ty, args);
        }
        if let Some(&si) = self.struct_map().get(callee) {
            let ty = self.env.struct_tys[si];
            let mut ir_args = Vec::with_capacity(args.len());
            let f_tys: Vec<TyId> = self.m.structs[si].fields.iter().map(|f| f.ty).collect();
            for (k, a) in args.iter().enumerate() {
                let e = self.lower_expr(a)?;
                let ft = f_tys.get(k).copied().unwrap_or_else(|| self.f.ty_of(e));
                ir_args.push(self.coerce(e, ft));
            }
            return Ok(self.f.expr(ExprKind::Construct(ir_args), ty));
        }

        if let Some(call) = self.lower_sampler_fn_call(callee, args)? {
            return Ok(call);
        }
        let candidates: Vec<FnSig> = self
            .fn_sigs
            .iter()
            .filter(|s| s.name == callee && s.params.len() == args.len())
            .cloned()
            .collect();
        if !candidates.is_empty() {
            let mut eval_args = Vec::with_capacity(args.len());
            for (k, a) in args.iter().enumerate() {
                let may_io = candidates.iter().any(|s| s.params[k].1);
                if may_io {
                    eval_args.push(self.lower_lvalue_once(a)?);
                    continue;
                }
                let mut value = self.lower_expr(a)?;
                // Arguments evaluate left to right: a later one's effects leave this value alone.
                let literal = matches!(self.f.exprs[value as usize].kind, ExprKind::Lit(_));
                if !literal && args[k + 1..].iter().any(ast_has_effects) {
                    let ty = self.f.ty_of(value);
                    let held = self.f.local(shader_ident_id("arg"), 0, ty, false, LocalKind::Temp);
                    self.stmts.push(Stmt::Local(held, value));
                    value = self.f.expr(ExprKind::Local(held), ty);
                }
                eval_args.push(value);
            }
            // A variable passed by reference and again in the same call is copied in and out.
            let roots: Vec<Option<&str>> = args.iter().map(GlslExpr::root_ident).collect();
            let aliased = |k: usize| roots[k].is_some() && roots.iter().enumerate().any(|(j, r)| j != k && *r == roots[k]);
            let best = candidates
                .iter()
                .max_by_key(|sig| {
                    sig.params
                        .iter()
                        .zip(&eval_args)
                        .map(|((pt, _), &ae)| if *pt == self.f.ty_of(ae) { 2 } else { 1 })
                        .sum::<i32>()
                })
                .unwrap();
            let mut call_args = Vec::with_capacity(args.len());
            let mut writebacks = Vec::new();
            for (k, ((pt, inout), ae)) in best.params.iter().zip(eval_args).enumerate() {
                if *inout {
                    let needs_copy = matches!(&self.f.exprs[ae as usize].kind,
                        ExprKind::Index(base, _) if matches!(self.m.get(self.f.ty_of(*base)), IrTy::Vec(..)))
                        || matches!(&self.f.exprs[ae as usize].kind, ExprKind::Swizzle(..))
                        || aliased(k);
                    if needs_copy {
                        let tmp = self.f.local(shader_ident_id("io_t"), 0, *pt, true, LocalKind::Temp);
                        self.stmts.push(Stmt::Local(tmp, ae));
                        let tl = self.f.expr(ExprKind::Local(tmp), *pt);
                        call_args.push(self.f.expr(ExprKind::AddrOf(tl), *pt));
                        writebacks.push((ae, tmp, *pt));
                    } else {
                        call_args.push(self.f.expr(ExprKind::AddrOf(ae), *pt));
                    }
                } else {
                    call_args.push(self.coerce(ae, *pt));
                }
            }
            let call = self.f.expr(ExprKind::Call(best.id, call_args), best.ret);
            if writebacks.is_empty() {
                return Ok(call);
            }
            let res = if best.ret == TY_VOID {
                self.stmts.push(Stmt::Expr(call));
                self.f.expr(ExprKind::Nop, TY_VOID)
            } else {
                let ret_t = self.f.local(shader_ident_id("io_r"), 0, best.ret, false, LocalKind::Temp);
                self.stmts.push(Stmt::Local(ret_t, call));
                self.f.expr(ExprKind::Local(ret_t), best.ret)
            };
            for (dst, tmp, pt) in writebacks {
                let src = self.f.expr(ExprKind::Local(tmp), pt);
                self.stmts.push(Stmt::Assign(dst, src));
            }
            return Ok(res);
        }

        self.lower_builtin(callee, args)
    }

    /// Append the scalar or individual lanes of one constructor argument.
    fn append_lanes(&mut self, flat: &mut Vec<ExprId>, value: ExprId, scalar: IrScalar) {
        let ty = self.f.ty_of(value);
        let lanes = self.m.lanes(ty);
        if lanes <= 1 {
            flat.push(self.coerce(value, scalar.ty_id()));
        } else {
            let from = self.m.scalar_of(ty).unwrap_or(scalar);
            for k in 0..lanes {
                let lane = self.f.expr(ExprKind::Swizzle(value, [k as u8, 0, 0, 0], 1), from.ty_id());
                flat.push(self.coerce(lane, scalar.ty_id()));
            }
        }
    }

    fn lower_ctor(&mut self, ty: TyId, args: &[GlslExpr]) -> Result<ExprId, GpuError> {
        let mut ir_args = Vec::with_capacity(args.len());
        for a in args {
            ir_args.push(self.lower_expr(a)?);
        }
        match self.m.get(ty).clone() {
            IrTy::Scalar(_) => {
                let mut a = ir_args.first().copied().unwrap_or_else(|| self.zero_lit(ty));
                let at = self.f.ty_of(a);
                if matches!(self.m.get(at), IrTy::Mat(..)) {
                    a = crate::matrix::element(self.m, self.f, a, 0, 0);
                } else if self.m.lanes(at) > 1 {
                    let st = self.m.scalar_of(at).unwrap_or(IrScalar::F32).ty_id();
                    a = self.f.expr(ExprKind::Swizzle(a, [0, 0, 0, 0], 1), st);
                }
                Ok(if self.f.ty_of(a) == ty { a } else { self.f.expr(ExprKind::Convert(a), ty) })
            }
            IrTy::Vec(n, s) => {
                let st = s.ty_id();
                if ir_args.len() == 1 {
                    let at = self.f.ty_of(ir_args[0]);
                    if !matches!(self.m.get(at), IrTy::Mat(..)) {
                        if self.m.lanes(at) == 1 {
                            let a = self.coerce(ir_args[0], st);
                            return Ok(self.f.expr(ExprKind::Construct(vec![a]), ty));
                        }
                        if self.m.lanes(at) >= n as u32 {
                            let mut lanes = [0u8; 4];
                            for k in 0..n as usize { lanes[k] = k as u8; }
                            let sw_ty = self.m.vec_ty(n, self.m.scalar_of(at).unwrap_or(s));
                            let sw = self.f.expr(ExprKind::Swizzle(ir_args[0], lanes, n), sw_ty);
                            return Ok(if self.f.ty_of(sw) == ty { sw } else { self.f.expr(ExprKind::Convert(sw), ty) });
                        }
                    }
                }
                let mut flat = Vec::new();
                for a in ir_args {
                    let at = self.f.ty_of(a);
                    if let IrTy::Mat(c, r) = self.m.get(at).clone() {
                        let col_ty = self.m.vec_ty(r, IrScalar::F32);
                        for ci in 0..c as u32 {
                            let cidx = self.f.expr(ExprKind::Lit(IrLit::U32(ci)), TY_U32);
                            let col = self.f.expr(ExprKind::Index(a, cidx), col_ty);
                            for ri in 0..r {
                                let comp = self.f.expr(ExprKind::Swizzle(col, [ri, 0, 0, 0], 1), TY_F32);
                                flat.push(self.coerce(comp, st));
                            }
                        }
                        continue;
                    }
                    self.append_lanes(&mut flat, a, s);
                }
                flat.truncate(n as usize);
                while flat.len() < n as usize {
                    flat.push(self.zero_lit(st));
                }
                Ok(self.f.expr(ExprKind::Construct(flat), ty))
            }
            IrTy::Mat(c, r) => {
                let col_ty = self.m.vec_ty(r, IrScalar::F32);
                if ir_args.len() == 1 {
                    let at = self.f.ty_of(ir_args[0]);
                    if let IrTy::Mat(ac, ar) = self.m.get(at).clone() {
                        let mut cols = Vec::with_capacity(c as usize);
                        for ci in 0..c {
                            let mut elems = Vec::with_capacity(r as usize);
                            for ri in 0..r {
                                if ci < ac && ri < ar {
                                    elems.push(crate::matrix::element(self.m, self.f, ir_args[0], ci, ri));
                                } else {
                                    elems.push(self.f.expr(ExprKind::Lit(IrLit::F32(if ci == ri { 1.0 } else { 0.0 })), TY_F32));
                                }
                            }
                            cols.push(self.f.expr(ExprKind::Construct(elems), col_ty));
                        }
                        return Ok(self.f.expr(ExprKind::Construct(cols), ty));
                    }
                    // One scalar fills the diagonal; one vector fills the columns in order.
                    if self.m.lanes(at) <= 1 {
                        let d = self.coerce(ir_args[0], TY_F32);
                        let z = self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
                        let mut cols = Vec::with_capacity(c as usize);
                        for ci in 0..c {
                            let elems: Vec<ExprId> = (0..r).map(|ri| if ci == ri { d } else { z }).collect();
                            cols.push(self.f.expr(ExprKind::Construct(elems), col_ty));
                        }
                        return Ok(self.f.expr(ExprKind::Construct(cols), ty));
                    }
                }
                let mut flat = Vec::new();
                for a in ir_args {
                    self.append_lanes(&mut flat, a, IrScalar::F32);
                }
                Ok(crate::matrix::from_scalars(self.f, ty, col_ty, c, r, &flat))
            }
            _ => Ok(self.f.expr(ExprKind::Construct(ir_args), ty)),
        }
    }

    pub(super) fn common_type(&mut self, a: TyId, b: TyId) -> TyId {
        if a == b {
            return a;
        }
        let sa = self.m.scalar_of(a);
        let sb = self.m.scalar_of(b);
        let la = self.m.lanes(a);
        let lb = self.m.lanes(b);
        if la >= 1 && lb >= 1 {
            let lanes = la.max(lb) as u8;
            let scalar = match (sa, sb) {
                (Some(IrScalar::F32), _) | (_, Some(IrScalar::F32)) => IrScalar::F32,
                (Some(IrScalar::U32), _) | (_, Some(IrScalar::U32)) => IrScalar::U32,
                (Some(IrScalar::I32), _) | (_, Some(IrScalar::I32)) => IrScalar::I32,
                _ => sa.unwrap_or(IrScalar::F32),
            };
            return self.m.vec_ty(lanes, scalar);
        }
        a
    }

    pub(super) fn coerce(&mut self, e: ExprId, target: TyId) -> ExprId {
        let cur = self.f.ty_of(e);
        if cur == target || target == TY_VOID {
            return e;
        }
        let cl = self.m.lanes(cur);
        let tl = self.m.lanes(target);
        if cl == 1 && tl > 1 {
            let ts = self.m.scalar_of(target).unwrap_or(IrScalar::F32);
            let s = if cur == ts.ty_id() { e } else { self.f.expr(ExprKind::Convert(e), ts.ty_id()) };
            return self.f.expr(ExprKind::Construct(vec![s]), target);
        }
        if cl == tl && cl >= 1 {
            return self.f.expr(ExprKind::Convert(e), target);
        }
        e
    }

    pub(super) fn zero_lit(&mut self, ty: TyId) -> ExprId {
        match self.m.get(ty) {
            IrTy::Scalar(IrScalar::Bool) => self.f.expr(ExprKind::Lit(IrLit::Bool(false)), TY_BOOL),
            IrTy::Scalar(IrScalar::I32) => self.f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32),
            IrTy::Scalar(IrScalar::U32) => self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32),
            IrTy::Scalar(IrScalar::F32) => self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32),
            _ => self.f.expr(ExprKind::Construct(Vec::new()), ty),
        }
    }

    fn one_lit(&mut self, ty: TyId) -> ExprId {
        let one = match self.m.scalar_of(ty) {
            Some(IrScalar::I32) => self.f.expr(ExprKind::Lit(IrLit::I32(1)), TY_I32),
            Some(IrScalar::U32) => self.f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32),
            _ => self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32),
        };
        self.coerce(one, ty)
    }

    fn lower_composite_eq(&mut self, a: ExprId, b: ExprId, ty: TyId, eq: bool) -> ExprId {
        let cmp_op = if eq { BinOp::Eq } else { BinOp::Ne };
        let join_op = if eq { BinOp::LogicAnd } else { BinOp::LogicOr };
        let parts: Vec<ExprId> = match self.m.get(ty).clone() {
            IrTy::Vec(n, _) => {
                let cmp_ty = self.m.with_scalar(ty, IrScalar::Bool);
                let cmp = self.f.expr(ExprKind::Binary(cmp_op, a, b), cmp_ty);
                return self.reduce_bvec(cmp, n as u32, eq);
            }
            IrTy::Mat(c, r) => {
                let col_ty = self.m.vec_ty(r, IrScalar::F32);
                (0..c as u32)
                    .map(|ci| {
                        let k = self.f.expr(ExprKind::Lit(IrLit::U32(ci)), TY_U32);
                        let ac = self.f.expr(ExprKind::Index(a, k), col_ty);
                        let bc = self.f.expr(ExprKind::Index(b, k), col_ty);
                        self.lower_composite_eq(ac, bc, col_ty, eq)
                    })
                    .collect()
            }
            IrTy::Array(et, n) => (0..n)
                .map(|i| {
                    let k = self.f.expr(ExprKind::Lit(IrLit::U32(i)), TY_U32);
                    let ae = self.f.expr(ExprKind::Index(a, k), et);
                    let be = self.f.expr(ExprKind::Index(b, k), et);
                    self.lower_composite_eq(ae, be, et, eq)
                })
                .collect(),
            IrTy::Struct(si) => {
                let ftys: Vec<TyId> = self.m.structs[si as usize].fields.iter().map(|f| f.ty).collect();
                ftys.into_iter()
                    .enumerate()
                    .map(|(fi, fty)| {
                        let af = self.f.expr(ExprKind::Field(a, fi as u32), fty);
                        let bf = self.f.expr(ExprKind::Field(b, fi as u32), fty);
                        self.lower_composite_eq(af, bf, fty, eq)
                    })
                    .collect()
            }
            _ => return self.f.expr(ExprKind::Binary(cmp_op, a, b), TY_BOOL),
        };
        let mut iter = parts.into_iter();
        let Some(mut acc) = iter.next() else {
            return self.f.expr(ExprKind::Lit(IrLit::Bool(eq)), TY_BOOL);
        };
        for p in iter {
            acc = self.f.expr(ExprKind::Binary(join_op, acc, p), TY_BOOL);
        }
        acc
    }
}
