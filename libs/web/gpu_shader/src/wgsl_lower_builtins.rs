#![forbid(unsafe_code)]

//! WGSL builtins (`arrayLength`, barriers, atomics, textures, math) for `WgslCtx`.

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::GpuError;

use crate::shader_ident_id;
use crate::wgsl_ast::{Packed4x8, WgslExpr, WgslExprKind, WgslUnaryOp};
use crate::wgsl_check::{wgsl_array_stride, SampledTextureKind, WgslType};
use crate::wgsl_lower::{TextureVar, WgslCtx};

/// The result structs of `modf` and `frexp`, for one to four lanes of `f32` and of `f16`.
pub(super) const RESULT_STRUCTS: [&str; 16] = [
    "MpModfF1", "MpModfF2", "MpModfF3", "MpModfF4", "MpModfH1", "MpModfH2", "MpModfH3", "MpModfH4",
    "MpFrexpF1", "MpFrexpF2", "MpFrexpF3", "MpFrexpF4", "MpFrexpH1", "MpFrexpH2", "MpFrexpH3", "MpFrexpH4",
];

/// The one of `RESULT_STRUCTS` for `lanes` floats of type `s`.
pub(super) fn result_struct(frexp: bool, s: IrScalar, lanes: usize) -> &'static str {
    RESULT_STRUCTS[usize::from(frexp) * 8 + usize::from(s == IrScalar::F16) * 4 + lanes - 1]
}

impl<'a, 'b> WgslCtx<'a, 'b> {
    /// Evaluate a shared operand once, even if it reads or changes memory.
    pub(super) fn capture_value(&mut self, value: ExprId) -> ExprId {
        let ty = self.f.ty_of(value);
        let tmp = self.f.local(shader_ident_id("operand"), 0, ty, false, LocalKind::Temp);
        self.stmts.push(Stmt::Local(tmp, value));
        self.f.expr(ExprKind::Local(tmp), ty)
    }

    /// `modf(v)`, or `frexp(v)`, as its result struct.
    fn split_float(&mut self, v: ExprId, frexp: bool) -> Result<ExprId, GpuError> {
        let ty = self.f.ty_of(v);
        let (Some(s @ (IrScalar::F32 | IrScalar::F16)), n @ 1..=4) = (self.m.scalar_of(ty), self.m.lanes(ty)) else {
            return Err(GpuError::ShaderCompile("modf and frexp take floats".into()));
        };
        let name = result_struct(frexp, s, n as usize);
        let (second, second_ty) = if frexp { ("exp", self.m.vec_ty(n as u8, IrScalar::I32)) } else { ("whole", ty) };
        let known = self.m.structs.iter().position(|s| s.synth == Some(name));
        let result = match known {
            Some(i) => self.m.ty(IrTy::Struct(i as u32)),
            None => self.m.synthetic_struct(name, vec![
                IrField { name: shader_ident_id("fract"), ty },
                IrField { name: shader_ident_id(second), ty: second_ty },
            ]),
        };
        if !frexp {
            let whole = self.f.expr(ExprKind::Builtin(Builtin::Trunc, vec![v]), ty);
            let fract = self.f.expr(ExprKind::Binary(BinOp::Sub, v, whole), ty);
            return Ok(self.f.expr(ExprKind::Construct(vec![fract, whole]), result));
        }
        let (mut fracts, mut exps) = (Vec::new(), Vec::new());
        for k in 0..n as u8 {
            let lane = if n == 1 { v } else { self.f.expr(ExprKind::Swizzle(v, [k, 0, 0, 0], 1), s.ty_id()) };
            // Every half is an f32 with a full significand.
            let lane = self.coerce(lane, TY_F32);
            let bits = self.f.expr(ExprKind::Bitcast(lane), TY_U32);
            let lit = |f: &mut IrFunction, v: u32| f.expr(ExprKind::Lit(IrLit::U32(v)), TY_U32);
            let op = |f: &mut IrFunction, op, a, b| f.expr(ExprKind::Binary(op, a, b), TY_U32);
            let f = &mut *self.f;
            // The significand in [0.5, 1) with the value's sign, and the exponent for it.
            let (keep, half) = (lit(f, 0x807f_ffff), lit(f, 0x3f00_0000));
            let fract = op(f, BinOp::BitAnd, bits, keep);
            let fract = op(f, BinOp::BitOr, fract, half);
            let fract = f.expr(ExprKind::Bitcast(fract), TY_F32);
            let (shift, mask, bias) = (lit(f, 23), lit(f, 0xff), lit(f, 126));
            let exp = op(f, BinOp::Shr, bits, shift);
            let exp = op(f, BinOp::BitAnd, exp, mask);
            let exp = op(f, BinOp::Sub, exp, bias);
            let exp = f.expr(ExprKind::Bitcast(exp), TY_I32);
            // Zero, and a subnormal as zero, has both parts zero.
            let (all, least) = (lit(f, 0x7fff_ffff), lit(f, 0x0080_0000));
            let size = op(f, BinOp::BitAnd, bits, all);
            let normal = f.expr(ExprKind::Binary(BinOp::Ge, size, least), TY_BOOL);
            let (no_fract, no_exp) = (f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32), f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32));
            let fract = f.expr(ExprKind::Select(normal, fract, no_fract), TY_F32);
            exps.push(f.expr(ExprKind::Select(normal, exp, no_exp), TY_I32));
            fracts.push(self.coerce(fract, s.ty_id()));
        }
        let parts = if n == 1 {
            vec![fracts[0], exps[0]]
        } else {
            vec![self.f.expr(ExprKind::Construct(fracts), ty), self.f.expr(ExprKind::Construct(exps), second_ty)]
        };
        Ok(self.f.expr(ExprKind::Construct(parts), result))
    }

    /// Shift each octet to the high byte before the final (arithmetic or logical)
    /// shift. This sign-extends without shifting a negative signed integer left.
    fn unpack_bytes(&mut self, arg: &WgslExpr, signed: bool) -> Result<ExprId, GpuError> {
        let v = self.lower_expr(arg)?;
        if !matches!(self.f.ty_of(v), TY_U32 | TY_AINT) {
            return Err(GpuError::ShaderCompile("expected a packed u32".into()));
        }
        let v = self.coerce(v, TY_U32);
        let word = self.capture_value(v);
        let shift = self.f.expr(ExprKind::Lit(IrLit::U32(24)), TY_U32);
        let bytes = [24, 16, 8, 0].map(|n| {
            let left = self.f.expr(ExprKind::Lit(IrLit::U32(n)), TY_U32);
            let high = self.f.expr(ExprKind::Binary(BinOp::Shl, word, left), TY_U32);
            let high = if signed { self.f.expr(ExprKind::Bitcast(high), TY_I32) } else { high };
            self.f.expr(ExprKind::Binary(BinOp::Shr, high, shift), if signed { TY_I32 } else { TY_U32 })
        });
        let ty = self.m.vec_ty(4, if signed { IrScalar::I32 } else { IrScalar::U32 });
        Ok(self.f.expr(ExprKind::Construct(bytes.to_vec()), ty))
    }

    /// Integer products and sums wrap modulo 2^32, including for signed operands.
    /// Native shader dot intrinsics may only support floating-point vectors.
    fn integer_dot(&mut self, a: ExprId, b: ExprId, signed: bool) -> ExprId {
        let ty = self.m.with_scalar(self.f.ty_of(a), IrScalar::U32);
        let [a, b] = [a, b].map(|v| if signed { self.f.expr(ExprKind::Bitcast(v), ty) } else { v });
        let products = self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), ty);
        let sum = self.reduce_lanes(products, BinOp::Add, TY_U32);
        if signed { self.f.expr(ExprKind::Bitcast(sum), TY_I32) } else { sum }
    }

    fn lower_dot(&mut self, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        let a = self.lower_expr(&args[0])?;
        // Evaluate the left operand before any writes in the right operand.
        let a = if self.effect_free(&args[1]) { a } else { self.capture_value(a) };
        let b = self.lower_expr(&args[1])?;
        let mut v = [a, b];
        self.share_type(&mut v, IrScalar::I32)?;
        let ty = self.f.ty_of(v[0]);
        let IrTy::Vec(_, scalar) = *self.m.get(ty) else {
            return Err(GpuError::ShaderCompile("dot requires two vectors".into()));
        };
        if self.f.ty_of(v[1]) != ty || scalar == IrScalar::Bool {
            return Err(GpuError::ShaderCompile("dot requires matching numeric vectors".into()));
        }
        Ok(if scalar.is_int() {
            self.integer_dot(v[0], v[1], scalar.is_signed())
        } else {
            self.f.expr(ExprKind::Builtin(Builtin::Dot, v.to_vec()), scalar.ty_id())
        })
    }

    fn lower_packed(&mut self, op: Packed4x8, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        if args.len() != op.arity() {
            return Err(GpuError::ShaderCompile("wrong argument count for a packed integer builtin".into()));
        }
        Ok(match op {
            Packed4x8::Pack { signed, clamp } => {
                let mut v = self.lower_expr(&args[0])?;
                let ty = self.m.vec_ty(4, if signed { IrScalar::I32 } else { IrScalar::U32 });
                if self.f.ty_of(v) != ty {
                    return Err(GpuError::ShaderCompile(format!("expected {:?}", self.m.get(ty))));
                }
                if clamp {
                    let [lo, hi] = if signed { [IrLit::I32(-128), IrLit::I32(127)] } else { [IrLit::U32(0), IrLit::U32(255)] };
                    let [lo, hi] = [lo, hi].map(|lit| {
                        let scalar = self.f.expr(ExprKind::Lit(lit), if signed { TY_I32 } else { TY_U32 });
                        self.f.expr(ExprKind::Construct(vec![scalar]), ty)
                    });
                    v = self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![v, lo, hi]), ty);
                }
                let u4 = self.m.vec_ty(4, IrScalar::U32);
                if signed { v = self.f.expr(ExprKind::Bitcast(v), u4); }
                if signed || !clamp {
                    let mask = self.f.expr(ExprKind::Lit(IrLit::U32(255)), TY_U32);
                    let mask = self.f.expr(ExprKind::Construct(vec![mask]), u4);
                    v = self.f.expr(ExprKind::Binary(BinOp::BitAnd, v, mask), u4);
                }
                self.pack_fields(v)
            }
            Packed4x8::Unpack { signed } => self.unpack_bytes(&args[0], signed)?,
            Packed4x8::Dot { signed } => {
                let a = self.unpack_bytes(&args[0], signed)?;
                let b = self.unpack_bytes(&args[1], signed)?;
                self.integer_dot(a, b, signed)
            }
        })
    }

    pub(super) fn lower_builtin(&mut self, name: &str, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        if let Some(op) = Packed4x8::builtin(name) {
            return self.lower_packed(op, args);
        }
        if name == "dot" {
            return self.lower_dot(args);
        }
        if name == "arrayLength" {
            if let Some(sp) = self.try_storage_path(&args[0])? {
                let elem_bytes = match &sp.ty {
                    WgslType::Array(elem, _) => wgsl_array_stride(elem, &self.env.checked.structs),
                    _ => 4,
                };
                // Counted in bytes from the array's own start: an element's stride need not be a
                // whole number of words (an f16 has a 2-byte stride, a struct of three f16s a
                // 6-byte one), nor need the array start on a word.
                let words = self.buf_words_expr(sp.binding);
                let two = self.f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
                let bytes = self.f.expr(ExprKind::Binary(BinOp::Shl, words, two), TY_U32);
                let hi = self.f.expr(ExprKind::Builtin(Builtin::Max, vec![bytes, sp.byte_off]), TY_U32);
                let rem_bytes = self.f.expr(ExprKind::Binary(BinOp::Sub, hi, sp.byte_off), TY_U32);
                let div = self.f.expr(ExprKind::Lit(IrLit::U32(elem_bytes.max(1))), TY_U32);
                return Ok(self.f.expr(ExprKind::Binary(BinOp::Div, rem_bytes, div), TY_U32));
            }
            return Ok(self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32));
        }

        if name == "workgroupBarrier" {
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::WorkgroupBarrier, Vec::new()), TY_VOID));
        }
        if name == "workgroupUniformLoad" {
            let inner = match &args[0].kind {
                WgslExprKind::Unary(WgslUnaryOp::AddrOf, place) => place,
                _ => &args[0],
            };
            // A barrier, the load into a temporary, a barrier: every invocation reads one value.
            let barrier = self.f.expr(ExprKind::Builtin(Builtin::WorkgroupBarrier, Vec::new()), TY_VOID);
            self.stmts.push(Stmt::Expr(barrier));
            let atomic = matches!(self.workgroup_type(inner), Some(WgslType::Atomic(_)));
            let v = if atomic { self.lower_atomic("atomicLoad", args)? } else { self.lower_expr(inner)? };
            let ty = self.f.ty_of(v);
            let tmp = self.f.local(shader_ident_id("wul"), 0, ty, false, LocalKind::Temp);
            self.stmts.push(Stmt::Local(tmp, v));
            let barrier = self.f.expr(ExprKind::Builtin(Builtin::WorkgroupBarrier, Vec::new()), TY_VOID);
            self.stmts.push(Stmt::Expr(barrier));
            return Ok(self.f.expr(ExprKind::Local(tmp), ty));
        }
        if matches!(name, "storageBarrier" | "textureBarrier") {
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::Barrier, Vec::new()), TY_VOID));
        }

        if name.starts_with("atomic") {
            return self.lower_atomic(name, args);
        }

        if name.starts_with("texture") {
            return self.lower_texture_builtin(name, args);
        }

        let mut a = self.lower_operands(args, false)?;
        if name.starts_with("unpack") { a[0] = self.coerce(a[0], TY_U32); }
        // The arguments after these have types of their own.
        let values = match name {
            "ldexp" => 1,
            "select" => 2,
            "extractBits" | "insertBits" => a.len() - 2,
            _ => a.len(),
        };
        let default = match name {
            "abs" | "clamp" | "max" | "min" | "sign" | "select" | "countLeadingZeros" | "countOneBits" | "countTrailingZeros"
            | "extractBits" | "firstLeadingBit" | "firstTrailingBit" | "insertBits" | "reverseBits" => IrScalar::I32,
            _ => IrScalar::F32,
        };
        let t0 = self.share_type(&mut a[..values], default)?;
        self.check_limits(name, args, t0)?;
        if let Some(v) = self.lower_math(name, &a, t0) { return Ok(v); }

        // WGSL select(false_val, true_val, cond) -> IrModule::Select(cond, true_val, false_val)
        if name == "select" {
            let fv = self.coerce(a[0], t0);
            let tv = self.coerce(a[1], t0);
            return Ok(self.f.expr(ExprKind::Select(a[2], tv, fv), t0));
        }
        if name == "saturate" {
            let v = self.coerce(a[0], t0);
            let z0 = self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
            let o0 = self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
            let z = self.coerce(z0, t0);
            let o = self.coerce(o0, t0);
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![v, z, o]), t0));
        }
        if matches!(name, "fwidth" | "fwidthCoarse" | "fwidthFine") {
            let v = self.coerce(a[0], t0);
            let dx = self.f.expr(ExprKind::Builtin(Builtin::Dpdx, vec![v]), t0);
            let adx = self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![dx]), t0);
            let dy = self.f.expr(ExprKind::Builtin(Builtin::Dpdy, vec![v]), t0);
            let ady = self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![dy]), t0);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Add, adx, ady), t0));
        }
        if matches!(name, "modf" | "frexp") {
            let v = self.coerce(a[0], t0);
            let v = self.capture_value(v);
            return self.split_float(v, name == "frexp");
        }
        if matches!(name, "any" | "all") {
            let op = if name == "all" { BinOp::LogicAnd } else { BinOp::LogicOr };
            return Ok(self.reduce_lanes(a[0], op, TY_BOOL));
        }

        let (op, ret_ty) = match name {
            "atan2" => (Builtin::Atan2, t0),
            "cross" => (Builtin::Cross, t0),
            "dpdx" | "dpdxCoarse" | "dpdxFine" => (Builtin::Dpdx, t0),
            "dpdy" | "dpdyCoarse" | "dpdyFine" => (Builtin::Dpdy, t0),
            "fma" => (Builtin::Fma, t0),
            "inverseSqrt" => (Builtin::InverseSqrt, t0),
            "smoothstep" => (Builtin::Smoothstep, t0),
            "step" => (Builtin::Step, t0),
            "countOneBits" => (Builtin::PopCount, t0),
            "reverseBits" => (Builtin::BitReverse, t0),
            "extractBits" => (Builtin::ExtractBits, t0),
            "pack2x16float" => (Builtin::PackHalf2, TY_U32),
            "unpack2x16float" => (Builtin::Unpack2x16Float, self.env.vec2f),
            "unpack2x16unorm" => (Builtin::Unpack2x16Unorm, self.env.vec2f),
            "unpack2x16snorm" => (Builtin::Unpack2x16Snorm, self.env.vec2f),
            "unpack4x8unorm" => (Builtin::Unpack4x8Unorm, self.env.vec4f),
            "unpack4x8snorm" => (Builtin::Unpack4x8Snorm, self.env.vec4f),
            _ => {
                let op = crate::lower::math_builtin(name)
                    .ok_or_else(|| GpuError::ShaderCompile(format!("unknown WGSL builtin '{name}'")))?;
                (op, t0)
            }
        };
        let coerced = if crate::lower::coerce_to_result(op) || matches!(op, Builtin::Fma | Builtin::Cross) {
            a.into_iter().map(|e| self.coerce(e, ret_ty)).collect()
        } else {
            a.into_iter().map(|e| { let ct = self.concretize_ty(self.f.ty_of(e)); self.coerce(e, ct) }).collect()
        };
        Ok(self.f.expr(ExprKind::Builtin(op, coerced), ret_ty))
    }

    /// A texel position: an abstract one is signed, and can lie outside of the texture.
    fn lower_signed(&mut self, e: &WgslExpr) -> Result<ExprId, GpuError> {
        let v = self.lower_expr(e)?;
        let ty = match self.f.ty_of(v) {
            TY_AINT => TY_I32,
            ty if self.abstracts.contains_key(&v) => self.m.vec_ty(self.m.lanes(ty) as u8, IrScalar::I32),
            _ => return Ok(v),
        };
        Ok(self.coerce(v, ty))
    }

    /// The type of `place`, a part of a module variable.
    fn workgroup_type(&self, place: &WgslExpr) -> Option<&WgslType> {
        let checked = self.env.checked;
        match &place.kind {
            WgslExprKind::Ident(n) => checked.globals.iter().find(|g| g.name == *n).map(|g| &g.ty),
            WgslExprKind::Index(of, _) => match self.workgroup_type(of)? {
                WgslType::Array(elem, _) => Some(elem),
                _ => None,
            },
            WgslExprKind::Field(of, name) => match self.workgroup_type(of)? {
                WgslType::Struct(i) => checked.structs[*i].fields.iter().find(|f| f.name == *name).map(|f| &f.ty),
                _ => None,
            },
            _ => None,
        }
    }

    fn lower_atomic(&mut self, name: &str, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        let (place, elem_ty) = if let Some(sp) = self.try_storage_path(&args[0])? {
            let two = self.f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
            let word_idx = self.f.expr(ExprKind::Binary(BinOp::Shr, sp.byte_off, two), TY_U32);
            let p = self.clamped_word_place(sp.binding, word_idx);
            let et = match sp.ty {
                WgslType::Atomic(s) | WgslType::Scalar(s) => s.ty_id(),
                _ => TY_U32,
            };
            (p, et)
        } else {
            let inner = match &args[0].kind {
                WgslExprKind::Unary(WgslUnaryOp::AddrOf, x) => x.as_ref(),
                _ => &args[0],
            };
            let p = self.lower_expr(inner)?;
            (p, self.f.ty_of(p))
        };

        if name == "atomicLoad" {
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::AtomicLoad, vec![place]), elem_ty));
        }
        let at = self.stmts.len();
        let v = self.lower_expr(&args[1])?;
        let v = self.coerce(v, elem_ty);
        let place = if args[1..].iter().all(|a| self.effect_free(a)) { place } else { self.ahead(at, |me| me.hold_place(place)) };
        if name == "atomicStore" {
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::AtomicStore, vec![place, v]), TY_VOID));
        }
        if name == "atomicCompareExchangeWeak" {
            let v = self.hold(v);
            let desired = self.lower_expr(&args[2])?;
            let desired = self.coerce(desired, elem_ty);
            let old = self.f.expr(ExprKind::Builtin(Builtin::AtomicCas, vec![place, v, desired]), elem_ty);
            let old = self.capture_value(old);
            let eq = self.f.expr(ExprKind::Binary(BinOp::Eq, old, v), TY_BOOL);
            let res_ty = if elem_ty == TY_I32 { self.env.cas_i32 } else { self.env.cas_u32 };
            return Ok(self.f.expr(ExprKind::Construct(vec![old, eq]), res_ty));
        }
        let op = match name {
            "atomicAdd" => Builtin::AtomicAdd,
            "atomicSub" => Builtin::AtomicSub,
            "atomicMin" => Builtin::AtomicMin,
            "atomicMax" => Builtin::AtomicMax,
            "atomicAnd" => Builtin::AtomicAnd,
            "atomicOr" => Builtin::AtomicOr,
            "atomicXor" => Builtin::AtomicXor,
            "atomicExchange" => Builtin::AtomicExch,
            _ => return Err(GpuError::ShaderCompile(format!("unknown WGSL atomic '{name}'"))),
        };
        Ok(self.f.expr(ExprKind::Builtin(op, vec![place, v]), elem_ty))
    }

    fn lower_texture_builtin(&mut self, name: &str, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        let tex_name = match &args[0].kind {
            WgslExprKind::Ident(n) => n.as_str(),
            _ => return Err(GpuError::ShaderCompile("WGSL texture call expects a texture identifier".into())),
        };
        let &TextureVar { global: tg, ty: tex_ty, tex_type: tt, texel, sampled } = self.env.vars.textures.get(tex_name).ok_or_else(|| {
            GpuError::ShaderCompile(format!("unknown WGSL texture '{tex_name}'"))
        })?;
        let tex_e = self.f.expr(ExprKind::Global(tg), tex_ty);

        if name == "textureDimensions" {
            let sz_ty = match tt {
                TextureType::Texture3d => self.env.vec3u,
                _ => self.m.vec_ty(2, IrScalar::U32),
            };
            let mut size = self.f.expr(ExprKind::TexSize(tex_e), sz_ty);
            if let Some(level) = args.get(1) {
                let level = self.lower_signed(level)?;
                let level = self.coerce(level, TY_U32);
                // The shift must be defined for a level that the texture does not have.
                let last = self.f.expr(ExprKind::Lit(IrLit::U32(31)), TY_U32);
                let level = self.f.expr(ExprKind::Builtin(Builtin::Min, vec![level, last]), TY_U32);
                let shift = self.f.expr(ExprKind::Construct(vec![level]), sz_ty);
                let scaled = self.f.expr(ExprKind::Binary(BinOp::Shr, size, shift), sz_ty);
                let one = self.f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
                let ones = self.f.expr(ExprKind::Construct(vec![one]), sz_ty);
                size = self.f.expr(ExprKind::Builtin(Builtin::Max, vec![scaled, ones]), sz_ty);
            }
            return Ok(if tt == TextureType::Texture1d {
                self.f.expr(ExprKind::Swizzle(size, [0; 4], 1), TY_U32)
            } else { size });
        }
        if matches!(name, "textureNumLevels" | "textureNumLayers") {
            let query = self.view_query(name, args)?;
            return Ok(self.f.expr(ExprKind::Builtin(query, vec![tex_e]), TY_U32));
        }
        if name == "textureNumSamples" {
            if sampled != Some(SampledTextureKind::Multisampled) {
                return Err(GpuError::ShaderCompile(format!("'{name}' cannot query '{tex_name}'")));
            }
            // WebGPU has one multisample count.
            return Ok(self.f.expr(ExprKind::Lit(IrLit::U32(4)), TY_U32));
        }
        if name == "textureStore" || (name == "textureLoad" && sampled.is_none()) {
            let array = tt == TextureType::Texture2dArray;
            let value = 2 + usize::from(array);
            if sampled.is_some() || args.len() != value + usize::from(name == "textureStore") {
                return Err(GpuError::ShaderCompile(format!("invalid storage texture arguments to '{name}'")));
            }
            let coord = self.lower_signed(&args[1])?;
            let u2 = self.m.vec_ty(2, IrScalar::U32);
            let coord = match tt {
                TextureType::Texture1d => {
                    let x = self.coerce(coord, TY_U32);
                    let zero = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                    self.f.expr(ExprKind::Construct(vec![x, zero]), u2)
                }
                TextureType::Texture2dArray => {
                    let xy = self.coerce(coord, u2);
                    let layer = self.lower_signed(&args[2])?;
                    let z = self.coerce(layer, TY_U32);
                    let xyz = self.f.expr(ExprKind::Construct(vec![xy, z]), self.env.vec3u);
                    // Metal addresses the layer separately. Evaluate the coordinate only once.
                    let tmp = self.f.local(shader_ident_id("texel"), 0, self.env.vec3u, false, LocalKind::Temp);
                    self.stmts.push(Stmt::Local(tmp, xyz));
                    self.f.expr(ExprKind::Local(tmp), self.env.vec3u)
                }
                TextureType::Texture3d => self.coerce(coord, self.env.vec3u),
                _ => self.coerce(coord, u2),
            };
            if name == "textureLoad" {
                return Ok(self.f.expr(ExprKind::Builtin(Builtin::StorageTextureRead, vec![tex_e, coord]), self.m.vec_ty(4, texel)));
            }
            let val = self.lower_expr(&args[value])?;
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::StorageTextureWrite, vec![tex_e, coord, val]), TY_VOID));
        }
        if name == "textureLoad" {
            let coord = self.lower_signed(&args[1])?;
            let coord = if tt == TextureType::Texture1d {
                let x = self.coerce(coord, TY_U32);
                let zero = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                let u2 = self.m.vec_ty(2, IrScalar::U32);
                self.f.expr(ExprKind::Construct(vec![x, zero]), u2)
            } else { coord };
            let (layer, lod) = if sampled == Some(SampledTextureKind::Multisampled) {
                let [_, _, index] = args else {
                    return Err(GpuError::ShaderCompile("multisampled textureLoad takes a sample index".into()));
                };
                let sample = self.lower_expr(index)?;
                if !matches!(self.f.ty_of(sample), TY_I32 | TY_U32 | TY_AINT) {
                    return Err(GpuError::ShaderCompile("expected an integer sample index".into()));
                }
                // The HAL supplies the resolved image. It has only level zero.
                // Evaluate index side effects even though the samples are no longer distinct.
                if !self.effect_free(index) {
                    self.stmts.push(Stmt::Expr(sample));
                }
                (NO_EXPR, self.f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32))
            } else if matches!(tt, TextureType::Texture2dArray | TextureType::TextureDepthArray) && args.len() >= 4 {
                (self.lower_expr(&args[2])?, self.lower_expr(&args[3])?)
            } else if args.len() >= 3 {
                (NO_EXPR, self.lower_expr(&args[2])?)
            } else {
                (NO_EXPR, self.f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32))
            };
            // Bounds checks use integer min/max. Materialize abstract arguments before
            // those operations so the backend never treats an integer literal as a float.
            let layer = if layer != NO_EXPR && self.f.ty_of(layer) == TY_AINT { self.coerce(layer, TY_I32) } else { layer };
            let lod = if self.f.ty_of(lod) == TY_AINT { self.coerce(lod, TY_I32) } else { lod };
            let ret = if matches!(tt, TextureType::TextureDepth | TextureType::TextureDepthArray) { TY_F32 } else { self.m.vec_ty(4, texel) };
            return Ok(self.f.expr(ExprKind::TexLoad(tex_e, coord, layer, lod), ret));
        }

        // An arrayed texture's layer shifts the arguments after it.
        let arg = |i: usize| args.get(i).ok_or_else(|| GpuError::ShaderCompile(format!("WGSL '{name}' misses an argument")));
        let smp_name = match &args[1].kind {
            WgslExprKind::Ident(n) => n.as_str(),
            _ => return Err(GpuError::ShaderCompile("WGSL textureSample expects a sampler identifier".into())),
        };
        let slot = *self.env.vars.samplers.get(smp_name).ok_or_else(|| {
            GpuError::ShaderCompile(format!("unknown WGSL sampler '{smp_name}'"))
        })?;
        let mut coord = self.lower_expr(&args[2])?;
        let tt = if tt == TextureType::Texture1d {
            let x = self.coerce(coord, TY_F32);
            let half = self.f.expr(ExprKind::Lit(IrLit::F32(0.5)), TY_F32);
            coord = self.f.expr(ExprKind::Construct(vec![x, half]), self.env.vec2f);
            TextureType::Texture2d
        } else { tt };
        let arrayed = matches!(tt, TextureType::Texture2dArray | TextureType::TextureDepthArray);
        let mut next_arg = 3usize;
        if arrayed {
            let layer = self.lower_expr(arg(next_arg)?)?;
            let lf = self.coerce(layer, TY_F32);
            let x = self.f.expr(ExprKind::Swizzle(coord, [0, 0, 0, 0], 1), TY_F32);
            let y = self.f.expr(ExprKind::Swizzle(coord, [1, 0, 0, 0], 1), TY_F32);
            coord = self.f.expr(ExprKind::Construct(vec![x, y, lf]), self.env.vec3f);
            next_arg += 1;
        }
        if name == "textureSampleBaseClampToEdge" {
            // Coordinates stay half a texel inside the edges, so a filter never wraps.
            let vec2f = self.env.vec2f;
            let size_ty = self.m.vec_ty(2, IrScalar::U32);
            let size = self.f.expr(ExprKind::TexSize(tex_e), size_ty);
            let size = self.f.expr(ExprKind::Convert(size), vec2f);
            let [half, one] = [0.5, 1.0].map(|v| {
                let v = self.f.expr(ExprKind::Lit(IrLit::F32(v)), TY_F32);
                self.f.expr(ExprKind::Construct(vec![v, v]), vec2f)
            });
            let edge = self.f.expr(ExprKind::Binary(BinOp::Div, half, size), vec2f);
            let far = self.f.expr(ExprKind::Binary(BinOp::Sub, one, edge), vec2f);
            coord = self.coerce(coord, vec2f);
            coord = self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![coord, edge, far]), vec2f);
        }
        let (kind, lod, dx, dy, reference, ret_ty) = match name {
            "textureSampleBaseClampToEdge" => {
                let level = self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
                (SampleKind::Lod, level, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f)
            }
            "textureSample" => (SampleKind::Implicit, NO_EXPR, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f),
            "textureSampleLevel" => {
                let l = self.lower_expr(arg(next_arg)?)?;
                let l = self.coerce(l, TY_F32);
                (SampleKind::Lod, l, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f)
            }
            "textureSampleBias" => {
                let b = self.lower_expr(arg(next_arg)?)?;
                let b = self.coerce(b, TY_F32);
                (SampleKind::Bias, b, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f)
            }
            "textureSampleGrad" => {
                let gx = self.lower_expr(arg(next_arg)?)?;
                let gy = self.lower_expr(arg(next_arg + 1)?)?;
                (SampleKind::Grad, NO_EXPR, gx, gy, NO_EXPR, self.env.vec4f)
            }
            "textureSampleCompare" | "textureSampleCompareLevel" => {
                let r = self.lower_expr(arg(next_arg)?)?;
                let r = self.coerce(r, TY_F32);
                (SampleKind::CompareLevel0, NO_EXPR, NO_EXPR, NO_EXPR, r, TY_F32)
            }
            _ => return Err(GpuError::ShaderCompile(format!("unsupported WGSL texture op '{name}'"))),
        };
        Ok(self.f.expr(
            ExprKind::Sample(Box::new(IrSample {
                tex: tex_e,
                tex_type: tt,
                sampler: slot,
                kind,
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

    fn reduce_lanes(&mut self, v: ExprId, op: BinOp, ty: TyId) -> ExprId {
        let lanes = self.m.lanes(self.f.ty_of(v));
        if lanes <= 1 {
            return v;
        }
        let v = self.capture_value(v);
        let mut acc = self.f.expr(ExprKind::Swizzle(v, [0, 0, 0, 0], 1), ty);
        for k in 1..lanes {
            let l = self.f.expr(ExprKind::Swizzle(v, [k as u8, 0, 0, 0], 1), ty);
            acc = self.f.expr(ExprKind::Binary(op, acc, l), ty);
        }
        acc
    }
}
