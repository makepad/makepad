#![forbid(unsafe_code)]

//! GLSL builtin functions, texture sampling/fetch, and matrix algebra lowering.

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::GpuError;

use crate::glsl_ast::{GlslExpr, GlslExprKind};
use crate::glsl_check::GlslSamplerKind;
use crate::glsl_lower::LowerCtx;
use crate::shader_ident_id;

impl<'a, 'b> LowerCtx<'a, 'b> {
    pub(super) fn lower_builtin(&mut self, name: &str, args: &[GlslExpr]) -> Result<ExprId, GpuError> {
        if matches!(
            name,
            "texture2D" | "textureCube" | "texture" | "texture2DProj" | "textureProj"
            | "textureLod" | "texture2DLodEXT" | "textureCubeLodEXT" | "texture2DProjLodEXT"
            | "textureGrad" | "texture2DGradEXT" | "textureCubeGradEXT" | "textureOffset"
            | "texelFetch" | "textureSize"
        ) {
            return self.lower_texture_builtin(name, args);
        }
        let mut a = Vec::with_capacity(args.len());
        for arg in args {
            a.push(self.lower_expr(arg)?);
        }
        let t0 = a.first().map(|&e| self.f.ty_of(e)).unwrap_or(TY_F32);

        if name == "dFdx" {
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::Dpdx, vec![a[0]]), t0));
        }
        if name == "dFdy" {
            let dy = self.f.expr(ExprKind::Builtin(Builtin::Dpdy, vec![a[0]]), t0);
            let yf = self.load_rt_x();
            let yf = self.coerce(yf, t0);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, dy, yf), t0));
        }
        if name == "fwidth" {
            let dx = self.f.expr(ExprKind::Builtin(Builtin::Dpdx, vec![a[0]]), t0);
            let adx = self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![dx]), t0);
            let dy = self.f.expr(ExprKind::Builtin(Builtin::Dpdy, vec![a[0]]), t0);
            let ady = self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![dy]), t0);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Add, adx, ady), t0));
        }

        if name == "mod" && a.len() == 2 {
            let ty = self.common_type(t0, self.f.ty_of(a[1]));
            let x = self.coerce(a[0], ty);
            let y = self.coerce(a[1], ty);
            let q = self.f.expr(ExprKind::Binary(BinOp::Div, x, y), ty);
            let fl = self.f.expr(ExprKind::Builtin(Builtin::Floor, vec![q]), ty);
            let prod = self.f.expr(ExprKind::Binary(BinOp::Mul, y, fl), ty);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Sub, x, prod), ty));
        }

        if name == "reflect" && a.len() == 2 {
            let ty = t0;
            let (i, n) = (a[0], self.coerce(a[1], ty));
            let d = self.f.expr(ExprKind::Builtin(Builtin::Dot, vec![n, i]), TY_F32);
            let two = self.f.expr(ExprKind::Lit(IrLit::F32(2.0)), TY_F32);
            let k = self.f.expr(ExprKind::Binary(BinOp::Mul, two, d), TY_F32);
            let kv = self.coerce(k, ty);
            let prod = self.f.expr(ExprKind::Binary(BinOp::Mul, kv, n), ty);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Sub, i, prod), ty));
        }
        if name == "refract" && a.len() == 3 {
            let ty = t0;
            let (i, n, eta) = (a[0], self.coerce(a[1], ty), self.coerce(a[2], TY_F32));
            let ndi = self.f.expr(ExprKind::Builtin(Builtin::Dot, vec![n, i]), TY_F32);
            let one = self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
            let zero = self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
            let eta2 = self.f.expr(ExprKind::Binary(BinOp::Mul, eta, eta), TY_F32);
            let ndi2 = self.f.expr(ExprKind::Binary(BinOp::Mul, ndi, ndi), TY_F32);
            let om = self.f.expr(ExprKind::Binary(BinOp::Sub, one, ndi2), TY_F32);
            let term = self.f.expr(ExprKind::Binary(BinOp::Mul, eta2, om), TY_F32);
            let k = self.f.expr(ExprKind::Binary(BinOp::Sub, one, term), TY_F32);
            let neg = self.f.expr(ExprKind::Binary(BinOp::Lt, k, zero), TY_BOOL);
            let k_clamped = self.f.expr(ExprKind::Builtin(Builtin::Max, vec![k, zero]), TY_F32);
            let sq = self.f.expr(ExprKind::Builtin(Builtin::Sqrt, vec![k_clamped]), TY_F32);
            let en = self.f.expr(ExprKind::Binary(BinOp::Mul, eta, ndi), TY_F32);
            let fac = self.f.expr(ExprKind::Binary(BinOp::Add, en, sq), TY_F32);
            let etav = self.coerce(eta, ty);
            let facv = self.coerce(fac, ty);
            let t1 = self.f.expr(ExprKind::Binary(BinOp::Mul, etav, i), ty);
            let t2 = self.f.expr(ExprKind::Binary(BinOp::Mul, facv, n), ty);
            let res = self.f.expr(ExprKind::Binary(BinOp::Sub, t1, t2), ty);
            let zv = self.zero_lit(ty);
            return Ok(self.f.expr(ExprKind::Select(neg, zv, res), ty));
        }
        if name == "faceforward" && a.len() == 3 {
            let (n, i, nref) = (a[0], a[1], a[2]);
            let d = self.f.expr(ExprKind::Builtin(Builtin::Dot, vec![nref, i]), TY_F32);
            let z = self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
            let lt = self.f.expr(ExprKind::Binary(BinOp::Lt, d, z), TY_BOOL);
            let nn = self.f.expr(ExprKind::Unary(UnOp::Neg, n), t0);
            return Ok(self.f.expr(ExprKind::Select(lt, n, nn), t0));
        }
        if name == "transpose" && a.len() == 1 {
            if let IrTy::Mat(c, r) = self.m.get(t0).clone() {
                return Ok(self.emit_transpose(a[0], c, r));
            }
        }
        if name == "determinant" && a.len() == 1 {
            return Ok(self.emit_determinant(a[0], t0));
        }
        if name == "inverse" && a.len() == 1 {
            return Ok(self.emit_inverse(a[0], t0));
        }
        if name == "matrixCompMult" && a.len() == 2 {
            if let IrTy::Mat(c, r) = self.m.get(t0).clone() {
                let col_ty = self.m.vec_ty(r, IrScalar::F32);
                let mut cols = Vec::new();
                for ci in 0..c {
                    let idx = self.f.expr(ExprKind::Lit(IrLit::U32(ci as u32)), TY_U32);
                    let ca = self.f.expr(ExprKind::Index(a[0], idx), col_ty);
                    let cb = self.f.expr(ExprKind::Index(a[1], idx), col_ty);
                    cols.push(self.f.expr(ExprKind::Binary(BinOp::Mul, ca, cb), col_ty));
                }
                return Ok(self.f.expr(ExprKind::Construct(cols), t0));
            }
        }
        if name == "outerProduct" && a.len() == 2 {
            let r = self.m.lanes(t0) as u8;
            let c = self.m.lanes(self.f.ty_of(a[1])) as u8;
            let mt = self.m.ty(IrTy::Mat(c, r));
            let mut cols = Vec::new();
            for ci in 0..c {
                let s = self.f.expr(ExprKind::Swizzle(a[1], [ci, 0, 0, 0], 1), TY_F32);
                let sv = self.coerce(s, t0);
                cols.push(self.f.expr(ExprKind::Binary(BinOp::Mul, a[0], sv), t0));
            }
            return Ok(self.f.expr(ExprKind::Construct(cols), mt));
        }
        if let Some(rop) = match name {
            "lessThan" => Some(BinOp::Lt),
            "lessThanEqual" => Some(BinOp::Le),
            "greaterThan" => Some(BinOp::Gt),
            "greaterThanEqual" => Some(BinOp::Ge),
            "equal" => Some(BinOp::Eq),
            "notEqual" => Some(BinOp::Ne),
            _ => None,
        } {
            let rt = self.m.with_scalar(t0, IrScalar::Bool);
            let b = self.coerce(a[1], t0);
            return Ok(self.f.expr(ExprKind::Binary(rop, a[0], b), rt));
        }
        if name == "any" && a.len() == 1 {
            return Ok(self.reduce_bvec(a[0], self.m.lanes(t0), false));
        }
        if name == "all" && a.len() == 1 {
            return Ok(self.reduce_bvec(a[0], self.m.lanes(t0), true));
        }
        if name == "not" && a.len() == 1 {
            return Ok(self.f.expr(ExprKind::Unary(UnOp::Not, a[0]), t0));
        }
        match name {
            "floatBitsToInt" => return Ok(self.f.expr(ExprKind::Bitcast(a[0]), self.m.with_scalar(t0, IrScalar::I32))),
            "floatBitsToUint" => return Ok(self.f.expr(ExprKind::Bitcast(a[0]), self.m.with_scalar(t0, IrScalar::U32))),
            "intBitsToFloat" | "uintBitsToFloat" => return Ok(self.f.expr(ExprKind::Bitcast(a[0]), self.m.with_scalar(t0, IrScalar::F32))),
            "packHalf2x16" => return Ok(self.f.expr(ExprKind::Builtin(Builtin::PackHalf2, vec![a[0]]), TY_U32)),
            "unpackHalf2x16" => return Ok(self.f.expr(ExprKind::Builtin(Builtin::Unpack2x16Float, vec![a[0]]), self.env.vec2f)),
            "unpackUnorm2x16" => return Ok(self.f.expr(ExprKind::Builtin(Builtin::Unpack2x16Unorm, vec![a[0]]), self.env.vec2f)),
            "unpackSnorm2x16" => return Ok(self.f.expr(ExprKind::Builtin(Builtin::Unpack2x16Snorm, vec![a[0]]), self.env.vec2f)),
            "packUnorm2x16" => {
                let s = self.f.expr(ExprKind::Lit(IrLit::F32(65535.0)), TY_F32);
                let z = self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
                let o = self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
                let c0 = self.f.expr(ExprKind::Swizzle(a[0], [0, 0, 0, 0], 1), TY_F32);
                let c1 = self.f.expr(ExprKind::Swizzle(a[0], [1, 0, 0, 0], 1), TY_F32);
                let k0 = self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![c0, z, o]), TY_F32);
                let k1 = self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![c1, z, o]), TY_F32);
                let m0 = self.f.expr(ExprKind::Binary(BinOp::Mul, k0, s), TY_F32);
                let m1 = self.f.expr(ExprKind::Binary(BinOp::Mul, k1, s), TY_F32);
                let u0 = self.f.expr(ExprKind::Convert(m0), TY_U32);
                let u1 = self.f.expr(ExprKind::Convert(m1), TY_U32);
                let sh = self.f.expr(ExprKind::Lit(IrLit::U32(16)), TY_U32);
                let hi = self.f.expr(ExprKind::Binary(BinOp::Shl, u1, sh), TY_U32);
                return Ok(self.f.expr(ExprKind::Binary(BinOp::BitOr, u0, hi), TY_U32));
            }
            "packSnorm2x16" => {
                let s = self.f.expr(ExprKind::Lit(IrLit::F32(32767.0)), TY_F32);
                let m1 = self.f.expr(ExprKind::Lit(IrLit::F32(-1.0)), TY_F32);
                let p1 = self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
                let mask = self.f.expr(ExprKind::Lit(IrLit::U32(0xffff)), TY_U32);
                let sh = self.f.expr(ExprKind::Lit(IrLit::U32(16)), TY_U32);
                let c0 = self.f.expr(ExprKind::Swizzle(a[0], [0, 0, 0, 0], 1), TY_F32);
                let c1 = self.f.expr(ExprKind::Swizzle(a[0], [1, 0, 0, 0], 1), TY_F32);
                let k0 = self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![c0, m1, p1]), TY_F32);
                let k1 = self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![c1, m1, p1]), TY_F32);
                let v0 = self.f.expr(ExprKind::Binary(BinOp::Mul, k0, s), TY_F32);
                let v1 = self.f.expr(ExprKind::Binary(BinOp::Mul, k1, s), TY_F32);
                let i0 = self.f.expr(ExprKind::Convert(v0), TY_I32);
                let i1 = self.f.expr(ExprKind::Convert(v1), TY_I32);
                let u0 = self.f.expr(ExprKind::Convert(i0), TY_U32);
                let u1 = self.f.expr(ExprKind::Convert(i1), TY_U32);
                let lo = self.f.expr(ExprKind::Binary(BinOp::BitAnd, u0, mask), TY_U32);
                let hi = self.f.expr(ExprKind::Binary(BinOp::Shl, u1, sh), TY_U32);
                return Ok(self.f.expr(ExprKind::Binary(BinOp::BitOr, lo, hi), TY_U32));
            }
            "mix" if a.len() == 3 && self.m.scalar_of(self.f.ty_of(a[2])) == Some(IrScalar::Bool) => {
                let b = self.coerce(a[1], t0);
                return Ok(self.f.expr(ExprKind::Select(a[2], b, a[0]), t0));
            }
            _ => {}
        }

        let (op, ret_ty) = match name {
            "abs" => (Builtin::Abs, t0),
            "acos" => (Builtin::Acos, t0),
            "acosh" => (Builtin::Acosh, t0),
            "asin" => (Builtin::Asin, t0),
            "asinh" => (Builtin::Asinh, t0),
            "atan" if a.len() == 2 => (Builtin::Atan2, t0),
            "atan" => (Builtin::Atan, t0),
            "atanh" => (Builtin::Atanh, t0),
            "ceil" => (Builtin::Ceil, t0),
            "clamp" => (Builtin::Clamp, t0),
            "cos" => (Builtin::Cos, t0),
            "cosh" => (Builtin::Cosh, t0),
            "cross" => (Builtin::Cross, self.env.vec3f),
            "degrees" => (Builtin::Degrees, t0),
            "distance" => (Builtin::Distance, TY_F32),
            "dot" => (Builtin::Dot, TY_F32),
            "exp" => (Builtin::Exp, t0),
            "exp2" => (Builtin::Exp2, t0),
            "floor" => (Builtin::Floor, t0),
            "fract" => (Builtin::Fract, t0),
            "inversesqrt" => (Builtin::InverseSqrt, t0),
            "isnan" => (Builtin::IsNan, self.m.with_scalar(t0, IrScalar::Bool)),
            "isinf" => (Builtin::IsInf, self.m.with_scalar(t0, IrScalar::Bool)),
            "length" => (Builtin::Length, TY_F32),
            "log" => (Builtin::Log, t0),
            "log2" => (Builtin::Log2, t0),
            "max" => (Builtin::Max, t0),
            "min" => (Builtin::Min, t0),
            "mix" => (Builtin::Mix, t0),
            "normalize" => (Builtin::Normalize, t0),
            "pow" => (Builtin::Pow, t0),
            "radians" => (Builtin::Radians, t0),
            "round" | "roundEven" => (Builtin::Round, t0),
            "sign" => (Builtin::Sign, t0),
            "sin" => (Builtin::Sin, t0),
            "sinh" => (Builtin::Sinh, t0),
            "smoothstep" => (Builtin::Smoothstep, self.f.ty_of(*a.last().unwrap_or(&a[0]))),
            "sqrt" => (Builtin::Sqrt, t0),
            "step" => (Builtin::Step, self.f.ty_of(*a.last().unwrap_or(&a[0]))),
            "tan" => (Builtin::Tan, t0),
            "tanh" => (Builtin::Tanh, t0),
            "trunc" => (Builtin::Trunc, t0),
            _ => return Err(GpuError::ShaderCompile(format!("unknown GLSL function '{name}'"))),
        };
        let coerced = if matches!(op, Builtin::Min | Builtin::Max | Builtin::Clamp | Builtin::Mix | Builtin::Step | Builtin::Smoothstep | Builtin::Pow | Builtin::Atan2) {
            a.into_iter().map(|e| self.coerce(e, ret_ty)).collect()
        } else {
            a
        };
        Ok(self.f.expr(ExprKind::Builtin(op, coerced), ret_ty))
    }

    fn lower_texture_builtin(&mut self, name: &str, args: &[GlslExpr]) -> Result<ExprId, GpuError> {
        let (tex_g, slot, kind, tex_ty) = self.resolve_sampler_arg(&args[0])?;
        let tex_e = self.f.expr(ExprKind::Global(tex_g), tex_ty);
        let tt = kind.texture_type();

        if name == "textureSize" {
            let sz_f = match tt {
                TextureType::Texture3d | TextureType::Texture2dArray | TextureType::TextureDepthArray => self.env.vec3f,
                _ => self.env.vec2f,
            };
            let raw = self.f.expr(ExprKind::TexSize(tex_e), sz_f);
            let out_ty = self.m.with_scalar(sz_f, IrScalar::I32);
            return Ok(self.f.expr(ExprKind::Convert(raw), out_ty));
        }

        if name == "texelFetch" {
            let coord = self.lower_expr(&args[1])?;
            let lod = if args.len() >= 3 { self.lower_expr(&args[2])? } else { self.f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32) };
            let (c, layer) = if matches!(tt, TextureType::Texture2dArray | TextureType::TextureDepthArray) {
                let xy = self.f.expr(ExprKind::Swizzle(coord, [0, 1, 0, 0], 2), self.m.vec_ty(2, IrScalar::I32));
                let z = self.f.expr(ExprKind::Swizzle(coord, [2, 0, 0, 0], 1), TY_I32);
                (xy, z)
            } else {
                (coord, NO_EXPR)
            };
            return Ok(self.f.expr(ExprKind::TexLoad(tex_e, c, layer, lod), self.env.vec4f));
        }

        let mut coord = self.lower_expr(&args[1])?;
        if matches!(name, "texture2DProj" | "textureProj" | "texture2DProjLodEXT") {
            let cty = self.f.ty_of(coord);
            let lanes = self.m.lanes(cty);
            if lanes >= 3 {
                let w_lane = (lanes - 1) as u8;
                let w = self.f.expr(ExprKind::Swizzle(coord, [w_lane, 0, 0, 0], 1), TY_F32);
                let xy = self.f.expr(ExprKind::Swizzle(coord, [0, 1, 0, 0], 2), self.env.vec2f);
                let wv = self.coerce(w, self.env.vec2f);
                coord = self.f.expr(ExprKind::Binary(BinOp::Div, xy, wv), self.env.vec2f);
            }
        }

        let (sample_kind, lod, dx, dy, reference, ret_ty) = if kind.is_shadow() {
            let cty = self.f.ty_of(coord);
            let lanes = self.m.lanes(cty);
            let ref_lane = (lanes.saturating_sub(1)) as u8;
            let r = self.f.expr(ExprKind::Swizzle(coord, [ref_lane, 0, 0, 0], 1), TY_F32);
            let c_lanes = (lanes.saturating_sub(1)).max(2) as u8;
            let mut sw = [0u8; 4];
            for k in 0..c_lanes as usize { sw[k] = k as u8; }
            let ct = self.m.vec_ty(c_lanes, IrScalar::F32);
            coord = self.f.expr(ExprKind::Swizzle(coord, sw, c_lanes), ct);
            (SampleKind::CompareLevel0, NO_EXPR, NO_EXPR, NO_EXPR, r, TY_F32)
        } else if matches!(name, "textureLod" | "texture2DLodEXT" | "textureCubeLodEXT" | "texture2DProjLodEXT") {
            let l = self.lower_expr(&args[2])?;
            let l = self.coerce(l, TY_F32);
            (SampleKind::Lod, l, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f)
        } else if matches!(name, "textureGrad" | "texture2DGradEXT" | "textureCubeGradEXT") {
            let gx = self.lower_expr(&args[2])?;
            let gy = self.lower_expr(&args[3])?;
            (SampleKind::Grad, NO_EXPR, gx, gy, NO_EXPR, self.env.vec4f)
        } else if matches!(name, "texture2D" | "textureCube" | "texture") && args.len() >= 3 {
            let bias = self.lower_expr(&args[2])?;
            let bias = self.coerce(bias, TY_F32);
            (SampleKind::Bias, bias, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f)
        } else {
            (SampleKind::Implicit, NO_EXPR, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f)
        };

        Ok(self.f.expr(
            ExprKind::Sample(Box::new(IrSample {
                tex: tex_e,
                tex_type: tt,
                sampler: slot,
                kind: sample_kind,
                method: shader_ident_id("sample"),
                coord,
                lod,
                dx,
                dy,
                reference,
            })),
            ret_ty,
        ))
    }

    fn resolve_sampler_arg(&self, expr: &GlslExpr) -> Result<(GlobalId, u32, GlslSamplerKind, TyId), GpuError> {
        match &expr.kind {
            GlslExprKind::Ident(n) => self.env.sampler_map.get(n).copied().ok_or_else(|| {
                GpuError::ShaderCompile(format!("unknown GLSL sampler '{n}'"))
            }),
            GlslExprKind::Index(base, _) => self.resolve_sampler_arg(base),
            _ => Err(GpuError::ShaderCompile("GLSL texture call expects a sampler uniform".into())),
        }
    }

    fn load_rt_x(&mut self) -> ExprId {
        let u = self.f.expr(ExprKind::Global(self.env.mp_uni_g), self.env.mp_uni_ty);
        let rt = self.f.expr(ExprKind::Field(u, self.env.checked.rt_field_idx), self.env.vec4f);
        self.f.expr(ExprKind::Swizzle(rt, [0, 0, 0, 0], 1), TY_F32)
    }

    fn emit_transpose(&mut self, mat: ExprId, c: u8, r: u8) -> ExprId {
        let out_ty = self.m.ty(IrTy::Mat(r, c));
        let col_ty = self.m.vec_ty(c, IrScalar::F32);
        let in_col_ty = self.m.vec_ty(r, IrScalar::F32);
        let mut cols = Vec::with_capacity(r as usize);
        for ri in 0..r {
            let mut elems = Vec::with_capacity(c as usize);
            for ci in 0..c {
                let idx = self.f.expr(ExprKind::Lit(IrLit::U32(ci as u32)), TY_U32);
                let col = self.f.expr(ExprKind::Index(mat, idx), in_col_ty);
                elems.push(self.f.expr(ExprKind::Swizzle(col, [ri, 0, 0, 0], 1), TY_F32));
            }
            cols.push(self.f.expr(ExprKind::Construct(elems), col_ty));
        }
        self.f.expr(ExprKind::Construct(cols), out_ty)
    }

    fn mat_elem(&mut self, mat: ExprId, r: u8, ci: u8, ri: u8) -> ExprId {
        let col_ty = self.m.vec_ty(r, IrScalar::F32);
        let idx = self.f.expr(ExprKind::Lit(IrLit::U32(ci as u32)), TY_U32);
        let col = self.f.expr(ExprKind::Index(mat, idx), col_ty);
        self.f.expr(ExprKind::Swizzle(col, [ri, 0, 0, 0], 1), TY_F32)
    }

    fn emit_determinant(&mut self, mat: ExprId, ty: TyId) -> ExprId {
        match self.m.get(ty).clone() {
            IrTy::Mat(2, 2) => {
                let (a, b) = (self.mat_elem(mat, 2, 0, 0), self.mat_elem(mat, 2, 1, 0));
                let (c, d) = (self.mat_elem(mat, 2, 0, 1), self.mat_elem(mat, 2, 1, 1));
                self.det2(a, b, c, d)
            }
            IrTy::Mat(3, 3) => {
                let (m00, m01, m02) = (self.mat_elem(mat, 3, 0, 0), self.mat_elem(mat, 3, 0, 1), self.mat_elem(mat, 3, 0, 2));
                let (m10, m11, m12) = (self.mat_elem(mat, 3, 1, 0), self.mat_elem(mat, 3, 1, 1), self.mat_elem(mat, 3, 1, 2));
                let (m20, m21, m22) = (self.mat_elem(mat, 3, 2, 0), self.mat_elem(mat, 3, 2, 1), self.mat_elem(mat, 3, 2, 2));
                let c0 = self.det2(m11, m12, m21, m22);
                let c1 = self.det2(m10, m12, m20, m22);
                let c2 = self.det2(m10, m11, m20, m21);
                let t0 = self.f.expr(ExprKind::Binary(BinOp::Mul, m00, c0), TY_F32);
                let t1 = self.f.expr(ExprKind::Binary(BinOp::Mul, m01, c1), TY_F32);
                let t2 = self.f.expr(ExprKind::Binary(BinOp::Mul, m02, c2), TY_F32);
                let d01 = self.f.expr(ExprKind::Binary(BinOp::Sub, t0, t1), TY_F32);
                self.f.expr(ExprKind::Binary(BinOp::Add, d01, t2), TY_F32)
            }
            _ => self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32),
        }
    }

    fn det2(&mut self, a: ExprId, b: ExprId, c: ExprId, d: ExprId) -> ExprId {
        let ad = self.f.expr(ExprKind::Binary(BinOp::Mul, a, d), TY_F32);
        let bc = self.f.expr(ExprKind::Binary(BinOp::Mul, b, c), TY_F32);
        self.f.expr(ExprKind::Binary(BinOp::Sub, ad, bc), TY_F32)
    }

    fn emit_inverse(&mut self, mat: ExprId, ty: TyId) -> ExprId {
        match self.m.get(ty).clone() {
            IrTy::Mat(4, 4) => self.f.expr(ExprKind::Builtin(Builtin::Inverse, vec![mat]), ty),
            IrTy::Mat(2, 2) => {
                let det = self.emit_determinant(mat, ty);
                let one = self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
                let idet = self.f.expr(ExprKind::Binary(BinOp::Div, one, det), TY_F32);
                let (m00, m01) = (self.mat_elem(mat, 2, 0, 0), self.mat_elem(mat, 2, 0, 1));
                let (m10, m11) = (self.mat_elem(mat, 2, 1, 0), self.mat_elem(mat, 2, 1, 1));
                let nm01 = self.f.expr(ExprKind::Unary(UnOp::Neg, m01), TY_F32);
                let nm10 = self.f.expr(ExprKind::Unary(UnOp::Neg, m10), TY_F32);
                let c0 = self.f.expr(ExprKind::Construct(vec![m11, nm01]), self.env.vec2f);
                let c1 = self.f.expr(ExprKind::Construct(vec![nm10, m00]), self.env.vec2f);
                let adj = self.f.expr(ExprKind::Construct(vec![c0, c1]), ty);
                self.f.expr(ExprKind::Binary(BinOp::Mul, adj, idet), ty)
            }
            IrTy::Mat(3, 3) => {
                let det = self.emit_determinant(mat, ty);
                let one = self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
                let idet = self.f.expr(ExprKind::Binary(BinOp::Div, one, det), TY_F32);
                let (m00, m01, m02) = (self.mat_elem(mat, 3, 0, 0), self.mat_elem(mat, 3, 0, 1), self.mat_elem(mat, 3, 0, 2));
                let (m10, m11, m12) = (self.mat_elem(mat, 3, 1, 0), self.mat_elem(mat, 3, 1, 1), self.mat_elem(mat, 3, 1, 2));
                let (m20, m21, m22) = (self.mat_elem(mat, 3, 2, 0), self.mat_elem(mat, 3, 2, 1), self.mat_elem(mat, 3, 2, 2));
                let e00 = self.det2(m11, m12, m21, m22);
                let e01 = self.det2(m02, m01, m22, m21);
                let e02 = self.det2(m01, m02, m11, m12);
                let e10 = self.det2(m12, m10, m22, m20);
                let e11 = self.det2(m00, m02, m20, m22);
                let e12 = self.det2(m02, m00, m12, m10);
                let e20 = self.det2(m10, m11, m20, m21);
                let e21 = self.det2(m01, m00, m21, m20);
                let e22 = self.det2(m00, m01, m10, m11);
                let c0 = self.f.expr(ExprKind::Construct(vec![e00, e10, e20]), self.env.vec3f);
                let c1 = self.f.expr(ExprKind::Construct(vec![e01, e11, e21]), self.env.vec3f);
                let c2 = self.f.expr(ExprKind::Construct(vec![e02, e12, e22]), self.env.vec3f);
                let adj = self.f.expr(ExprKind::Construct(vec![c0, c1, c2]), ty);
                self.f.expr(ExprKind::Binary(BinOp::Mul, adj, idet), ty)
            }
            _ => mat,
        }
    }

    pub(super) fn reduce_bvec(&mut self, v: ExprId, lanes: u32, is_all: bool) -> ExprId {
        if lanes <= 1 {
            return v;
        }
        let op = if is_all { BinOp::LogicAnd } else { BinOp::LogicOr };
        let mut acc = self.f.expr(ExprKind::Swizzle(v, [0, 0, 0, 0], 1), TY_BOOL);
        for k in 1..lanes {
            let lane = self.f.expr(ExprKind::Swizzle(v, [k as u8, 0, 0, 0], 1), TY_BOOL);
            acc = self.f.expr(ExprKind::Binary(op, acc, lane), TY_BOOL);
        }
        acc
    }
}
