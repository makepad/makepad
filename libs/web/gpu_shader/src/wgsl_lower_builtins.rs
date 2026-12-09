#![forbid(unsafe_code)]

//! WGSL builtins (`arrayLength`, barriers, atomics, textures, math) for `WgslCtx`.

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::GpuError;

use crate::shader_ident_id;
use crate::wgsl_ast::{WgslExpr, WgslExprKind, WgslUnaryOp};
use crate::wgsl_check::{wgsl_array_stride, WgslType};
use crate::wgsl_lower::WgslCtx;

impl<'a, 'b> WgslCtx<'a, 'b> {
    pub(super) fn lower_builtin(&mut self, name: &str, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        if name == "arrayLength" && args.len() == 1 {
            if let Some(sp) = self.try_storage_path(&args[0])? {
                let elem_bytes = match &sp.ty {
                    WgslType::Array(elem, _) => wgsl_array_stride(elem, &self.env.checked.structs),
                    _ => 4,
                };
                let words = self.buf_words_expr(sp.binding);
                let two = self.f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
                let base_words = self.f.expr(ExprKind::Binary(BinOp::Shr, sp.byte_off, two), TY_U32);
                let hi = self.f.expr(ExprKind::Builtin(Builtin::Max, vec![words, base_words]), TY_U32);
                let rem = self.f.expr(ExprKind::Binary(BinOp::Sub, hi, base_words), TY_U32);
                // Counted in bytes: an element's stride need not be a whole number of words
                // (an f16 has a 2-byte stride, a struct of three f16s a 6-byte one).
                let four = self.f.expr(ExprKind::Lit(IrLit::U32(4)), TY_U32);
                let rem_bytes = self.f.expr(ExprKind::Binary(BinOp::Mul, rem, four), TY_U32);
                let div = self.f.expr(ExprKind::Lit(IrLit::U32(elem_bytes.max(1))), TY_U32);
                return Ok(self.f.expr(ExprKind::Binary(BinOp::Div, rem_bytes, div), TY_U32));
            }
            return Ok(self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32));
        }

        if name == "workgroupBarrier" {
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::WorkgroupBarrier, Vec::new()), TY_VOID));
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

        let mut a = Vec::with_capacity(args.len());
        for arg in args {
            a.push(self.lower_expr(arg)?);
        }
        let t0 = a.first().map(|&e| self.concretize_ty(self.f.ty_of(e))).unwrap_or(TY_F32);

        // WGSL select(false_val, true_val, cond) -> IrModule::Select(cond, true_val, false_val)
        if name == "select" && a.len() == 3 {
            let ty = self.common_type(self.f.ty_of(a[0]), self.f.ty_of(a[1]));
            let fv = self.coerce(a[0], ty);
            let tv = self.coerce(a[1], ty);
            return Ok(self.f.expr(ExprKind::Select(a[2], tv, fv), ty));
        }
        if name == "saturate" && a.len() == 1 {
            let v = self.coerce(a[0], t0);
            let z0 = self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
            let o0 = self.f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
            let z = self.coerce(z0, t0);
            let o = self.coerce(o0, t0);
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![v, z, o]), t0));
        }
        if matches!(name, "fwidth" | "fwidthCoarse" | "fwidthFine") && a.len() == 1 {
            let v = self.coerce(a[0], t0);
            let dx = self.f.expr(ExprKind::Builtin(Builtin::Dpdx, vec![v]), t0);
            let adx = self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![dx]), t0);
            let dy = self.f.expr(ExprKind::Builtin(Builtin::Dpdy, vec![v]), t0);
            let ady = self.f.expr(ExprKind::Builtin(Builtin::Abs, vec![dy]), t0);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Add, adx, ady), t0));
        }
        if name == "reflect" && a.len() == 2 {
            let (i, n) = (self.coerce(a[0], t0), self.coerce(a[1], t0));
            let d = self.f.expr(ExprKind::Builtin(Builtin::Dot, vec![n, i]), TY_F32);
            let two = self.f.expr(ExprKind::Lit(IrLit::F32(2.0)), TY_F32);
            let k = self.f.expr(ExprKind::Binary(BinOp::Mul, two, d), TY_F32);
            let kv = self.coerce(k, t0);
            let p = self.f.expr(ExprKind::Binary(BinOp::Mul, kv, n), t0);
            return Ok(self.f.expr(ExprKind::Binary(BinOp::Sub, i, p), t0));
        }
        if name == "any" && a.len() == 1 {
            return Ok(self.reduce_bools(a[0], self.m.lanes(t0), false));
        }
        if name == "all" && a.len() == 1 {
            return Ok(self.reduce_bools(a[0], self.m.lanes(t0), true));
        }

        let (op, ret_ty) = match name {
            "abs" => (Builtin::Abs, t0),
            "acos" => (Builtin::Acos, t0),
            "acosh" => (Builtin::Acosh, t0),
            "asin" => (Builtin::Asin, t0),
            "asinh" => (Builtin::Asinh, t0),
            "atan" => (Builtin::Atan, t0),
            "atanh" => (Builtin::Atanh, t0),
            "atan2" => (Builtin::Atan2, t0),
            "ceil" => (Builtin::Ceil, t0),
            "clamp" => (Builtin::Clamp, t0),
            "cos" => (Builtin::Cos, t0),
            "cosh" => (Builtin::Cosh, t0),
            "cross" => (Builtin::Cross, self.env.vec3f),
            "degrees" => (Builtin::Degrees, t0),
            "distance" => (Builtin::Distance, TY_F32),
            "dot" => (Builtin::Dot, TY_F32),
            "dpdx" | "dpdxCoarse" | "dpdxFine" => (Builtin::Dpdx, t0),
            "dpdy" | "dpdyCoarse" | "dpdyFine" => (Builtin::Dpdy, t0),
            "exp" => (Builtin::Exp, t0),
            "exp2" => (Builtin::Exp2, t0),
            "floor" => (Builtin::Floor, t0),
            "fma" => (Builtin::Fma, t0),
            "fract" => (Builtin::Fract, t0),
            "inverseSqrt" => (Builtin::InverseSqrt, t0),
            "length" => (Builtin::Length, TY_F32),
            "log" => (Builtin::Log, t0),
            "log2" => (Builtin::Log2, t0),
            "max" => (Builtin::Max, t0),
            "min" => (Builtin::Min, t0),
            "mix" => (Builtin::Mix, t0),
            "normalize" => (Builtin::Normalize, t0),
            "pow" => (Builtin::Pow, t0),
            "radians" => (Builtin::Radians, t0),
            "round" => (Builtin::Round, t0),
            "sign" => (Builtin::Sign, t0),
            "sin" => (Builtin::Sin, t0),
            "sinh" => (Builtin::Sinh, t0),
            "smoothstep" => (Builtin::Smoothstep, self.concretize_ty(self.f.ty_of(*a.last().unwrap_or(&a[0])))),
            "sqrt" => (Builtin::Sqrt, t0),
            "step" => (Builtin::Step, self.concretize_ty(self.f.ty_of(*a.last().unwrap_or(&a[0])))),
            "tan" => (Builtin::Tan, t0),
            "tanh" => (Builtin::Tanh, t0),
            "trunc" => (Builtin::Trunc, t0),
            "countOneBits" => (Builtin::PopCount, t0),
            "countLeadingZeros" => (Builtin::Clz, t0),
            "reverseBits" => (Builtin::BitReverse, t0),
            "extractBits" => (Builtin::ExtractBits, t0),
            "pack2x16float" => (Builtin::PackHalf2, TY_U32),
            "unpack2x16float" => (Builtin::Unpack2x16Float, self.env.vec2f),
            "unpack2x16unorm" => (Builtin::Unpack2x16Unorm, self.env.vec2f),
            "unpack2x16snorm" => (Builtin::Unpack2x16Snorm, self.env.vec2f),
            "unpack4x8unorm" => (Builtin::Unpack4x8Unorm, self.env.vec4f),
            "unpack4x8snorm" => (Builtin::Unpack4x8Snorm, self.env.vec4f),
            _ => return Err(GpuError::ShaderCompile(format!("unknown WGSL builtin '{name}'"))),
        };
        let coerced = if matches!(op, Builtin::Min | Builtin::Max | Builtin::Clamp | Builtin::Mix | Builtin::Step | Builtin::Smoothstep | Builtin::Pow | Builtin::Atan2 | Builtin::Fma) {
            a.into_iter().map(|e| self.coerce(e, ret_ty)).collect()
        } else {
            a.into_iter().map(|e| { let ct = self.concretize_ty(self.f.ty_of(e)); self.coerce(e, ct) }).collect()
        };
        Ok(self.f.expr(ExprKind::Builtin(op, coerced), ret_ty))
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
        let v = self.lower_expr(&args[1])?;
        let v = self.coerce(v, elem_ty);
        if name == "atomicStore" {
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::AtomicStore, vec![place, v]), TY_VOID));
        }
        if name == "atomicCompareExchangeWeak" {
            let desired = self.lower_expr(&args[2])?;
            let desired = self.coerce(desired, elem_ty);
            let old = self.f.expr(ExprKind::Builtin(Builtin::AtomicCas, vec![place, v, desired]), elem_ty);
            let eq = self.f.expr(ExprKind::Binary(BinOp::Eq, old, v), TY_BOOL);
            let res_ty = if elem_ty == TY_I32 { self.env.cas_struct_i32.unwrap() } else { self.env.cas_struct_u32.unwrap() };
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
        let &(tg, tex_ty, tt, is_storage) = self.env.textures.get(tex_name).ok_or_else(|| {
            GpuError::ShaderCompile(format!("unknown WGSL texture '{tex_name}'"))
        })?;
        let tex_e = self.f.expr(ExprKind::Global(tg), tex_ty);

        if name == "textureDimensions" {
            let sz_ty = match tt {
                TextureType::Texture3d => self.env.vec3u,
                _ => self.m.vec_ty(2, IrScalar::U32),
            };
            return Ok(self.f.expr(ExprKind::TexSize(tex_e), sz_ty));
        }
        if name == "textureStore" {
            let coord = self.lower_expr(&args[1])?;
            let u2 = self.m.vec_ty(2, IrScalar::U32);
            let coord = self.coerce(coord, u2);
            let val = self.lower_expr(&args[2])?;
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::StorageTextureWrite, vec![tex_e, coord, val]), TY_VOID));
        }
        if name == "textureLoad" {
            let coord = self.lower_expr(&args[1])?;
            if is_storage {
                let u2 = self.m.vec_ty(2, IrScalar::U32);
                let c = self.coerce(coord, u2);
                return Ok(self.f.expr(ExprKind::Builtin(Builtin::StorageTextureRead, vec![tex_e, c]), self.env.vec4f));
            }
            let (layer, lod) = if matches!(tt, TextureType::Texture2dArray | TextureType::TextureDepthArray) && args.len() >= 4 {
                (self.lower_expr(&args[2])?, self.lower_expr(&args[3])?)
            } else if args.len() >= 3 {
                (NO_EXPR, self.lower_expr(&args[2])?)
            } else {
                (NO_EXPR, self.f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32))
            };
            let ret = if matches!(tt, TextureType::TextureDepth | TextureType::TextureDepthArray) { TY_F32 } else { self.env.vec4f };
            return Ok(self.f.expr(ExprKind::TexLoad(tex_e, coord, layer, lod), ret));
        }

        let smp_name = match &args[1].kind {
            WgslExprKind::Ident(n) => n.as_str(),
            _ => return Err(GpuError::ShaderCompile("WGSL textureSample expects a sampler identifier".into())),
        };
        let slot = *self.env.samplers.get(smp_name).ok_or_else(|| {
            GpuError::ShaderCompile(format!("unknown WGSL sampler '{smp_name}'"))
        })?;
        let mut coord = self.lower_expr(&args[2])?;
        let arrayed = matches!(tt, TextureType::Texture2dArray | TextureType::TextureDepthArray);
        let mut next_arg = 3usize;
        if arrayed && args.len() > next_arg {
            let layer = self.lower_expr(&args[next_arg])?;
            let lf = self.coerce(layer, TY_F32);
            let x = self.f.expr(ExprKind::Swizzle(coord, [0, 0, 0, 0], 1), TY_F32);
            let y = self.f.expr(ExprKind::Swizzle(coord, [1, 0, 0, 0], 1), TY_F32);
            coord = self.f.expr(ExprKind::Construct(vec![x, y, lf]), self.env.vec3f);
            next_arg += 1;
        }
        let (kind, lod, dx, dy, reference, ret_ty) = match name {
            "textureSample" => (SampleKind::Implicit, NO_EXPR, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f),
            "textureSampleLevel" => {
                let l = self.lower_expr(&args[next_arg])?;
                let l = self.coerce(l, TY_F32);
                (SampleKind::Lod, l, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f)
            }
            "textureSampleBias" => {
                let b = self.lower_expr(&args[next_arg])?;
                let b = self.coerce(b, TY_F32);
                (SampleKind::Bias, b, NO_EXPR, NO_EXPR, NO_EXPR, self.env.vec4f)
            }
            "textureSampleGrad" => {
                let gx = self.lower_expr(&args[next_arg])?;
                let gy = self.lower_expr(&args[next_arg + 1])?;
                (SampleKind::Grad, NO_EXPR, gx, gy, NO_EXPR, self.env.vec4f)
            }
            "textureSampleCompare" | "textureSampleCompareLevel" => {
                let r = self.lower_expr(&args[next_arg])?;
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

    fn reduce_bools(&mut self, v: ExprId, lanes: u32, is_all: bool) -> ExprId {
        if lanes <= 1 {
            return v;
        }
        let op = if is_all { BinOp::LogicAnd } else { BinOp::LogicOr };
        let mut acc = self.f.expr(ExprKind::Swizzle(v, [0, 0, 0, 0], 1), TY_BOOL);
        for k in 1..lanes {
            let l = self.f.expr(ExprKind::Swizzle(v, [k as u8, 0, 0, 0], 1), TY_BOOL);
            acc = self.f.expr(ExprKind::Binary(op, acc, l), TY_BOOL);
        }
        acc
    }
}
