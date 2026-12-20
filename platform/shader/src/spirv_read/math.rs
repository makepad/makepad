#![forbid(unsafe_code)]

//! Numeric instructions and the inverse of the SPIR-V emitter's guarded operations.

use super::*;

enum Inverse {
    Divisor(BinOp, u32),
    Float(u32),
    Clz(u32),
}

impl Func<'_, '_> {
    // Match the instruction DAG, including the identity of repeated SSA operands.
    // The probes have fixed depth. The ordinary decoder checks every input even
    // when an instruction becomes dead after one of these folds.
    fn inverse(&self, i: Inst<'_>, ty: TyId) -> Option<Inverse> {
        let (n, s) = self.shape(i, ty).ok()?;
        let def = |id, op| self.r.def(i, id).ok().filter(|d| d.op == op).map(|d| d.args);
        let splat = |id, scalar: IrScalar, bits: u64| -> Option<()> {
            let item = if n == 1 {
                id
            } else {
                let [_, _, first, others @ ..] = def(id, OP_CONSTANT_COMPOSITE)? else { return None };
                if others.len() + 1 != usize::from(n) || others.iter().any(|x| x != first) {
                    return None;
                }
                *first
            };
            let (t, value) = match def(item, OP_CONSTANT)? {
                [t, _, low] if scalar.width() <= 4 => (*t, u64::from(*low)),
                [t, _, low, high] if scalar.width() == 8 => (*t, u64::from(*low) | (u64::from(*high) << 32)),
                _ => return None,
            };
            let expected = if scalar.width() == 8 { bits } else { bits & u64::from(u32::MAX) };
            if value != expected { return None }
            if scalar == IrScalar::F32 {
                matches!(def(t, OP_TYPE_FLOAT)?, [_, 32]).then_some(())
            } else {
                matches!(def(t, OP_TYPE_INT)?, [_, w, sign]
                    if *w == 8 * scalar.width() && *sign == u32::from(scalar.is_signed())).then_some(())
            }
        };
        let guarded = |t: u32, l: u32, d: u32, op: BinOp| -> Option<Inverse> {
            let [dt, _, bad, one, r] = def(d, OP_SELECT)? else { return None };
            if *dt != t { return None }
            splat(*one, s, 1)?;
            let eq = |id, value, bits| -> Option<()> {
                let [_, _, a, b] = def(id, OP_I_EQUAL)? else { return None };
                if *a != value { return None }
                splat(*b, s, bits)
            };
            let zero_test = if s.is_signed() {
                let [_, _, zero, overflow] = def(*bad, OP_LOGICAL_OR)? else { return None };
                let [_, _, min, neg] = def(*overflow, OP_LOGICAL_AND)? else { return None };
                eq(*min, l, u64::MAX << (8 * s.width() - 1))?;
                eq(*neg, *r, u64::MAX)?;
                *zero
            } else {
                *bad
            };
            eq(zero_test, *r, 0)?;
            Some(Inverse::Divisor(op, *r))
        };
        match (i.op, i.args) {
            (OP_S_DIV, &[t, _, l, d]) if s.is_signed() => guarded(t, l, d, BinOp::Div),
            (OP_U_DIV | OP_U_MOD, &[t, _, l, d]) if s.is_int() && !s.is_signed() => {
                guarded(t, l, d, if i.op == OP_U_DIV { BinOp::Div } else { BinOp::Rem })
            }
            (OP_I_SUB, &[t, _, l, m]) if s.is_signed() => {
                let [mt, _, q, d] = def(m, OP_I_MUL)? else { return None };
                let [qt, _, a, b] = def(*q, OP_S_DIV)? else { return None };
                if t != *mt || t != *qt || *a != l || b != d { return None }
                guarded(t, l, *d, BinOp::Rem)
            }
            (OP_I_SUB, &[t, _, bits, top]) if ty == TY_U32 => {
                let [tt, _, set, GL_FIND_U_MSB, x] = def(top, OP_EXT_INST)? else { return None };
                if t != *tt || *set != self.r.glsl { return None }
                splat(bits, s, 31)?;
                Some(Inverse::Clz(*x))
            }
            (OP_CONVERT_F_TO_S | OP_CONVERT_F_TO_U, &[_, _, clamp])
                if s.is_int() && s.is_signed() == (i.op == OP_CONVERT_F_TO_S) => {
                let [_, _, set, GL_F_CLAMP, x, lo, hi] = def(clamp, OP_EXT_INST)? else { return None };
                if *set != self.r.glsl { return None }
                let width = s.width() * 8;
                let top = 2f32.powi((width - u32::from(s.is_signed())) as i32);
                let min = if s.is_signed() { -top } else { 0.0 };
                let max = if width <= 16 { (top - 1.0).to_bits() } else { top.to_bits() - 1 };
                splat(*lo, IrScalar::F32, min.to_bits().into())?;
                splat(*hi, IrScalar::F32, max.into())?;
                Some(Inverse::Float(*x))
            }
            _ => None,
        }
    }

    fn math_ty(&self, i: Inst<'_>, e: ExprId) -> Read<TyId> {
        self.f.exprs.get(e as usize).map(|x| x.ty).ok_or_else(|| i.malformed("expected numeric value"))
    }

    // Pointers are represented by their IR places, so checking the IR type
    // alone would accept a pointer where the instruction requires its load.
    pub(super) fn numeric_value(&mut self, i: Inst<'_>, id: u32) -> Read<ExprId> {
        let value = self.val(i, id)?;
        let d = self.r.def(i, id)?;
        let ty = self.math_ty(i, value)?;
        if self.r.types.get(&d.at(0)?) != Some(&ty) || !matches!(self.r.m.types.get(ty as usize),
            Some(IrTy::Scalar(_) | IrTy::Vec(..) | IrTy::Mat(..) | IrTy::CooperativeMatrix(_))) {
            return Err(i.bad(id, "expected numeric value"));
        }
        Ok(value)
    }

    fn shape(&self, i: Inst<'_>, ty: TyId) -> Read<(u8, IrScalar)> {
        match self.r.m.types.get(ty as usize) {
            Some(IrTy::Scalar(s)) => Ok((1, *s)),
            Some(IrTy::Vec(n @ 2..=4, s)) => Ok((*n, *s)),
            _ => Err(i.malformed("expected scalar or vector")),
        }
    }

    fn signed_ty(&mut self, i: Inst<'_>, ty: TyId, signed: bool) -> Read<TyId> {
        use IrScalar::*;
        let (n, s) = self.shape(i, ty)?;
        let scalar = match (s, signed) {
            (I8 | U8, true) => I8, (I8 | U8, false) => U8,
            (I16 | U16, true) => I16, (I16 | U16, false) => U16,
            (I32 | U32, true) => I32, (I32 | U32, false) => U32,
            (I64 | U64, true) => I64, (I64 | U64, false) => U64,
            _ => return Err(i.malformed("expected integer")),
        };
        Ok(self.r.m.vec_ty(n, scalar))
    }

    // SPIR-V integer opcodes determine signedness independently of their types.
    // In the IR the operand type selects the operation.
    fn with_sign(&mut self, i: Inst<'_>, x: ExprId, ty: TyId) -> Read<ExprId> {
        let from = self.math_ty(i, x)?;
        if from == ty { return Ok(x) }
        let (n, a) = self.shape(i, from)?;
        let (m, b) = self.shape(i, ty)?;
        if n != m || !a.is_int() || !b.is_int() || a.width() != b.width() {
            return Err(i.malformed("incompatible numeric types"));
        }
        Ok(self.f.expr(ExprKind::Bitcast(x), ty))
    }

    fn select_value(&mut self, i: Inst<'_>, ty: TyId, cond: ExprId, yes: ExprId, no: ExprId) -> Read<ExprId> {
        let (n, s) = self.shape(i, self.math_ty(i, cond)?)?;
        let (lanes, _) = self.shape(i, ty).map_err(|_| i.unsupported("composite select"))?;
        if s != IrScalar::Bool || (n != 1 && n != lanes) {
            return Err(i.malformed("select condition type"));
        }
        let cond = if n == 1 && lanes > 1 {
            let mask = self.r.m.vec_ty(lanes, IrScalar::Bool);
            self.f.expr(ExprKind::Construct(vec![cond]), mask)
        } else { cond };
        let yes = self.with_sign(i, yes, ty)?;
        let no = self.with_sign(i, no, ty)?;
        Ok(self.f.expr(ExprKind::Select(cond, yes, no), ty))
    }

    pub(super) fn math(&mut self, i: Inst<'_>, ty: TyId) -> Read<ExprId> {
        if !matches!(self.r.m.types.get(ty as usize),
            Some(IrTy::Scalar(_) | IrTy::Vec(..) | IrTy::Mat(..) | IrTy::CooperativeMatrix(_))) {
            return Err(i.unsupported("non-numeric instruction result"));
        }
        match i.op {
            OP_EXT_INST => return self.ext_math(i, ty),
            OP_TRANSPOSE | OP_CONVERT_F_TO_U..=OP_F_CONVERT | OP_BITCAST | OP_S_NEGATE | OP_F_NEGATE |
            OP_ANY..=OP_IS_INF | OP_LOGICAL_NOT | OP_NOT | OP_BIT_REVERSE | OP_BIT_COUNT |
            OP_DPDX..=OP_FWIDTH_COARSE => i.exact(3)?,
            OP_I_ADD..=OP_DOT | OP_LOGICAL_EQUAL..=OP_LOGICAL_AND |
            OP_I_EQUAL..=OP_F_UNORD_GREATER_THAN_EQUAL | OP_SHIFT_RIGHT_LOGICAL..=OP_BITWISE_AND => i.exact(4)?,
            OP_SELECT | OP_BIT_FIELD_S_EXTRACT | OP_BIT_FIELD_U_EXTRACT => i.exact(5)?,
            OP_BIT_FIELD_INSERT => i.exact(6)?,
            _ => return Err(i.unsupported(format!("opcode {}", i.op))),
        }
        let x = self.numeric_value(i, i.at(2)?)?;
        let xt = self.math_ty(i, x)?;
        match i.args {
            [_, _, _] => {
                if let Some(Inverse::Float(id)) = self.inverse(i, ty) {
                    let source = self.numeric_value(i, id)?;
                    return Ok(self.f.expr(ExprKind::Convert(source), ty));
                }
                self.unary_math(i, ty, x, xt)
            }
            &[_, _, _, b] => {
                let y = self.numeric_value(i, b)?;
                match self.inverse(i, ty) {
                    Some(Inverse::Divisor(op, id)) => {
                        let r = self.numeric_value(i, id)?;
                        let l = self.with_sign(i, x, ty)?;
                        let r = self.with_sign(i, r, ty)?;
                        Ok(self.f.expr(ExprKind::Binary(op, l, r), ty))
                    }
                    Some(Inverse::Clz(id)) => {
                        let arg = self.numeric_value(i, id)?;
                        let arg = self.with_sign(i, arg, TY_U32)?;
                        Ok(self.f.expr(ExprKind::Builtin(Builtin::Clz, vec![arg]), ty))
                    }
                    _ => self.binary_math(i, ty, x, y, xt),
                }
            }
            &[_, _, _, b, c] if i.op == OP_SELECT => {
                let yes = self.numeric_value(i, b)?;
                let no = self.numeric_value(i, c)?;
                self.select_value(i, ty, x, yes, no)
            }
            &[_, _, _, off, count] if matches!(i.op, OP_BIT_FIELD_S_EXTRACT | OP_BIT_FIELD_U_EXTRACT) => {
                let off = self.numeric_value(i, off)?;
                let count = self.numeric_value(i, count)?;
                let t = self.signed_ty(i, ty, i.op == OP_BIT_FIELD_S_EXTRACT)?;
                let x = self.with_sign(i, x, t)?;
                let v = self.f.expr(ExprKind::Builtin(Builtin::ExtractBits, vec![x, off, count]), t);
                self.with_sign(i, v, ty)
            }
            &[_, _, _, insert, offset, count] if i.op == OP_BIT_FIELD_INSERT => {
                let insert = self.numeric_value(i, insert)?;
                let offset = self.numeric_value(i, offset)?;
                let count = self.numeric_value(i, count)?;
                self.insert_bits(i, ty, x, insert, offset, count)
            }
            _ => Err(i.malformed("wrong numeric operand count")),
        }
    }

    fn unary_math(&mut self, i: Inst<'_>, ty: TyId, x: ExprId, xt: TyId) -> Read<ExprId> {
        use Builtin::*;
        if matches!(self.r.m.types.get(ty as usize), Some(IrTy::CooperativeMatrix(_))) {
            let kind = match i.op {
                OP_BITCAST | OP_CONVERT_F_TO_S | OP_CONVERT_F_TO_U | OP_CONVERT_S_TO_F
                | OP_CONVERT_U_TO_F | OP_S_CONVERT | OP_U_CONVERT | OP_F_CONVERT => ExprKind::Convert(x),
                _ => return Err(i.unsupported("cooperative matrix unary operation")),
            };
            return Ok(self.f.expr(kind, ty));
        }
        let kind = match i.op {
            OP_CONVERT_S_TO_F | OP_CONVERT_U_TO_F | OP_S_CONVERT | OP_U_CONVERT => {
                let signed = matches!(i.op, OP_CONVERT_S_TO_F | OP_S_CONVERT);
                let t = self.signed_ty(i, xt, signed)?;
                let x = self.with_sign(i, x, t)?;
                if matches!(i.op, OP_S_CONVERT | OP_U_CONVERT) {
                    let result = self.signed_ty(i, ty, signed)?;
                    let v = self.f.expr(ExprKind::Convert(x), result);
                    return self.with_sign(i, v, ty);
                }
                if i.op == OP_CONVERT_U_TO_F && matches!(self.r.m.types.get(ty as usize), Some(IrTy::Vec(2 | 3, IrScalar::F32))) {
                    if let Some(ExprKind::TexSize(tex)) = self.f.exprs.get(x as usize).map(|e| &e.kind) {
                        return Ok(self.f.expr(ExprKind::TexSize(*tex), ty));
                    }
                }
                ExprKind::Convert(x)
            }
            OP_CONVERT_F_TO_S | OP_CONVERT_F_TO_U => {
                let t = self.signed_ty(i, ty, i.op == OP_CONVERT_F_TO_S)?;
                let v = self.f.expr(ExprKind::Convert(x), t);
                return self.with_sign(i, v, ty);
            }
            OP_F_CONVERT => ExprKind::Convert(x),
            OP_BITCAST => {
                let (n, a) = self.shape(i, xt)?;
                let (m, b) = self.shape(i, ty)?;
                if a.width() * u32::from(n) != b.width() * u32::from(m) {
                    return Err(i.malformed("bitcast size mismatch"));
                }
                ExprKind::Bitcast(x)
            }
            OP_S_NEGATE => {
                let t = self.signed_ty(i, ty, true)?;
                let x = self.with_sign(i, x, t)?;
                let v = self.f.expr(ExprKind::Unary(UnOp::Neg, x), t);
                return self.with_sign(i, v, ty);
            }
            OP_F_NEGATE => ExprKind::Unary(UnOp::Neg, x),
            OP_LOGICAL_NOT => ExprKind::Unary(UnOp::Not, x),
            OP_NOT => ExprKind::Unary(UnOp::BitNot, self.with_sign(i, x, ty)?),
            OP_BIT_REVERSE => ExprKind::Builtin(BitReverse, vec![self.with_sign(i, x, ty)?]),
            OP_BIT_COUNT => ExprKind::Builtin(PopCount, vec![x]),
            OP_IS_NAN => ExprKind::Builtin(IsNan, vec![x]),
            OP_IS_INF => ExprKind::Builtin(IsInf, vec![x]),
            OP_DPDX | OP_DPDX_FINE | OP_DPDX_COARSE => ExprKind::Builtin(Dpdx, vec![x]),
            OP_DPDY | OP_DPDY_FINE | OP_DPDY_COARSE => ExprKind::Builtin(Dpdy, vec![x]),
            OP_FWIDTH | OP_FWIDTH_FINE | OP_FWIDTH_COARSE => {
                let dx = self.f.expr(ExprKind::Builtin(Dpdx, vec![x]), ty);
                let dy = self.f.expr(ExprKind::Builtin(Dpdy, vec![x]), ty);
                let dx = self.f.expr(ExprKind::Builtin(Abs, vec![dx]), ty);
                let dy = self.f.expr(ExprKind::Builtin(Abs, vec![dy]), ty);
                ExprKind::Binary(BinOp::Add, dx, dy)
            }
            OP_ANY | OP_ALL => {
                let (n, s) = self.shape(i, xt)?;
                if n < 2 || s != IrScalar::Bool || ty != TY_BOOL {
                    return Err(i.malformed("boolean reduction type"));
                }
                let op = if i.op == OP_ANY { BinOp::BitOr } else { BinOp::BitAnd };
                let mut v = self.component(x, 0, ty);
                for k in 1..n {
                    let lane = self.component(x, k, ty);
                    v = self.f.expr(ExprKind::Binary(op, v, lane), ty);
                }
                return Ok(v);
            }
            OP_TRANSPOSE => return self.transpose(i, ty, x, xt),
            _ => return Err(i.unsupported(format!("unary opcode {}", i.op))),
        };
        Ok(self.f.expr(kind, ty))
    }

    // The writer narrows these three cooperative component types just before
    // constructing or scaling a matrix. Keep the wide input in the IR.
    pub(super) fn coop_scalar(&mut self, i: Inst<'_>, ty: TyId, id: u32) -> Read<ExprId> {
        let Some(IrTy::CooperativeMatrix(cm)) = self.r.m.types.get(ty as usize) else {
            return Err(i.malformed("expected cooperative matrix"));
        };
        let scalar = cm.scalar;
        let arg = self.numeric_value(i, id)?;
        let component = self.math_ty(i, arg)?;
        if scalar.ir_scalar().map(IrScalar::ty_id) != Some(component) {
            return Err(i.bad(id, "cooperative scalar type"));
        }
        let (op, wide) = match scalar {
            CooperativeScalar::BF16 => (OP_F_CONVERT, TY_F32),
            CooperativeScalar::I8 => (OP_S_CONVERT, TY_I32),
            CooperativeScalar::U8 => (OP_U_CONVERT, TY_U32),
            _ => return Ok(arg),
        };
        let d = self.r.def(i, id)?;
        if d.op != op { return Err(i.unsupported("cooperative scalar conversion")) }
        let source = self.numeric_value(i, d.at(2)?)?;
        if self.math_ty(i, source)? != wide { return Err(i.unsupported("cooperative scalar width")) }
        Ok(source)
    }

    fn binary_math(&mut self, i: Inst<'_>, ty: TyId, mut x: ExprId, mut y: ExprId, xt: TyId) -> Read<ExprId> {
        use BinOp::*;
        if let Some(IrTy::CooperativeMatrix(cm)) = self.r.m.types.get(ty as usize) {
            if xt != ty { return Err(i.malformed("cooperative matrix scale type")) }
            let id = match (i.op, cm.scalar.is_float()) {
                (OP_MATRIX_TIMES_SCALAR, true) => i.at(3)?,
                (OP_I_MUL, false) => {
                    let splat = self.r.def(i, i.at(3)?)?;
                    if splat.op != OP_COMPOSITE_CONSTRUCT || splat.args.len() != 3 || splat.at(0)? != i.at(0)? {
                        return Err(i.unsupported("cooperative integer multiply"));
                    }
                    splat.at(2)?
                }
                _ => return Err(i.unsupported("cooperative matrix arithmetic")),
            };
            let scale = self.coop_scalar(i, ty, id)?;
            return Ok(self.f.expr(ExprKind::Builtin(Builtin::CooperativeScale, vec![x, scale]), ty));
        }
        let op = match i.op {
            OP_I_ADD | OP_F_ADD => Add,
            OP_I_SUB | OP_F_SUB => Sub,
            OP_I_MUL | OP_F_MUL | OP_VECTOR_TIMES_SCALAR | OP_VECTOR_TIMES_MATRIX |
            OP_MATRIX_TIMES_SCALAR | OP_MATRIX_TIMES_VECTOR | OP_MATRIX_TIMES_MATRIX => Mul,
            OP_U_DIV | OP_S_DIV | OP_F_DIV => Div,
            OP_U_MOD | OP_S_REM | OP_S_MOD | OP_F_REM => Rem,
            OP_SHIFT_LEFT_LOGICAL => Shl,
            OP_SHIFT_RIGHT_ARITHMETIC | OP_SHIFT_RIGHT_LOGICAL => Shr,
            OP_BITWISE_XOR => BitXor,
            // Both SSA operands have already executed. Keep these eager in backends
            // that lower scalar LogicAnd/LogicOr with control flow.
            OP_BITWISE_AND | OP_LOGICAL_AND => BitAnd,
            OP_BITWISE_OR | OP_LOGICAL_OR => BitOr,
            OP_I_EQUAL | OP_LOGICAL_EQUAL | OP_F_ORD_EQUAL => Eq,
            OP_I_NOT_EQUAL | OP_LOGICAL_NOT_EQUAL | OP_F_UNORD_NOT_EQUAL => Ne,
            OP_U_LESS_THAN | OP_S_LESS_THAN | OP_F_ORD_LESS_THAN | OP_F_UNORD_GREATER_THAN_EQUAL => Lt,
            OP_U_GREATER_THAN | OP_S_GREATER_THAN | OP_F_ORD_GREATER_THAN | OP_F_UNORD_LESS_THAN_EQUAL => Gt,
            OP_U_LESS_THAN_EQUAL | OP_S_LESS_THAN_EQUAL | OP_F_ORD_LESS_THAN_EQUAL | OP_F_UNORD_GREATER_THAN => Le,
            OP_U_GREATER_THAN_EQUAL | OP_S_GREATER_THAN_EQUAL | OP_F_ORD_GREATER_THAN_EQUAL | OP_F_UNORD_LESS_THAN => Ge,
            OP_F_ORD_NOT_EQUAL | OP_F_UNORD_EQUAL => {
                let lt = self.f.expr(ExprKind::Binary(Lt, x, y), ty);
                let gt = self.f.expr(ExprKind::Binary(Gt, x, y), ty);
                let ne = self.f.expr(ExprKind::Binary(BitOr, lt, gt), ty);
                return Ok(if i.op == OP_F_ORD_NOT_EQUAL { ne } else { self.f.expr(ExprKind::Unary(UnOp::Not, ne), ty) });
            }
            OP_DOT => return Ok(self.f.expr(ExprKind::Builtin(Builtin::Dot, vec![x, y]), ty)),
            OP_OUTER_PRODUCT => return self.outer_product(i, ty, x, y),
            OP_F_MOD => {
                let q = self.f.expr(ExprKind::Binary(Div, x, y), ty);
                let whole = self.f.expr(ExprKind::Builtin(Builtin::Floor, vec![q]), ty);
                let product = self.f.expr(ExprKind::Binary(Mul, y, whole), ty);
                return Ok(self.f.expr(ExprKind::Binary(Sub, x, product), ty));
            }
            _ => return Err(i.unsupported(format!("binary opcode {}", i.op))),
        };
        let mut result = ty;
        match i.op {
            OP_I_EQUAL | OP_I_NOT_EQUAL | OP_U_GREATER_THAN..=OP_S_LESS_THAN_EQUAL => {
                let t = match i.op {
                    OP_I_EQUAL | OP_I_NOT_EQUAL => xt,
                    OP_S_GREATER_THAN | OP_S_LESS_THAN | OP_S_GREATER_THAN_EQUAL | OP_S_LESS_THAN_EQUAL =>
                        self.signed_ty(i, xt, true)?,
                    _ => self.signed_ty(i, xt, false)?,
                };
                x = self.with_sign(i, x, t)?;
                y = self.with_sign(i, y, t)?;
            }
            OP_SHIFT_LEFT_LOGICAL | OP_SHIFT_RIGHT_ARITHMETIC | OP_SHIFT_RIGHT_LOGICAL => {
                result = match i.op {
                    OP_SHIFT_LEFT_LOGICAL => ty,
                    _ => self.signed_ty(i, ty, i.op == OP_SHIFT_RIGHT_ARITHMETIC)?,
                };
                x = self.with_sign(i, x, result)?;
                let count = self.signed_ty(i, self.math_ty(i, y)?, false)?;
                y = self.with_sign(i, y, count)?;
            }
            OP_I_ADD | OP_I_SUB | OP_I_MUL | OP_BITWISE_XOR | OP_BITWISE_AND | OP_BITWISE_OR |
            OP_U_DIV | OP_S_DIV | OP_S_REM | OP_S_MOD | OP_U_MOD => {
                result = match i.op {
                    OP_S_DIV | OP_S_REM | OP_S_MOD => self.signed_ty(i, ty, true)?,
                    OP_U_DIV | OP_U_MOD => self.signed_ty(i, ty, false)?,
                    _ => ty,
                };
                x = self.with_sign(i, x, result)?;
                y = self.with_sign(i, y, result)?;
            }
            _ => {}
        }
        let v = self.f.expr(ExprKind::Binary(op, x, y), result);
        let v = match i.op {
            OP_F_UNORD_GREATER_THAN | OP_F_UNORD_LESS_THAN |
            OP_F_UNORD_GREATER_THAN_EQUAL | OP_F_UNORD_LESS_THAN_EQUAL =>
                self.f.expr(ExprKind::Unary(UnOp::Not, v), ty),
            OP_S_MOD => {
                // SRem has the dividend's sign. SMod has the divisor's sign.
                let zero = self.f.expr(ExprKind::Construct(Vec::new()), result);
                let bt = self.r.m.with_scalar(result, IrScalar::Bool);
                let nonzero = self.f.expr(ExprKind::Binary(Ne, v, zero), bt);
                let a = self.f.expr(ExprKind::Binary(Lt, v, zero), bt);
                let b = self.f.expr(ExprKind::Binary(Lt, y, zero), bt);
                let opposite = self.f.expr(ExprKind::Binary(Ne, a, b), bt);
                let adjust = self.f.expr(ExprKind::Binary(BitAnd, nonzero, opposite), bt);
                let delta = self.f.expr(ExprKind::Select(adjust, y, zero), result);
                self.f.expr(ExprKind::Binary(Add, v, delta), result)
            }
            _ => v,
        };
        self.with_sign(i, v, ty)
    }

    fn insert_bits(&mut self, i: Inst<'_>, ty: TyId, base: ExprId, value: ExprId, offset: ExprId, count: ExprId) -> Read<ExprId> {
        use BinOp::*;
        if !matches!(ty, TY_U32 | TY_I32) { return Err(i.unsupported("bitfield insertion outside a 32-bit word")) }
        let base = self.with_sign(i, base, TY_U32)?;
        let value = self.with_sign(i, value, TY_U32)?;
        let offset = self.with_sign(i, offset, TY_U32)?;
        let count = self.with_sign(i, count, TY_U32)?;
        let one = self.f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
        let last = self.f.expr(ExprKind::Lit(IrLit::U32(31)), TY_U32);
        let all = self.f.expr(ExprKind::Lit(IrLit::U32(u32::MAX)), TY_U32);
        let full = self.f.expr(ExprKind::Binary(Gt, count, last), TY_BOOL);
        let width = self.f.expr(ExprKind::Binary(BitAnd, count, last), TY_U32);
        let shift = self.f.expr(ExprKind::Binary(BitAnd, offset, last), TY_U32);
        let top = self.f.expr(ExprKind::Binary(Shl, one, width), TY_U32);
        let low = self.f.expr(ExprKind::Binary(Sub, top, one), TY_U32);
        let low = self.f.expr(ExprKind::Select(full, all, low), TY_U32);
        let mask = self.f.expr(ExprKind::Binary(Shl, low, shift), TY_U32);
        let inverse = self.f.expr(ExprKind::Unary(UnOp::BitNot, mask), TY_U32);
        let keep = self.f.expr(ExprKind::Binary(BitAnd, base, inverse), TY_U32);
        let bits = self.f.expr(ExprKind::Binary(Shl, value, shift), TY_U32);
        let new = self.f.expr(ExprKind::Binary(BitAnd, bits, mask), TY_U32);
        let v = self.f.expr(ExprKind::Binary(BitOr, keep, new), TY_U32);
        self.with_sign(i, v, ty)
    }

    fn ext_math(&mut self, i: Inst<'_>, ty: TyId) -> Read<ExprId> {
        use Builtin::*;
        let set = i.at(2)?;
        if set == 0 || set != self.r.glsl { return Err(i.bad(set, "expected GLSL.std.450")) }
        let op = i.at(3)?;
        let (builtin, arity) = match op {
            GL_ROUND | GL_ROUND_EVEN => (Round, 1),
            GL_TRUNC => (Trunc, 1),
            GL_F_ABS | GL_S_ABS => (Abs, 1),
            GL_F_SIGN | GL_S_SIGN => (Sign, 1),
            GL_FLOOR => (Floor, 1),
            GL_CEIL => (Ceil, 1),
            GL_FRACT => (Fract, 1),
            GL_RADIANS => (Radians, 1),
            GL_DEGREES => (Degrees, 1),
            GL_SIN => (Sin, 1),
            GL_COS => (Cos, 1),
            GL_TAN => (Tan, 1),
            GL_ASIN => (Asin, 1),
            GL_ACOS => (Acos, 1),
            GL_ATAN => (Atan, 1),
            GL_SINH => (Sinh, 1),
            GL_COSH => (Cosh, 1),
            GL_TANH => (Tanh, 1),
            GL_ASINH => (Asinh, 1),
            GL_ACOSH => (Acosh, 1),
            GL_ATANH => (Atanh, 1),
            GL_ATAN2 => (Atan2, 2),
            GL_POW => (Pow, 2),
            GL_EXP => (Exp, 1),
            GL_LOG => (Log, 1),
            GL_EXP2 => (Exp2, 1),
            GL_LOG2 => (Log2, 1),
            GL_SQRT => (Sqrt, 1),
            GL_INVERSE_SQRT => (InverseSqrt, 1),
            GL_MATRIX_INVERSE => (Inverse, 1),
            GL_F_MIN | GL_U_MIN | GL_S_MIN | GL_N_MIN => (Min, 2),
            GL_F_MAX | GL_U_MAX | GL_S_MAX | GL_N_MAX => (Max, 2),
            GL_F_CLAMP | GL_U_CLAMP | GL_S_CLAMP | GL_N_CLAMP => (Clamp, 3),
            GL_F_MIX => (Mix, 3),
            GL_I_MIX => {
                i.exact(7)?;
                let a = self.numeric_value(i, i.at(4)?)?;
                let b = self.numeric_value(i, i.at(5)?)?;
                let selector = self.numeric_value(i, i.at(6)?)?;
                return self.select_value(i, ty, selector, b, a);
            }
            GL_STEP => (Step, 2),
            GL_SMOOTH_STEP => (Smoothstep, 3),
            GL_FMA => (Fma, 3),
            GL_PACK_HALF_2X16 => (PackHalf2, 1),
            GL_UNPACK_SNORM_2X16 => (Unpack2x16Snorm, 1),
            GL_UNPACK_UNORM_2X16 => (Unpack2x16Unorm, 1),
            GL_UNPACK_HALF_2X16 => (Unpack2x16Float, 1),
            GL_UNPACK_SNORM_4X8 => (Unpack4x8Snorm, 1),
            GL_UNPACK_UNORM_4X8 => (Unpack4x8Unorm, 1),
            GL_LENGTH => (Length, 1),
            GL_DISTANCE => (Distance, 2),
            GL_CROSS => (Cross, 2),
            GL_NORMALIZE => (Normalize, 1),
            GL_DETERMINANT | GL_FIND_U_MSB | GL_FIND_S_MSB | GL_FIND_I_LSB => {
                i.exact(5)?;
                let x = self.numeric_value(i, i.at(4)?)?;
                return if op == GL_DETERMINANT { self.determinant(i, ty, x) } else { self.find_bit(i, ty, op, x) }
            }
            GL_REFLECT | GL_FACE_FORWARD => {
                i.exact(if op == GL_REFLECT { 6 } else { 7 })?;
                let x = self.numeric_value(i, i.at(4)?)?;
                let y = self.numeric_value(i, i.at(5)?)?;
                let (n, s) = self.shape(i, ty)?;
                let scalar = s.ty_id();
                let literal = match s {
                    IrScalar::F32 => IrLit::F32,
                    IrScalar::F16 => IrLit::F16,
                    _ => return Err(i.unsupported("reflection or face forward component type")),
                };
                let (normal, incident) = if op == GL_REFLECT { (y, x) } else { (self.numeric_value(i, i.at(6)?)?, y) };
                let dot = if n == 1 { ExprKind::Binary(BinOp::Mul, normal, incident) }
                    else { ExprKind::Builtin(Dot, vec![normal, incident]) };
                let dot = self.f.expr(dot, scalar);
                if op == GL_REFLECT {
                    let two = self.f.expr(ExprKind::Lit(literal(2.0)), scalar);
                    let scale = self.f.expr(ExprKind::Binary(BinOp::Mul, two, dot), scalar);
                    let delta = self.f.expr(ExprKind::Binary(BinOp::Mul, y, scale), ty);
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Sub, x, delta), ty));
                }
                let zero = self.f.expr(ExprKind::Lit(literal(0.0)), scalar);
                let front = self.f.expr(ExprKind::Binary(BinOp::Lt, dot, zero), TY_BOOL);
                let neg = self.f.expr(ExprKind::Unary(UnOp::Neg, x), ty);
                return self.select_value(i, ty, front, x, neg);
            }
            _ => return Err(i.unsupported(format!("GLSL.std.450 instruction {op}"))),
        };
        i.exact(4 + arity)?;
        let result = match op {
            GL_S_MIN | GL_S_MAX | GL_S_CLAMP | GL_S_ABS | GL_S_SIGN => self.signed_ty(i, ty, true)?,
            GL_U_MIN | GL_U_MAX | GL_U_CLAMP => self.signed_ty(i, ty, false)?,
            _ => ty,
        };
        let mut args = Vec::with_capacity(arity);
        for &id in i.rest(4)? {
            let v = self.numeric_value(i, id)?;
            args.push(match op {
                GL_S_MIN | GL_S_MAX | GL_S_CLAMP | GL_S_ABS | GL_S_SIGN |
                GL_U_MIN | GL_U_MAX | GL_U_CLAMP => self.with_sign(i, v, result)?,
                _ => v,
            });
        }
        // The SPIR-V backend expresses integer clamp as min(max(...)).
        let e = if let (GL_S_CLAMP | GL_U_CLAMP, &[x, lo, hi]) = (op, args.as_slice()) {
            let x = self.f.expr(ExprKind::Builtin(Max, vec![x, lo]), result);
            self.f.expr(ExprKind::Builtin(Min, vec![x, hi]), result)
        } else {
            self.f.expr(ExprKind::Builtin(builtin, args), result)
        };
        self.with_sign(i, e, ty)
    }

    fn component(&mut self, v: ExprId, lane: u8, ty: TyId) -> ExprId {
        self.f.expr(ExprKind::Swizzle(v, [lane, 0, 0, 0], 1), ty)
    }

    fn find_bit(&mut self, i: Inst<'_>, ty: TyId, op: u32, x: ExprId) -> Read<ExprId> {
        let (n, s) = self.shape(i, ty)?;
        if !matches!(s, IrScalar::I32 | IrScalar::U32) {
            return Err(i.unsupported("find bit requires 32-bit lanes"));
        }
        let unsigned = self.r.m.vec_ty(n, IrScalar::U32);
        let x = self.with_sign(i, x, unsigned)?;
        let mut lanes = Vec::new();
        // Clz lowers to a scalar 31 - FindUMsb. Split vector operations here.
        for k in 0..n {
            let v = if n == 1 { x } else { self.component(x, k, TY_U32) };
            let v = match op {
                GL_FIND_I_LSB => self.f.expr(ExprKind::Builtin(Builtin::BitReverse, vec![v]), TY_U32),
                GL_FIND_S_MSB => {
                    let top = self.f.expr(ExprKind::Lit(IrLit::U32(1 << 31)), TY_U32);
                    let neg = self.f.expr(ExprKind::Binary(BinOp::Ge, v, top), TY_BOOL);
                    let inverted = self.f.expr(ExprKind::Unary(UnOp::BitNot, v), TY_U32);
                    self.f.expr(ExprKind::Select(neg, inverted, v), TY_U32)
                }
                _ => v,
            };
            let count = self.f.expr(ExprKind::Builtin(Builtin::Clz, vec![v]), TY_U32);
            let index = if op == GL_FIND_I_LSB {
                let zero = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                let none = self.f.expr(ExprKind::Lit(IrLit::U32(u32::MAX)), TY_U32);
                let empty = self.f.expr(ExprKind::Binary(BinOp::Eq, v, zero), TY_BOOL);
                self.f.expr(ExprKind::Select(empty, none, count), TY_U32)
            } else {
                let last = self.f.expr(ExprKind::Lit(IrLit::U32(31)), TY_U32);
                self.f.expr(ExprKind::Binary(BinOp::Sub, last, count), TY_U32)
            };
            if n == 1 { return self.with_sign(i, index, ty) }
            lanes.push(index);
        }
        let v = self.f.expr(ExprKind::Construct(lanes), unsigned);
        self.with_sign(i, v, ty)
    }

    fn dimensions(&self, i: Inst<'_>, ty: TyId) -> Read<(u8, u8)> {
        match self.r.m.types.get(ty as usize) {
            Some(IrTy::Mat(c @ 2..=4, r @ 2..=4)) => Ok((*c, *r)),
            _ => Err(i.malformed("expected matrix")),
        }
    }

    fn column(&mut self, matrix: ExprId, k: u8, rows: u8) -> ExprId {
        let ty = self.r.m.vec_ty(rows, IrScalar::F32);
        // A constant matrix has no address. Selecting its known column
        // avoids a fresh function temporary for every use of a minor.
        if let Some(ExprKind::Construct(args)) = self.f.exprs.get(matrix as usize).map(|e| &e.kind) {
            if args.is_empty() { return self.f.expr(ExprKind::Construct(Vec::new()), ty) }
            if let Some(&v) = args.get(usize::from(k)) { return v }
        }
        let index = self.f.expr(ExprKind::Lit(IrLit::U32(u32::from(k))), TY_U32);
        self.f.expr(ExprKind::Index(matrix, index), ty)
    }

    fn transpose(&mut self, i: Inst<'_>, ty: TyId, x: ExprId, xt: TyId) -> Read<ExprId> {
        let (c, r) = self.dimensions(i, xt)?;
        if self.dimensions(i, ty)? != (r, c) { return Err(i.malformed("transpose dimensions")) }
        let input: Vec<_> = (0..c).map(|k| self.column(x, k, r)).collect();
        let col = self.r.m.vec_ty(c, IrScalar::F32);
        let mut out = Vec::new();
        for row in 0..r {
            let lanes = input.iter().map(|&v| self.component(v, row, TY_F32)).collect();
            out.push(self.f.expr(ExprKind::Construct(lanes), col));
        }
        Ok(self.f.expr(ExprKind::Construct(out), ty))
    }

    fn outer_product(&mut self, i: Inst<'_>, ty: TyId, x: ExprId, y: ExprId) -> Read<ExprId> {
        let (c, r) = self.dimensions(i, ty)?;
        let col = self.r.m.vec_ty(r, IrScalar::F32);
        let row = self.r.m.vec_ty(c, IrScalar::F32);
        if self.math_ty(i, x)? != col || self.math_ty(i, y)? != row {
            return Err(i.malformed("outer product dimensions"));
        }
        let mut out = Vec::new();
        for k in 0..c {
            let v = self.component(y, k, TY_F32);
            out.push(self.f.expr(ExprKind::Binary(BinOp::Mul, x, v), col));
        }
        Ok(self.f.expr(ExprKind::Construct(out), ty))
    }

    fn determinant(&mut self, i: Inst<'_>, ty: TyId, x: ExprId) -> Read<ExprId> {
        let (n, r) = self.dimensions(i, self.math_ty(i, x)?)?;
        if n != r || ty != TY_F32 { return Err(i.malformed("determinant dimensions")) }
        // Cofactor expansion. Each minor is identified by its remaining row
        // mask and uses the last popcount(mask) columns. At most 15 minors.
        let mut minors = HashMap::new();
        let full = (1u8 << n) - 1;
        for mask in 1..=full {
            let column = self.column(x, n - mask.count_ones() as u8, n);
            let mut sum = None;
            let mut op = BinOp::Sub;
            for row in 0..n {
                let bit = 1u8 << row;
                if mask & bit == 0 { continue }
                let a = self.component(column, row, TY_F32);
                let term = if mask == bit { a } else {
                    let &minor = minors.get(&(mask ^ bit)).ok_or_else(|| i.malformed("missing matrix minor"))?;
                    self.f.expr(ExprKind::Binary(BinOp::Mul, a, minor), TY_F32)
                };
                sum = Some(if let Some(prev) = sum {
                    let v = self.f.expr(ExprKind::Binary(op, prev, term), TY_F32);
                    op = if op == BinOp::Sub { BinOp::Add } else { BinOp::Sub };
                    v
                } else { term });
            }
            minors.insert(mask, sum.ok_or_else(|| i.malformed("empty matrix minor"))?);
        }
        minors.get(&full).copied().ok_or_else(|| i.malformed("empty determinant"))
    }
}
