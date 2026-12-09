#![forbid(unsafe_code)]

//! GLSL expression, constructor, call, and type-coercion lowering for `LowerCtx`.

use makepad_shader::shader_ir::*;
use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_check::{eval_const_i64, resolve_base_type};
use crate::glsl_lower::{glsl_to_ir_ty, FnSig, LowerCtx, VarRef};
use crate::shader_ident_id;

impl<'a, 'b> LowerCtx<'a, 'b> {
    pub(super) fn lower_expr(&mut self, expr: &GlslExpr) -> Result<ExprId, GpuError> {
        match &expr.kind {
            GlslExprKind::BoolLit(b) => Ok(self.f.expr(ExprKind::Lit(IrLit::Bool(*b)), TY_BOOL)),
            GlslExprKind::IntLit(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::I32(*v as i32)), TY_I32)),
            GlslExprKind::UintLit(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::U32(*v as u32)), TY_U32)),
            GlslExprKind::FloatLit(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::F32(*v as f32)), TY_F32)),
            GlslExprKind::Ident(name) => self.lower_ident(name),
            GlslExprKind::Comma(a, b) => {
                let ea = self.lower_expr(a)?;
                if !matches!(self.f.exprs[ea as usize].kind, ExprKind::Nop) {
                    self.stmts.push(Stmt::Expr(ea));
                }
                self.lower_expr(b)
            }
            GlslExprKind::Unary(op, inner) => self.lower_unary(*op, inner),
            GlslExprKind::Binary(op, lhs, rhs) => self.lower_binary(*op, lhs, rhs),
            GlslExprKind::Assign(op, lhs, rhs) => self.lower_assign(*op, lhs, rhs),
            GlslExprKind::Ternary(c, t, f_br) => {
                let ce = self.lower_expr(c)?;
                let ce = self.coerce(ce, TY_BOOL);
                let te = self.lower_expr(t)?;
                let fe = self.lower_expr(f_br)?;
                let ty = self.common_type(self.f.ty_of(te), self.f.ty_of(fe));
                let te = self.coerce(te, ty);
                let fe = self.coerce(fe, ty);
                Ok(self.f.expr(ExprKind::Select(ce, te, fe), ty))
            }
            GlslExprKind::Index(base, idx) => {
                if let GlslExprKind::Ident(n) = &base.kind {
                    if n == "gl_FragData" {
                        let i = eval_const_i64(idx, self.consts).unwrap_or(0).clamp(0, 3) as usize;
                        if let Some((_, g, ty, _)) = self.env.frag_out_globals.get(i) {
                            return Ok(self.f.expr(ExprKind::Global(*g), *ty));
                        }
                    }
                }
                let b = self.lower_expr(base)?;
                let i = self.lower_expr(idx)?;
                let bty = self.f.ty_of(b);
                let elem_ty = match self.m.get(bty).clone() {
                    IrTy::Array(et, _) => et,
                    IrTy::Vec(_, s) => s.ty_id(),
                    IrTy::Mat(_, r) => self.m.vec_ty(r, IrScalar::F32),
                    _ => return Err(GpuError::ShaderCompile("cannot index non-indexable GLSL expression".into())),
                };
                Ok(self.f.expr(ExprKind::Index(b, i), elem_ty))
            }
            GlslExprKind::Field(base, field) => self.lower_field(base, field),
            GlslExprKind::MethodCall { receiver, method, .. } if method == "length" => {
                let r = self.lower_expr(receiver)?;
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
                let et = resolve_base_type(elem, &self.env.checked.struct_map)?;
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
            _ => {}
        }
        if let Some(&(field_idx, ty)) = self.env.loose_map.get(name) {
            let u = self.f.expr(ExprKind::Global(self.env.mp_uni_g), self.env.mp_uni_ty);
            return Ok(self.f.expr(ExprKind::Field(u, field_idx), ty));
        }
        if let Some(&ui) = self.env.ubo_by_inst.get(name) {
            let (g, ty) = self.env.ubo_globals[ui];
            return Ok(self.f.expr(ExprKind::Global(g), ty));
        }
        if let Some(&(ui, fi, ty)) = self.env.ubo_anon_fields.get(name) {
            let (g, sty) = self.env.ubo_globals[ui];
            let base = self.f.expr(ExprKind::Global(g), sty);
            return Ok(self.f.expr(ExprKind::Field(base, fi), ty));
        }
        if let Some(&(g, _, _, ty)) = self.env.sampler_map.get(name) {
            return Ok(self.f.expr(ExprKind::Global(g), ty));
        }
        for (n, g, ty, _) in &self.env.attrib_globals {
            if n == name { return Ok(self.f.expr(ExprKind::Global(*g), *ty)); }
        }
        for (n, g, ty, _, _) in &self.env.varying_globals {
            if n == name { return Ok(self.f.expr(ExprKind::Global(*g), *ty)); }
        }
        for (n, g, ty, _) in &self.env.frag_out_globals {
            if n == name { return Ok(self.f.expr(ExprKind::Global(*g), *ty)); }
        }
        if let Some(&(g, ty)) = self.priv_vars.get(name) {
            return Ok(self.f.expr(ExprKind::Global(g), ty));
        }
        Err(GpuError::ShaderCompile(format!("GLSL undeclared identifier '{name}'")))
    }

    fn lower_field(&mut self, base: &GlslExpr, field: &str) -> Result<ExprId, GpuError> {
        let b = self.lower_expr(base)?;
        let bty = self.f.ty_of(b);
        match self.m.get(bty).clone() {
            IrTy::Vec(_, s) => {
                let (lanes, n) = parse_swizzle(field).ok_or_else(|| {
                    GpuError::ShaderCompile(format!("invalid GLSL vector swizzle '.{field}'"))
                })?;
                let ty = self.m.vec_ty(n, s);
                Ok(self.f.expr(ExprKind::Swizzle(b, lanes, n), ty))
            }
            IrTy::Struct(si) => {
                let fid_target = shader_ident_id(field);
                let fields = &self.m.structs[si as usize].fields;
                let idx = fields.iter().position(|f| f.name == fid_target).ok_or_else(|| {
                    GpuError::ShaderCompile(format!("unknown struct field '.{field}'"))
                })?;
                let fty = fields[idx].ty;
                Ok(self.f.expr(ExprKind::Field(b, idx as u32), fty))
            }
            _ => Err(GpuError::ShaderCompile(format!("cannot access field '.{field}' on non-struct/vector"))),
        }
    }

    fn lower_unary(&mut self, op: GlslUnaryOp, inner: &GlslExpr) -> Result<ExprId, GpuError> {
        let e = self.lower_expr(inner)?;
        let ty = self.f.ty_of(e);
        match op {
            GlslUnaryOp::Pos => Ok(e),
            GlslUnaryOp::Neg => Ok(self.f.expr(ExprKind::Unary(UnOp::Neg, e), ty)),
            GlslUnaryOp::Not => Ok(self.f.expr(ExprKind::Unary(UnOp::Not, e), ty)),
            GlslUnaryOp::BitNot => Ok(self.f.expr(ExprKind::Unary(UnOp::BitNot, e), ty)),
            GlslUnaryOp::PreInc | GlslUnaryOp::PreDec => {
                let one = self.one_lit(ty);
                let bop = if op == GlslUnaryOp::PreInc { BinOp::Add } else { BinOp::Sub };
                self.stmts.push(Stmt::CompoundAssign(e, bop, one));
                Ok(e)
            }
            GlslUnaryOp::PostInc | GlslUnaryOp::PostDec => {
                let tmp = self.f.local(shader_ident_id("post"), 0, ty, false, LocalKind::Temp);
                self.stmts.push(Stmt::Local(tmp, e));
                let one = self.one_lit(ty);
                let bop = if op == GlslUnaryOp::PostInc { BinOp::Add } else { BinOp::Sub };
                self.stmts.push(Stmt::CompoundAssign(e, bop, one));
                Ok(self.f.expr(ExprKind::Local(tmp), ty))
            }
        }
    }

    fn lower_binary(&mut self, op: GlslBinOp, lhs: &GlslExpr, rhs: &GlslExpr) -> Result<ExprId, GpuError> {
        let a = self.lower_expr(lhs)?;
        let b = self.lower_expr(rhs)?;
        let at = self.f.ty_of(a);
        let bt = self.f.ty_of(b);
        let ir_op = match op {
            GlslBinOp::Add => BinOp::Add,
            GlslBinOp::Sub => BinOp::Sub,
            GlslBinOp::Mul => BinOp::Mul,
            GlslBinOp::Div => BinOp::Div,
            GlslBinOp::Rem => BinOp::Rem,
            GlslBinOp::Shl => BinOp::Shl,
            GlslBinOp::Shr => BinOp::Shr,
            GlslBinOp::BitAnd => BinOp::BitAnd,
            GlslBinOp::BitXor => BinOp::BitXor,
            GlslBinOp::BitOr => BinOp::BitOr,
            GlslBinOp::Lt => BinOp::Lt,
            GlslBinOp::Le => BinOp::Le,
            GlslBinOp::Gt => BinOp::Gt,
            GlslBinOp::Ge => BinOp::Ge,
            GlslBinOp::Eq => BinOp::Eq,
            GlslBinOp::Ne => BinOp::Ne,
            GlslBinOp::And => BinOp::LogicAnd,
            GlslBinOp::Or => BinOp::LogicOr,
            GlslBinOp::Xor => BinOp::Ne,
        };
        if ir_op == BinOp::Mul {
            match (self.m.get(at).clone(), self.m.get(bt).clone()) {
                (IrTy::Mat(c, r), IrTy::Vec(_, _)) => {
                    let rt = self.m.vec_ty(r, IrScalar::F32);
                    let vt = self.m.vec_ty(c, IrScalar::F32);
                    let b = self.coerce(b, vt);
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), rt));
                }
                (IrTy::Vec(_, _), IrTy::Mat(c, r)) => {
                    let rt = self.m.vec_ty(c, IrScalar::F32);
                    let vt = self.m.vec_ty(r, IrScalar::F32);
                    let a = self.coerce(a, vt);
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), rt));
                }
                (IrTy::Mat(_, r1), IrTy::Mat(c2, _)) => {
                    let rt = self.m.ty(IrTy::Mat(c2, r1));
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), rt));
                }
                (IrTy::Mat(..), IrTy::Scalar(_)) => {
                    let b = self.coerce(b, TY_F32);
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), at));
                }
                (IrTy::Scalar(_), IrTy::Mat(..)) => {
                    let a = self.coerce(a, TY_F32);
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), bt));
                }
                _ => {}
            }
        }
        if matches!(ir_op, BinOp::Eq | BinOp::Ne) && matches!(self.m.get(at), IrTy::Vec(..)) {
            let cmp_ty = self.m.with_scalar(at, IrScalar::Bool);
            let b = self.coerce(b, at);
            let cmp = self.f.expr(ExprKind::Binary(ir_op, a, b), cmp_ty);
            let lanes = self.m.lanes(at);
            return Ok(self.reduce_bvec(cmp, lanes, ir_op == BinOp::Eq));
        }
        let target = self.common_type(at, bt);
        let (a, b) = if matches!(ir_op, BinOp::Shl | BinOp::Shr) {
            (a, b)
        } else {
            (self.coerce(a, target), self.coerce(b, target))
        };
        let res_ty = if ir_op.is_compare() || matches!(ir_op, BinOp::LogicAnd | BinOp::LogicOr) {
            TY_BOOL
        } else {
            target
        };
        Ok(self.f.expr(ExprKind::Binary(ir_op, a, b), res_ty))
    }

    fn lower_assign(&mut self, op: GlslAssignOp, lhs: &GlslExpr, rhs: &GlslExpr) -> Result<ExprId, GpuError> {
        let p = self.lower_expr(lhs)?;
        let pt = self.f.ty_of(p);
        let v = self.lower_expr(rhs)?;
        if op == GlslAssignOp::Assign {
            let v = self.coerce(v, pt);
            self.stmts.push(Stmt::Assign(p, v));
            return Ok(p);
        }
        let bop = match op {
            GlslAssignOp::Add => BinOp::Add,
            GlslAssignOp::Sub => BinOp::Sub,
            GlslAssignOp::Mul => BinOp::Mul,
            GlslAssignOp::Div => BinOp::Div,
            GlslAssignOp::Rem => BinOp::Rem,
            GlslAssignOp::BitAnd => BinOp::BitAnd,
            GlslAssignOp::BitOr => BinOp::BitOr,
            GlslAssignOp::BitXor => BinOp::BitXor,
            GlslAssignOp::Shl => BinOp::Shl,
            GlslAssignOp::Shr => BinOp::Shr,
            GlslAssignOp::Assign => unreachable!(),
        };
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
        if let Some(bt) = GlslBaseType::from_builtin_name(callee) {
            let gty = resolve_base_type(&bt, &self.env.checked.struct_map)?;
            let ty = glsl_to_ir_ty(self.m, &gty, &self.env.struct_tys);
            return self.lower_ctor(ty, args);
        }
        if let Some(&si) = self.env.checked.struct_map.get(callee) {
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
            for a in args {
                eval_args.push(self.lower_expr(a)?);
            }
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
            for ((pt, inout), ae) in best.params.iter().zip(eval_args) {
                if *inout {
                    call_args.push(self.f.expr(ExprKind::AddrOf(ae), *pt));
                } else {
                    call_args.push(self.coerce(ae, *pt));
                }
            }
            return Ok(self.f.expr(ExprKind::Call(best.id, call_args), best.ret));
        }

        self.lower_builtin(callee, args)
    }

    fn lower_ctor(&mut self, ty: TyId, args: &[GlslExpr]) -> Result<ExprId, GpuError> {
        let mut ir_args = Vec::with_capacity(args.len());
        for a in args {
            ir_args.push(self.lower_expr(a)?);
        }
        match self.m.get(ty).clone() {
            IrTy::Scalar(_) => {
                let a = ir_args.first().copied().unwrap_or_else(|| self.zero_lit(ty));
                Ok(self.f.expr(ExprKind::Convert(a), ty))
            }
            IrTy::Vec(n, s) => {
                let st = s.ty_id();
                if ir_args.len() == 1 {
                    let at = self.f.ty_of(ir_args[0]);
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
                let mut flat = Vec::new();
                for a in ir_args {
                    let at = self.f.ty_of(a);
                    let lanes = self.m.lanes(at);
                    if lanes <= 1 {
                        flat.push(self.coerce(a, st));
                    } else {
                        let as_s = self.m.scalar_of(at).unwrap_or(s);
                        for k in 0..lanes {
                            let c = self.f.expr(ExprKind::Swizzle(a, [k as u8, 0, 0, 0], 1), as_s.ty_id());
                            flat.push(self.coerce(c, st));
                        }
                    }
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
                                    let cidx = self.f.expr(ExprKind::Lit(IrLit::U32(ci as u32)), TY_U32);
                                    let in_col = self.m.vec_ty(ar, IrScalar::F32);
                                    let col = self.f.expr(ExprKind::Index(ir_args[0], cidx), in_col);
                                    elems.push(self.f.expr(ExprKind::Swizzle(col, [ri, 0, 0, 0], 1), TY_F32));
                                } else {
                                    elems.push(self.f.expr(ExprKind::Lit(IrLit::F32(if ci == ri { 1.0 } else { 0.0 })), TY_F32));
                                }
                            }
                            cols.push(self.f.expr(ExprKind::Construct(elems), col_ty));
                        }
                        return Ok(self.f.expr(ExprKind::Construct(cols), ty));
                    }
                    let d = self.coerce(ir_args[0], TY_F32);
                    let z = self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
                    let mut cols = Vec::with_capacity(c as usize);
                    for ci in 0..c {
                        let elems: Vec<ExprId> = (0..r).map(|ri| if ci == ri { d } else { z }).collect();
                        cols.push(self.f.expr(ExprKind::Construct(elems), col_ty));
                    }
                    return Ok(self.f.expr(ExprKind::Construct(cols), ty));
                }
                let mut flat = Vec::new();
                for a in ir_args {
                    let at = self.f.ty_of(a);
                    let lanes = self.m.lanes(at);
                    if lanes <= 1 {
                        flat.push(self.coerce(a, TY_F32));
                    } else {
                        let as_s = self.m.scalar_of(at).unwrap_or(IrScalar::F32);
                        for k in 0..lanes {
                            let comp = self.f.expr(ExprKind::Swizzle(a, [k as u8, 0, 0, 0], 1), as_s.ty_id());
                            flat.push(self.coerce(comp, TY_F32));
                        }
                    }
                }
                let mut cols = Vec::with_capacity(c as usize);
                for ci in 0..c as usize {
                    let mut elems = Vec::with_capacity(r as usize);
                    for ri in 0..r as usize {
                        let idx = ci * r as usize + ri;
                        elems.push(flat.get(idx).copied().unwrap_or_else(|| self.zero_lit(TY_F32)));
                    }
                    cols.push(self.f.expr(ExprKind::Construct(elems), col_ty));
                }
                Ok(self.f.expr(ExprKind::Construct(cols), ty))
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
}

fn parse_swizzle(s: &str) -> Option<([u8; 4], u8)> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 4 {
        return None;
    }
    let mut lanes = [0u8; 4];
    for (i, &c) in b.iter().enumerate() {
        lanes[i] = match c {
            b'x' | b'r' | b's' => 0,
            b'y' | b'g' | b't' => 1,
            b'z' | b'b' | b'p' => 2,
            b'w' | b'a' | b'q' => 3,
            _ => return None,
        };
    }
    Some((lanes, b.len() as u8))
}
