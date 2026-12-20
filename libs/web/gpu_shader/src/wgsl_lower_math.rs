#![forbid(unsafe_code)]

//! WGSL's numeric builtins that the shader backends lack, from simpler operations, and the
//! type that a builtin's arguments share.

use makepad_shader::shader_ir::*;
use makepad_web_types::GpuError;

use crate::matrix;
use crate::wgsl_check::WgslType;
use crate::wgsl_const::{convert_to, CVal, Fault};
use crate::wgsl_lower::WgslCtx;

impl<'a, 'b> WgslCtx<'a, 'b> {
    /// The type that `values` share: the concrete one, or that of `default` scalars when all are
    /// abstract. An abstract vector was lowered to its default type, so it is lowered again to
    /// this one.
    pub(super) fn share_type(&mut self, values: &mut [ExprId], default: IrScalar) -> Result<TyId, GpuError> {
        let types: Vec<TyId> = values.iter().map(|&v| self.f.ty_of(v)).collect();
        // Abstract integers took i32, so only those can still need another type.
        let settled = match self.m.scalar_of(types[0]) {
            Some(IrScalar::I32) => default == IrScalar::I32,
            scalar => scalar.is_some(),
        };
        if settled && types.iter().all(|t| *t == types[0]) { return Ok(types[0]); }
        let constants: Vec<Option<CVal>> = values.iter().map(|v| self.abstracts.get(v).cloned()).collect();
        let concrete = types.iter().zip(&constants).filter(|(ty, c)| c.is_none() && !self.m.is_abstract(**ty)).map(|(ty, _)| *ty).next();
        let scalar = match concrete {
            Some(ty) => match self.m.scalar_of(ty) {
                Some(scalar) => scalar,
                None => return Ok(ty),
            },
            None if types.iter().any(|&ty| ty == TY_AFLOAT || self.m.scalar_of(ty) == Some(IrScalar::F32)) => IrScalar::F32,
            None => default,
        };
        for (value, constant) in values.iter_mut().zip(constants) {
            let Some(CVal::Vec(lanes)) = constant else { continue };
            let ty = WgslType::Vec(lanes.len() as u8, scalar);
            match convert_to(&CVal::Vec(lanes), &ty) {
                Ok(c) => if let Some(id) = self.const_expr(&c)? { *value = id; },
                Err(Fault::Error(msg)) => return Err(GpuError::ShaderCompile(format!("WGSL const-expression: {msg}"))),
                Err(Fault::NotConst) => {}
            }
        }
        if let Some(ty @ IrTy::Mat(..)) = concrete.map(|ty| self.m.get(ty).clone()) { return Ok(self.m.ty(ty)); }
        Ok(match types.iter().map(|&ty| self.m.lanes(ty)).max() {
            Some(lanes @ 2..) => self.m.vec_ty(lanes as u8, scalar),
            _ => scalar.ty_id(),
        })
    }

    fn op(&mut self, op: BinOp, a: ExprId, b: ExprId) -> ExprId {
        let ty = self.f.ty_of(a);
        self.f.expr(ExprKind::Binary(op, a, b), ty)
    }

    fn apply(&mut self, op: Builtin, args: Vec<ExprId>) -> ExprId {
        let ty = self.f.ty_of(args[0]);
        self.f.expr(ExprKind::Builtin(op, args), ty)
    }

    /// `n` in each lane of `ty`.
    fn every(&mut self, n: f64, ty: TyId) -> ExprId {
        let (lit, of) = match self.m.scalar_of(ty) {
            Some(IrScalar::U32) => (IrLit::U32(n as u32), TY_U32),
            Some(IrScalar::I32) => (IrLit::I32(n as i32), TY_I32),
            Some(IrScalar::F16) => (IrLit::F16(n as f32), TY_F16),
            _ => (IrLit::F32(n as f32), TY_F32),
        };
        let lit = self.f.expr(ExprKind::Lit(lit), of);
        self.coerce(lit, ty)
    }

    /// The zeros above the highest set bit of each lane: the backends count one lane at a time.
    fn leading_zeros(&mut self, v: ExprId) -> ExprId {
        let ty = self.f.ty_of(v);
        let lanes = self.m.lanes(ty) as u8;
        if lanes == 1 { return self.apply(Builtin::Clz, vec![v]); }
        let lane = self.m.scalar_of(ty).map_or(TY_U32, IrScalar::ty_id);
        let v = self.capture_value(v);
        let counts = (0..lanes).map(|i| {
            let v = self.f.expr(ExprKind::Swizzle(v, [i, 0, 0, 0], 1), lane);
            self.apply(Builtin::Clz, vec![v])
        }).collect();
        self.f.expr(ExprKind::Construct(counts), ty)
    }

    /// The lanes of an unsigned vector, as fields of `32 / lanes` bits from the lowest up.
    pub(super) fn pack_fields(&mut self, fields: ExprId) -> ExprId {
        let lanes = self.m.lanes(self.f.ty_of(fields)) as u8;
        let fields = self.capture_value(fields);
        let mut word = self.f.expr(ExprKind::Swizzle(fields, [0; 4], 1), TY_U32);
        for i in 1..lanes {
            let field = self.f.expr(ExprKind::Swizzle(fields, [i, 0, 0, 0], 1), TY_U32);
            let shift = self.every(f64::from(i) * 32.0 / f64::from(lanes), TY_U32);
            let field = self.op(BinOp::Shl, field, shift);
            word = self.op(BinOp::BitOr, word, field);
        }
        word
    }

    /// `pack4x8unorm(v)` and the like: the nearest steps of `[0, 1]` or `[-1, 1]`, halfway up.
    fn pack_norm(&mut self, v: ExprId, signed: bool) -> ExprId {
        let ty = self.f.ty_of(v);
        let bits = 32 / self.m.lanes(ty);
        let steps = f64::from((1u32 << (bits - u32::from(signed))) - 1);
        let [low, one, steps, half] = [if signed { -1.0 } else { 0.0 }, 1.0, steps, 0.5].map(|n| self.every(n, ty));
        let v = self.apply(Builtin::Clamp, vec![v, low, one]);
        let v = self.op(BinOp::Mul, v, steps);
        let v = self.op(BinOp::Add, v, half);
        let words = self.m.with_scalar(ty, IrScalar::U32);
        if !signed {
            let fields = self.f.expr(ExprKind::Convert(v), words);
            return self.pack_fields(fields);
        }
        let v = self.apply(Builtin::Floor, vec![v]);
        let ints = self.m.with_scalar(ty, IrScalar::I32);
        let v = self.f.expr(ExprKind::Convert(v), ints);
        let v = self.f.expr(ExprKind::Convert(v), words);
        let mask = self.every(f64::from((1u32 << bits) - 1), words);
        let fields = self.op(BinOp::BitAnd, v, mask);
        self.pack_fields(fields)
    }

    /// The builtin `name` of `a`, whose value arguments share the type `ty`, when it is made here.
    pub(super) fn lower_math(&mut self, name: &str, a: &[ExprId], ty: TyId) -> Option<ExprId> {
        let scalar = self.m.scalar_of(ty)?;
        let lane = scalar.ty_id();
        Some(match name {
            "transpose" | "determinant" => {
                let mat = self.capture_value(a[0]);
                if name == "transpose" { matrix::transpose(self.m, self.f, mat) } else { matrix::determinant(self.m, self.f, mat) }
            }
            "length" | "distance" => {
                let v = self.coerce(a[0], ty);
                let args = if name == "length" { vec![v] } else { vec![v, self.coerce(a[1], ty)] };
                if self.m.lanes(ty) > 1 {
                    return Some(self.f.expr(ExprKind::Builtin(if name == "length" { Builtin::Length } else { Builtin::Distance }, args), lane));
                }
                let v = if let [a, b] = args[..] { self.op(BinOp::Sub, a, b) } else { v };
                self.apply(Builtin::Abs, vec![v])
            }
            "degrees" | "radians" => {
                let v = self.coerce(a[0], ty);
                let factor = self.every(if name == "degrees" { 1f64.to_degrees() } else { 1f64.to_radians() }, ty);
                self.op(BinOp::Mul, v, factor)
            }
            "reflect" => {
                let [i, n] = [a[0], a[1]].map(|v| { let v = self.coerce(v, ty); self.capture_value(v) });
                let d = self.f.expr(ExprKind::Builtin(Builtin::Dot, vec![n, i]), lane);
                let two = self.every(2.0, lane);
                let k = self.op(BinOp::Mul, two, d);
                let k = self.coerce(k, ty);
                let p = self.op(BinOp::Mul, k, n);
                self.op(BinOp::Sub, i, p)
            }
            "faceForward" => {
                let [n, i, reference] = [a[0], a[1], a[2]].map(|v| { let v = self.coerce(v, ty); self.capture_value(v) });
                let d = self.f.expr(ExprKind::Builtin(Builtin::Dot, vec![i, reference]), lane);
                let zero = self.every(0.0, lane);
                let facing = self.f.expr(ExprKind::Binary(BinOp::Lt, d, zero), TY_BOOL);
                let back = self.f.expr(ExprKind::Unary(UnOp::Neg, n), ty);
                self.f.expr(ExprKind::Select(facing, n, back), ty)
            }
            "refract" => {
                let [i, n] = [a[0], a[1]].map(|v| { let v = self.coerce(v, ty); self.capture_value(v) });
                let ratio = self.coerce(a[2], lane);
                let ratio = self.capture_value(ratio);
                let d = self.f.expr(ExprKind::Builtin(Builtin::Dot, vec![n, i]), lane);
                let d = self.capture_value(d);
                // k = 1 - ratio^2 (1 - d^2): none of the light passes below zero.
                let [zero, one] = [0.0, 1.0].map(|v| self.every(v, lane));
                let dd = self.op(BinOp::Mul, d, d);
                let sine = self.op(BinOp::Sub, one, dd);
                let rr = self.op(BinOp::Mul, ratio, ratio);
                let bent = self.op(BinOp::Mul, rr, sine);
                let k = self.op(BinOp::Sub, one, bent);
                let k = self.capture_value(k);
                let blocked = self.f.expr(ExprKind::Binary(BinOp::Lt, k, zero), TY_BOOL);
                let root = self.apply(Builtin::Max, vec![k, zero]);
                let root = self.apply(Builtin::Sqrt, vec![root]);
                let rd = self.op(BinOp::Mul, ratio, d);
                let along = self.op(BinOp::Add, rd, root);
                let [ratio, along] = [ratio, along].map(|v| self.coerce(v, ty));
                let i = self.op(BinOp::Mul, ratio, i);
                let n = self.op(BinOp::Mul, along, n);
                let through = self.op(BinOp::Sub, i, n);
                let none = self.every(0.0, ty);
                self.f.expr(ExprKind::Select(blocked, none, through), ty)
            }
            "ldexp" => {
                let floats = self.m.with_scalar(ty, IrScalar::F32);
                let ints = self.m.with_scalar(ty, IrScalar::I32);
                let words = self.m.with_scalar(ty, IrScalar::U32);
                let v = self.coerce(a[0], ty);
                let v = self.coerce(v, floats);
                let v = self.capture_value(v);
                // The power is the product of two that are finite and not subnormal. One below
                // all such products takes a first step down from the largest values.
                let [low, high, bias, step] = [-252.0, 254.0, 127.0, 126.0].map(|n| self.every(n, ints));
                let e = self.coerce(a[1], ints);
                let e = self.capture_value(e);
                let mask = self.m.with_scalar(ty, IrScalar::Bool);
                let below = self.f.expr(ExprKind::Binary(BinOp::Lt, e, low), mask);
                let down = self.every(2f64.powi(-126), floats);
                let down = self.op(BinOp::Mul, v, down);
                let v = self.f.expr(ExprKind::Select(below, down, v), floats);
                let v = self.capture_value(v);
                let rest = self.op(BinOp::Add, e, step);
                let e = self.f.expr(ExprKind::Select(below, rest, e), ints);
                let e = self.apply(Builtin::Clamp, vec![e, low, high]);
                let e = self.capture_value(e);
                let one = self.every(1.0, words);
                let half = self.op(BinOp::Shr, e, one);
                let half = self.capture_value(half);
                let rest = self.op(BinOp::Sub, e, half);
                let powers = [half, rest].map(|e| {
                    let biased = self.op(BinOp::Add, e, bias);
                    let mantissa = self.every(23.0, words);
                    let bits = self.op(BinOp::Shl, biased, mantissa);
                    self.f.expr(ExprKind::Bitcast(bits), floats)
                });
                let v = powers.into_iter().fold(v, |v, power| self.op(BinOp::Mul, v, power));
                self.coerce(v, ty)
            }
            // Not by packing and unpacking: some drivers cancel the two.
            "quantizeToF16" => {
                let words = self.m.with_scalar(ty, IrScalar::U32);
                let v = self.capture_value(a[0]);
                // The steps between normal halves drop 13 bits, the nearest one kept, ties to even.
                let [dropped, one, half] = [13.0, 1.0, f64::from((1 << 12) - 1)].map(|n| self.every(n, words));
                let bits = self.f.expr(ExprKind::Bitcast(v), words);
                let bits = self.capture_value(bits);
                let odd = self.op(BinOp::Shr, bits, dropped);
                let odd = self.op(BinOp::BitAnd, odd, one);
                let up = self.op(BinOp::Add, half, odd);
                let bits = self.op(BinOp::Add, bits, up);
                let steps = self.op(BinOp::Shr, bits, dropped);
                let bits = self.op(BinOp::Shl, steps, dropped);
                let normal = self.f.expr(ExprKind::Bitcast(bits), ty);
                // Below the smallest of them the steps are 2^-24.
                let [smallest, scale, step] = [2f64.powi(-14), 2f64.powi(24), 2f64.powi(-24)].map(|n| self.every(n, ty));
                let tiny = self.op(BinOp::Mul, v, scale);
                let tiny = self.apply(Builtin::Round, vec![tiny]);
                let tiny = self.op(BinOp::Mul, tiny, step);
                let size = self.apply(Builtin::Abs, vec![v]);
                let mask = self.m.with_scalar(ty, IrScalar::Bool);
                let below = self.f.expr(ExprKind::Binary(BinOp::Lt, size, smallest), mask);
                self.f.expr(ExprKind::Select(below, tiny, normal), ty)
            }
            "pack4x8unorm" | "pack2x16unorm" => self.pack_norm(a[0], false),
            "pack4x8snorm" | "pack2x16snorm" => self.pack_norm(a[0], true),
            "countLeadingZeros" => self.leading_zeros(a[0]),
            "countTrailingZeros" => {
                let v = self.apply(Builtin::BitReverse, vec![a[0]]);
                self.leading_zeros(v)
            }
            "firstTrailingBit" | "firstLeadingBit" => {
                let v = self.capture_value(a[0]);
                // The one bit to find, or a word that leads with it, has `31 - i` zeros above.
                let word = if name == "firstTrailingBit" {
                    let zero = self.every(0.0, ty);
                    let negated = self.op(BinOp::Sub, zero, v);
                    self.op(BinOp::BitAnd, v, negated)
                } else if scalar == IrScalar::I32 {
                    let words = self.m.with_scalar(ty, IrScalar::U32);
                    let top = self.every(31.0, words);
                    let sign = self.op(BinOp::Shr, v, top);
                    self.op(BinOp::BitXor, v, sign)
                } else {
                    v
                };
                let zeros = self.leading_zeros(word);
                let top = self.every(31.0, ty);
                self.op(BinOp::Sub, top, zeros)
            }
            "extractBits" if self.m.lanes(ty) > 1 => {
                let v = self.coerce(a[0], ty);
                let v = self.capture_value(v);
                let [offset, count] = [a[1], a[2]].map(|n| { let n = self.coerce(n, TY_U32); self.capture_value(n) });
                let fields = (0..self.m.lanes(ty) as u8).map(|i| {
                    let v = self.f.expr(ExprKind::Swizzle(v, [i, 0, 0, 0], 1), lane);
                    self.apply(Builtin::ExtractBits, vec![v, offset, count])
                }).collect();
                self.f.expr(ExprKind::Construct(fields), ty)
            }
            "insertBits" => {
                let words = self.m.with_scalar(ty, IrScalar::U32);
                let [into, from] = [a[0], a[1]].map(|v| {
                    let v = self.coerce(v, ty);
                    let v = if scalar == IrScalar::U32 { v } else { self.f.expr(ExprKind::Convert(v), words) };
                    self.capture_value(v)
                });
                let [offset, count] = [a[2], a[3]].map(|v| self.coerce(v, TY_U32));
                let [all, last, zero, ones] = [32.0, 31.0, 0.0, f64::from(u32::MAX)].map(|n| self.every(n, TY_U32));
                let offset = self.apply(Builtin::Min, vec![offset, all]);
                let offset = self.capture_value(offset);
                let room = self.op(BinOp::Sub, all, offset);
                let count = self.apply(Builtin::Min, vec![count, room]);
                let count = self.capture_value(count);
                let spare = self.op(BinOp::Sub, all, count);
                let [spare, offset] = [spare, offset].map(|n| self.op(BinOp::BitAnd, n, last));
                let mask = self.op(BinOp::Shr, ones, spare);
                let mask = self.op(BinOp::Shl, mask, offset);
                let [mask, offset] = [mask, offset].map(|n| self.coerce(n, words));
                let mask = self.capture_value(mask);
                let field = self.op(BinOp::Shl, from, offset);
                let field = self.op(BinOp::BitAnd, field, mask);
                let others = self.f.expr(ExprKind::Unary(UnOp::BitNot, mask), words);
                let kept = self.op(BinOp::BitAnd, into, others);
                let merged = self.op(BinOp::BitOr, kept, field);
                let nothing = self.f.expr(ExprKind::Binary(BinOp::Eq, count, zero), TY_BOOL);
                let v = self.f.expr(ExprKind::Select(nothing, into, merged), words);
                if scalar == IrScalar::U32 { v } else { self.f.expr(ExprKind::Convert(v), ty) }
            }
            _ => return None,
        })
    }
}
