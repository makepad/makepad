#![forbid(unsafe_code)]

//! GLSL builtin functions, texture sampling/fetch, and matrix algebra lowering.

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::GpuError;

use crate::glsl_ast::GlslExpr;
use crate::glsl_lower::LowerCtx;
use crate::matrix;
use crate::shader_ident_id;

impl<'a, 'b> LowerCtx<'a, 'b> {
    pub(super) fn lower_builtin(&mut self, name: &str, args: &[GlslExpr]) -> Result<ExprId, GpuError> {
        if matches!(
            name,
            "texture2D" | "textureCube" | "texture" | "texture2DProj" | "textureProj"
            | "textureLod" | "texture2DLodEXT" | "textureCubeLodEXT" | "texture2DProjLodEXT"
            | "texture2DLod" | "textureCubeLod" | "texture2DProjLod" | "texture2DProjGradEXT"
            | "textureGrad" | "texture2DGradEXT" | "textureCubeGradEXT" | "textureOffset"
            | "textureProjOffset" | "textureLodOffset" | "textureProjLod" | "textureProjLodOffset"
            | "textureGradOffset" | "textureProjGrad" | "textureProjGradOffset"
            | "texelFetch" | "texelFetchOffset" | "textureSize"
        ) {
            return self.lower_texture_builtin(name, args);
        }
        if crate::glsl_raster::is_interpolate_at(name) {
            return self.lower_interpolate_at(name, args);
        }
        if name == "modf" && args.len() == 2 {
            let x_val = self.lower_expr(&args[0])?;
            let out_lv = self.lower_lvalue_once(&args[1])?;
            let t0 = self.f.ty_of(x_val);
            let x_tmp = self.f.local(shader_ident_id("modf_x"), 0, t0, false, LocalKind::Temp);
            self.stmts.push(Stmt::Local(x_tmp, x_val));
            let xr = self.f.expr(ExprKind::Local(x_tmp), t0);
            let ipart = self.f.expr(ExprKind::Builtin(Builtin::Trunc, vec![xr]), t0);
            let i_tmp = self.f.local(shader_ident_id("modf_i"), 0, t0, false, LocalKind::Temp);
            self.stmts.push(Stmt::Local(i_tmp, ipart));
            let ir = self.f.expr(ExprKind::Local(i_tmp), t0);
            self.stmts.push(Stmt::Assign(out_lv, ir));
            let xr2 = self.f.expr(ExprKind::Local(x_tmp), t0);
            let ir2 = self.f.expr(ExprKind::Local(i_tmp), t0);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Sub, xr2, ir2), t0));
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
            // Along GL's window y: the scale `gl_FragCoord.y` takes from the target's own y.
            let dy = self.f.expr(ExprKind::Builtin(Builtin::Dpdy, vec![a[0]]), t0);
            let yf = self.load_frag_y_scale();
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
            let d = self.dot_expr(n, i);
            let two = self.f.expr(ExprKind::Lit(IrLit::F32(2.0)), TY_F32);
            let k = self.f.expr(ExprKind::Binary(BinOp::Mul, two, d), TY_F32);
            let kv = self.coerce(k, ty);
            let prod = self.f.expr(ExprKind::Binary(BinOp::Mul, kv, n), ty);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Sub, i, prod), ty));
        }
        if name == "refract" && a.len() == 3 {
            let ty = t0;
            let (i, n, eta) = (a[0], self.coerce(a[1], ty), self.coerce(a[2], TY_F32));
            let ndi = self.dot_expr(n, i);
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
            let d = self.dot_expr(nref, i);
            let z = self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
            let lt = self.f.expr(ExprKind::Binary(BinOp::Lt, d, z), TY_BOOL);
            let nn = self.f.expr(ExprKind::Unary(UnOp::Neg, n), t0);
            return Ok(self.f.expr(ExprKind::Select(lt, n, nn), t0));
        }
        // Metal MSL lacks scalar dot/length/distance/normalize and degrees/radians.
        if name == "dot" && a.len() == 2 && t0 == TY_F32 {
            return Ok(self.dot_expr(a[0], a[1]));
        }
        if name == "length" && a.len() == 1 && t0 == TY_F32 {
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![a[0]]), TY_F32));
        }
        if name == "distance" && a.len() == 2 && t0 == TY_F32 {
            let diff = self.f.expr(ExprKind::Binary(BinOp::Sub, a[0], a[1]), TY_F32);
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![diff]), TY_F32));
        }
        if name == "normalize" && a.len() == 1 && t0 == TY_F32 {
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::Sign, vec![a[0]]), TY_F32));
        }
        if matches!(name, "degrees" | "radians") && a.len() == 1 {
            let factor = self.float_literal(if name == "degrees" { 57.295_78 } else { 0.017_453_292 });
            let scale = self.coerce(factor, t0);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a[0], scale), t0));
        }
        if name == "transpose" && a.len() == 1 {
            return Ok(matrix::transpose(self.m, self.f, a[0]));
        }
        if name == "determinant" && a.len() == 1 {
            return Ok(matrix::determinant(self.m, self.f, a[0]));
        }
        if name == "inverse" && a.len() == 1 {
            return Ok(self.emit_inverse(a[0], t0));
        }
        if name == "matrixCompMult" && a.len() == 2 {
            if let Some(product) = self.matrix_components(BinOp::Mul, a[0], a[1]) {
                return Ok(product);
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
        if matches!(name, "any" | "all") && a.len() == 1 {
            return Ok(self.reduce_bvec(a[0], self.m.lanes(t0), name == "all"));
        }
        if name == "not" && a.len() == 1 {
            return Ok(self.f.expr(ExprKind::Unary(UnOp::Not, a[0]), t0));
        }
        match name {
            "floatBitsToInt" => return Ok(self.f.expr(ExprKind::Bitcast(a[0]), self.m.with_scalar(t0, IrScalar::I32))),
            "floatBitsToUint" => return Ok(self.f.expr(ExprKind::Bitcast(a[0]), self.m.with_scalar(t0, IrScalar::U32))),
            "isinf" | "isnan" => {
                // Classify each lane by its IEEE-754 magnitude bits, including
                // on targets where floating-point optimizations assume finite inputs.
                let unsigned = self.m.with_scalar(t0, IrScalar::U32);
                let boolean = self.m.with_scalar(t0, IrScalar::Bool);
                let bits = self.f.expr(ExprKind::Bitcast(a[0]), unsigned);
                let [mask, inf] = [0x7fff_ffff, f32::INFINITY.to_bits()].map(|v| {
                    let lane = self.f.expr(ExprKind::Lit(IrLit::U32(v)), TY_U32);
                    self.coerce(lane, unsigned)
                });
                let magnitude = self.f.expr(ExprKind::Binary(BinOp::BitAnd, bits, mask), unsigned);
                let comparison = if name == "isinf" { BinOp::Eq } else { BinOp::Gt };
                return Ok(self.f.expr(ExprKind::Binary(comparison, magnitude, inf), boolean));
            }
            "intBitsToFloat" | "uintBitsToFloat" => return Ok(self.f.expr(ExprKind::Bitcast(a[0]), self.m.with_scalar(t0, IrScalar::F32))),
            "packHalf2x16" => return Ok(self.f.expr(ExprKind::Builtin(Builtin::PackHalf2, vec![a[0]]), TY_U32)),
            "unpackHalf2x16" => return Ok(self.f.expr(ExprKind::Builtin(Builtin::Unpack2x16Float, vec![a[0]]), self.env.vec2f)),
            "unpackUnorm2x16" => return Ok(self.f.expr(ExprKind::Builtin(Builtin::Unpack2x16Unorm, vec![a[0]]), self.env.vec2f)),
            "unpackSnorm2x16" => return Ok(self.f.expr(ExprKind::Builtin(Builtin::Unpack2x16Snorm, vec![a[0]]), self.env.vec2f)),
            "packUnorm2x16" | "packSnorm2x16" => {
                let signed = name == "packSnorm2x16";
                let scale = self.float_literal(if signed { 32767.0 } else { 65535.0 });
                let low = self.float_literal(if signed { -1.0 } else { 0.0 });
                let high = self.float_literal(1.0);
                let mask = signed.then(|| self.f.expr(ExprKind::Lit(IrLit::U32(0xffff)), TY_U32));
                let shift = signed.then(|| self.f.expr(ExprKind::Lit(IrLit::U32(16)), TY_U32));
                let lanes = [0, 1].map(|i| self.f.expr(ExprKind::Swizzle(a[0], [i, 0, 0, 0], 1), TY_F32));
                let clamped = lanes.map(|v| self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![v, low, high]), TY_F32));
                let scaled = clamped.map(|v| self.f.expr(ExprKind::Binary(BinOp::Mul, v, scale), TY_F32));
                let words = if signed { scaled.map(|v| self.f.expr(ExprKind::Convert(v), TY_I32)) } else { scaled };
                let [lo, hi] = words.map(|v| self.f.expr(ExprKind::Convert(v), TY_U32));
                let shift = shift.unwrap_or_else(|| self.f.expr(ExprKind::Lit(IrLit::U32(16)), TY_U32));
                let lo = mask.map_or(lo, |mask| self.f.expr(ExprKind::Binary(BinOp::BitAnd, lo, mask), TY_U32));
                let hi = self.f.expr(ExprKind::Binary(BinOp::Shl, hi, shift), TY_U32);
                return Ok(self.f.expr(ExprKind::Binary(BinOp::BitOr, lo, hi), TY_U32));
            }
            "mix" if a.len() == 3 && self.m.scalar_of(self.f.ty_of(a[2])) == Some(IrScalar::Bool) => {
                let b = self.coerce(a[1], t0);
                return Ok(self.f.expr(ExprKind::Select(a[2], b, a[0]), t0));
            }
            _ => {}
        }

        let (op, ret_ty) = match name {
            "atan" if a.len() == 2 => (Builtin::Atan2, t0),
            "cross" => (Builtin::Cross, self.env.vec3f),
            "degrees" => (Builtin::Degrees, t0),
            "distance" => (Builtin::Distance, TY_F32),
            "dot" => (Builtin::Dot, TY_F32),
            "inversesqrt" => (Builtin::InverseSqrt, t0),
            "length" => (Builtin::Length, TY_F32),
            "radians" => (Builtin::Radians, t0),
            "roundEven" => (Builtin::Round, t0),
            "smoothstep" => (Builtin::Smoothstep, self.f.ty_of(*a.last().unwrap_or(&a[0]))),
            "step" => (Builtin::Step, self.f.ty_of(*a.last().unwrap_or(&a[0]))),
            _ => {
                let op = crate::lower::math_builtin(name)
                    .ok_or_else(|| GpuError::ShaderCompile(format!("unknown GLSL function '{name}'")))?;
                (op, t0)
            }
        };
        let coerced = if crate::lower::coerce_to_result(op) {
            a.into_iter().map(|e| self.coerce(e, ret_ty)).collect()
        } else {
            a
        };
        Ok(self.f.expr(ExprKind::Builtin(op, coerced), ret_ty))
    }

    fn sampler_view(&mut self, slot: u32) -> Result<ExprId, GpuError> {
        let (field, array_ty) = self.env.texture_queries.ok_or_else(|| GpuError::ShaderCompile("missing sampler dimensions".into()))?;
        let block = self.f.expr(ExprKind::Global(self.env.mp_uni_g), self.env.mp_uni_ty);
        let views = self.f.expr(ExprKind::Field(block, field), array_ty);
        let index = self.f.expr(ExprKind::Lit(IrLit::I32(slot as i32)), TY_I32);
        Ok(self.f.expr(ExprKind::Index(views, index), self.m.vec_ty(4, IrScalar::I32)))
    }

    pub(super) fn lower_texture_sample(&mut self, sampler: crate::glsl_lower_sampler::SamplerRef, name: &str, args: &[GlslExpr]) -> Result<ExprId, GpuError> {
        let (tex_g, slot, kind, tex_ty) = sampler;
        let tt = kind.texture_type();

        let c_arg = args.get(1).ok_or_else(|| GpuError::ShaderCompile(format!("missing argument for '{name}'")))?;
        if matches!(name, "textureSize" | "texelFetch" | "texelFetchOffset") {
            let view = self.sampler_view(slot)?;
            let array = matches!(tt, TextureType::Texture2dArray | TextureType::TextureDepthArray);
            let lanes = if tt == TextureType::Texture3d || array { 3 } else { 2 };
            let size_ty = self.m.vec_ty(lanes, IrScalar::I32);
            let base = self.f.expr(ExprKind::Swizzle(view, [0, 1, 2, 0], lanes), size_ty);
            let base = self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![base]), size_ty);
            let fetch = name != "textureSize";
            let coord = if fetch { Some(self.lower_expr(c_arg)?) } else { None };
            let lod_expr = self.lower_expr(if fetch { &args[2] } else { c_arg })?;
            // A literal stays one: some backends have a texture's first level alone.
            let lod = if matches!(self.f.exprs[lod_expr as usize].kind, ExprKind::Lit(_)) { lod_expr } else {
                let lod_local = self.f.local(shader_ident_id("query_lod"), 0, TY_I32, false, LocalKind::Temp);
                self.stmts.push(Stmt::Local(lod_local, lod_expr));
                self.f.expr(ExprKind::Local(lod_local), TY_I32)
            };
            let zero = self.f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32);
            let one = self.f.expr(ExprKind::Lit(IrLit::I32(1)), TY_I32);
            // The shift itself must also be defined when the requested LOD is out of range.
            let mask = self.f.expr(ExprKind::Lit(IrLit::I32(31)), TY_I32);
            let shift_lod = self.f.expr(ExprKind::Binary(BinOp::BitAnd, lod, mask), TY_I32);
            let shift = if array { vec![shift_lod, shift_lod, zero] } else { vec![shift_lod] };
            let shift = self.f.expr(ExprKind::Construct(shift), size_ty);
            let scaled = self.f.expr(ExprKind::Binary(BinOp::Shr, base, shift), size_ty);
            let ones = self.f.expr(ExprKind::Construct(vec![one]), size_ty);
            let size = self.f.expr(ExprKind::Builtin(Builtin::Max, vec![scaled, ones]), size_ty);
            let levels = self.f.expr(ExprKind::Swizzle(view, [3,0,0,0], 1), TY_I32);
            let nonnegative = self.f.expr(ExprKind::Binary(BinOp::Ge, lod, zero), TY_BOOL);
            let below_levels = self.f.expr(ExprKind::Binary(BinOp::Lt, lod, levels), TY_BOOL);
            let valid_lod = self.f.expr(ExprKind::Binary(BinOp::LogicAnd, nonnegative, below_levels), TY_BOOL);
            let Some(mut coord) = coord else {
                let zeros = self.f.expr(ExprKind::Construct(vec![zero]), size_ty);
                return Ok(self.f.expr(ExprKind::Select(valid_lod, size, zeros), size_ty));
            };
            if name == "texelFetchOffset" {
                let mut offset = self.lower_expr(&args[3])?;
                if array { offset = self.f.expr(ExprKind::Construct(vec![offset, zero]), size_ty); }
                coord = self.f.expr(ExprKind::Binary(BinOp::Add, coord, offset), size_ty);
            }
            let pos = self.f.local(shader_ident_id("fetch_pos"), 0, size_ty, false, LocalKind::Temp);
            self.stmts.push(Stmt::Local(pos, coord));
            let coord = self.f.expr(ExprKind::Local(pos), size_ty);
            let uint_ty = self.m.vec_ty(lanes, IrScalar::U32);
            let ucoord = self.f.expr(ExprKind::Convert(coord), uint_ty);
            let usize = self.f.expr(ExprKind::Convert(size), uint_ty);
            let bool_ty = self.m.vec_ty(lanes, IrScalar::Bool);
            let within = self.f.expr(ExprKind::Binary(BinOp::Lt, ucoord, usize), bool_ty);
            let within = self.reduce_bvec(within, lanes as u32, true);
            let valid = self.f.expr(ExprKind::Binary(BinOp::LogicAnd, valid_lod, within), TY_BOOL);
            let (coord, layer) = if array {
                let xy = self.f.expr(ExprKind::Swizzle(coord, [0,1,0,0], 2), self.m.vec_ty(2, IrScalar::I32));
                let z = self.f.expr(ExprKind::Swizzle(coord, [2,0,0,0], 1), TY_I32);
                (xy, z)
            } else { (coord, NO_EXPR) };
            let ret = self.m.vec_ty(4, kind.sample_scalar());
            let tex_e = self.f.expr(ExprKind::Global(tex_g), tex_ty);
            let value = self.f.expr(ExprKind::TexLoad(tex_e, coord, layer, lod), ret);
            let zero = self.zero_lit(ret);
            return Ok(self.f.expr(ExprKind::Select(valid, value, zero), ret));
        }

        let tex_e = self.f.expr(ExprKind::Global(tex_g), tex_ty);
        let mut coord = self.lower_expr(c_arg)?;
        if name.contains("Proj") {
            let cty = self.f.ty_of(coord);
            let lanes = self.m.lanes(cty);
            if lanes >= 3 {
                let w_lane = (lanes - 1) as u8;
                let w = self.f.expr(ExprKind::Swizzle(coord, [w_lane, 0, 0, 0], 1), TY_F32);
                let out_lanes = if kind.is_shadow() || tt == TextureType::Texture3d { 3u8 } else { 2u8 };
                let out_ty = if out_lanes == 3 { self.env.vec3f } else { self.env.vec2f };
                let sw = if out_lanes == 3 { [0, 1, 2, 0] } else { [0, 1, 0, 0] };
                let num = self.f.expr(ExprKind::Swizzle(coord, sw, out_lanes), out_ty);
                let wv = self.coerce(w, out_ty);
                coord = self.f.expr(ExprKind::Binary(BinOp::Div, num, wv), out_ty);
            }
        }

        let sample_vec = self.m.vec_ty(4, kind.sample_scalar());
        let (sample_kind, lod, dx, dy, reference, ret_ty) = if kind.is_shadow() {
            let cty = self.f.ty_of(coord);
            let lanes = self.m.lanes(cty);
            if lanes < 3 { return Err(GpuError::ShaderCompile(format!("invalid shadow coord for '{name}'"))); }
            let ref_lane = (lanes - 1) as u8;
            let r = self.f.expr(ExprKind::Swizzle(coord, [ref_lane, 0, 0, 0], 1), TY_F32);
            let c_lanes = (lanes - 1).max(2) as u8;
            let mut sw = [0u8; 4];
            for k in 0..c_lanes as usize { sw[k] = k as u8; }
            let ct = self.m.vec_ty(c_lanes, IrScalar::F32);
            coord = self.f.expr(ExprKind::Swizzle(coord, sw, c_lanes), ct);
            (SampleKind::CompareLevel0, NO_EXPR, NO_EXPR, NO_EXPR, r, TY_F32)
        } else if name.contains("Lod") {
            let l_arg = args.get(2).ok_or_else(|| GpuError::ShaderCompile(format!("missing lod arg for '{name}'")))?;
            let l = self.lower_expr(l_arg)?;
            let l = self.coerce(l, TY_F32);
            (SampleKind::Lod, l, NO_EXPR, NO_EXPR, NO_EXPR, sample_vec)
        } else if name.contains("Grad") {
            let gx_arg = args.get(2).ok_or_else(|| GpuError::ShaderCompile(format!("missing dPdx arg for '{name}'")))?;
            let gy_arg = args.get(3).ok_or_else(|| GpuError::ShaderCompile(format!("missing dPdy arg for '{name}'")))?;
            let gx = self.lower_expr(gx_arg)?;
            let gy = self.lower_expr(gy_arg)?;
            (SampleKind::Grad, NO_EXPR, gx, gy, NO_EXPR, sample_vec)
        } else if let Some(bias_arg) = match (name, args.get(2), args.get(3)) {
            ("texture2D" | "textureCube" | "texture" | "textureProj", Some(b), _) => Some(b),
            ("textureOffset" | "textureProjOffset", _, Some(b)) => Some(b),
            _ => None,
        } {
            let bias = self.lower_expr(bias_arg)?;
            let bias = self.coerce(bias, TY_F32);
            // ES 3.00 clamps to the MAX_TEXTURE_LOD_BIAS a WebGL 2 context reports; ES 1.00
            // has no such limit and takes the widest range GPUs implement.
            let es3 = self.env.checked.version == makepad_web_types::WebGlShaderVersion::Es300;
            let limit = if es3 { 15.0 } else { 16.0 };
            let lo = self.f.expr(ExprKind::Lit(IrLit::F32(-limit)), TY_F32);
            let hi = self.f.expr(ExprKind::Lit(IrLit::F32(limit)), TY_F32);
            let clamped = self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![bias, lo, hi]), TY_F32);
            (SampleKind::Bias, clamped, NO_EXPR, NO_EXPR, NO_EXPR, sample_vec)
        } else {
            (SampleKind::Implicit, NO_EXPR, NO_EXPR, NO_EXPR, NO_EXPR, sample_vec)
        };

        if let Some(off_idx) = crate::glsl_check_builtins::texture_offset_arg_index(name, args.len()) {
            let off_i = self.lower_expr(&args[off_idx])?;
            let off_lanes = self.m.lanes(self.f.ty_of(off_i));
            let f_ty = if off_lanes == 3 { self.env.vec3f } else { self.env.vec2f };
            let off_f = self.f.expr(ExprKind::Convert(off_i), f_ty);
            let sz = self.f.expr(ExprKind::TexSize(tex_e), f_ty);
            let delta = self.f.expr(ExprKind::Binary(BinOp::Div, off_f, sz), f_ty);
            if matches!(tt, TextureType::Texture2dArray | TextureType::TextureDepthArray) {
                let xy = self.f.expr(ExprKind::Swizzle(coord, [0, 1, 0, 0], 2), self.env.vec2f);
                let z = self.f.expr(ExprKind::Swizzle(coord, [2, 0, 0, 0], 1), TY_F32);
                let xy = self.f.expr(ExprKind::Binary(BinOp::Add, xy, delta), self.env.vec2f);
                coord = self.f.expr(ExprKind::Construct(vec![xy, z]), self.env.vec3f);
            } else {
                coord = self.f.expr(ExprKind::Binary(BinOp::Add, coord, delta), f_ty);
            }
        }

        // Mirror-clamp reflects the normalized coordinate once, after projection
        // and texel offsets. Cube directions, array layers and depth references
        // are not wrap coordinates. Each sampler's view carries the axis flags.
        if tt != TextureType::TextureCube {
            let view = self.sampler_view(slot)?;
            let lanes = if tt == TextureType::Texture3d { 3 } else { 2 };
            let ity = self.m.vec_ty(lanes, IrScalar::I32);
            let fty = self.m.vec_ty(lanes, IrScalar::F32);
            let bty = self.m.vec_ty(lanes, IrScalar::Bool);
            let dims = self.f.expr(ExprKind::Swizzle(view, [0,1,2,0], lanes), ity);
            let zero = self.zero_lit(TY_I32);
            let zero = self.f.expr(ExprKind::Construct(vec![zero]), ity);
            let reflect = self.f.expr(ExprKind::Binary(BinOp::Lt, dims, zero), bty);
            let ty = self.f.ty_of(coord);
            let pos = self.f.local(shader_ident_id("sample_pos"), 0, ty, false, LocalKind::Temp);
            self.stmts.push(Stmt::Local(pos, coord));
            let pos = self.f.expr(ExprKind::Local(pos), ty);
            let array = matches!(tt, TextureType::Texture2dArray | TextureType::TextureDepthArray);
            let uv = if array { self.f.expr(ExprKind::Swizzle(pos, [0,1,0,0], 2), fty) } else { pos };
            let mirrored = self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![uv]), fty);
            coord = self.f.expr(ExprKind::Select(reflect, mirrored, uv), fty);
            if array {
                let layer = self.f.expr(ExprKind::Swizzle(pos, [2,0,0,0], 1), TY_F32);
                coord = self.f.expr(ExprKind::Construct(vec![coord, layer]), ty);
            }
        }

        let sample = self.f.expr(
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
        );
        Ok(sample)
    }

    fn dot_expr(&mut self, a: ExprId, b: ExprId) -> ExprId {
        if self.f.ty_of(a) == TY_F32 {
            let b = self.coerce(b, TY_F32);
            self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), TY_F32)
        } else {
            self.f.expr(ExprKind::Builtin(Builtin::Dot, vec![a, b]), TY_F32)
        }
    }

    fn load_frag_y_scale(&mut self) -> ExprId {
        let fy = crate::glsl_lower_ubo::load_mp_frag_y(self.f, self.env);
        self.f.expr(ExprKind::Swizzle(fy, [1, 0, 0, 0], 1), TY_F32)
    }

    // GLSL's component-wise matrix operations include division and scalar
    // broadcasting. Use vector arithmetic and evaluate each operand only once.
    pub(super) fn matrix_components(&mut self, op: BinOp, a: ExprId, b: ExprId) -> Option<ExprId> {
        let (at, bt) = (self.f.ty_of(a), self.f.ty_of(b));
        let ty = if at == TY_F32 { bt } else { at };
        let IrTy::Mat(c, r) = *self.m.get(ty) else { return None };
        let col_ty = self.m.vec_ty(r, IrScalar::F32);
        let values = [a, b].map(|value| {
            let ty = self.f.ty_of(value);
            let tmp = self.f.local(shader_ident_id("operand"), 0, ty, false, LocalKind::Temp);
            self.stmts.push(Stmt::Local(tmp, value));
            self.f.expr(ExprKind::Local(tmp), ty)
        });
        let mut cols = Vec::with_capacity(c as usize);
        for i in 0..c {
            let idx = self.f.expr(ExprKind::Lit(IrLit::U32(i as u32)), TY_U32);
            let [x, y] = values.map(|v| if self.f.ty_of(v) == TY_F32 {
                self.coerce(v, col_ty)
            } else {
                self.f.expr(ExprKind::Index(v, idx), col_ty)
            });
            cols.push(self.f.expr(ExprKind::Binary(op, x, y), col_ty));
        }
        Some(self.f.expr(ExprKind::Construct(cols), ty))
    }

    fn emit_inverse(&mut self, mat: ExprId, ty: TyId) -> ExprId {
        match self.m.get(ty).clone() {
            IrTy::Mat(4, 4) => self.f.expr(ExprKind::Builtin(Builtin::Inverse, vec![mat]), ty),
            IrTy::Mat(2, 2) => {
                let det = matrix::determinant(self.m, self.f, mat);
                let one = self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
                let idet = self.f.expr(ExprKind::Binary(BinOp::Div, one, det), TY_F32);
                let (m00, m01) = (matrix::element(self.m, self.f, mat, 0, 0), matrix::element(self.m, self.f, mat, 0, 1));
                let (m10, m11) = (matrix::element(self.m, self.f, mat, 1, 0), matrix::element(self.m, self.f, mat, 1, 1));
                let nm01 = self.f.expr(ExprKind::Unary(UnOp::Neg, m01), TY_F32);
                let nm10 = self.f.expr(ExprKind::Unary(UnOp::Neg, m10), TY_F32);
                let c0 = self.f.expr(ExprKind::Construct(vec![m11, nm01]), self.env.vec2f);
                let c1 = self.f.expr(ExprKind::Construct(vec![nm10, m00]), self.env.vec2f);
                let adj = self.f.expr(ExprKind::Construct(vec![c0, c1]), ty);
                self.f.expr(ExprKind::Binary(BinOp::Mul, adj, idet), ty)
            }
            IrTy::Mat(3, 3) => {
                let det = matrix::determinant(self.m, self.f, mat);
                let one = self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
                let idet = self.f.expr(ExprKind::Binary(BinOp::Div, one, det), TY_F32);
                let (m00, m01, m02) = (matrix::element(self.m, self.f, mat, 0, 0), matrix::element(self.m, self.f, mat, 0, 1), matrix::element(self.m, self.f, mat, 0, 2));
                let (m10, m11, m12) = (matrix::element(self.m, self.f, mat, 1, 0), matrix::element(self.m, self.f, mat, 1, 1), matrix::element(self.m, self.f, mat, 1, 2));
                let (m20, m21, m22) = (matrix::element(self.m, self.f, mat, 2, 0), matrix::element(self.m, self.f, mat, 2, 1), matrix::element(self.m, self.f, mat, 2, 2));
                let e00 = matrix::det2(self.f, [m11, m12, m21, m22]);
                let e01 = matrix::det2(self.f, [m02, m01, m22, m21]);
                let e02 = matrix::det2(self.f, [m01, m02, m11, m12]);
                let e10 = matrix::det2(self.f, [m12, m10, m22, m20]);
                let e11 = matrix::det2(self.f, [m00, m02, m20, m22]);
                let e12 = matrix::det2(self.f, [m02, m00, m12, m10]);
                let e20 = matrix::det2(self.f, [m10, m11, m20, m21]);
                let e21 = matrix::det2(self.f, [m01, m00, m21, m20]);
                let e22 = matrix::det2(self.f, [m00, m01, m10, m11]);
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
