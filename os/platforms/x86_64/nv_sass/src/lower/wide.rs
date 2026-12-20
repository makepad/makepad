//! Unsigned 64-bit index and Stream-K arithmetic. Each value is [low, high].
use super::*;

fn words(pair: VRef) -> Value {
    vec![pair, VRef { v: pair.v, c: pair.c + 1 }]
}

impl Lower<'_> {
    pub(super) fn wide_convert(&mut self, from_ty: TyId, to: IrScalar, x: Value) -> R<Value> {
        let (from, lanes) = match *self.m.get(from_ty) {
            IrTy::AbstractInt => (I32, 1),
            IrTy::Scalar(s) => (s, 1),
            IrTy::Vec(n, s) => (s, n as usize),
            _ => return Err("wide conversion expects an integer scalar or vector".into()),
        };
        if !from.is_int() || !to.is_int() { return Err("unsupported wide integer conversion".into()); }
        let wide_from = matches!(from, I64 | U64);
        let wide_to = matches!(to, I64 | U64);
        if x.len() != lanes * if wide_from { 2 } else { 1 } { return Err("invalid wide conversion operands".into()); }
        if wide_from && wide_to { return Ok(x); }
        if wide_from { return x.chunks_exact(2).map(|p| self.convert(p[0], U32, to)).collect(); }
        let mut out = Vec::with_capacity(lanes * 2);
        for lo in x {
            let hi = if from.is_signed() { self.shr_imm(lo, 31, true) } else { self.imm(0) };
            out.extend([lo, hi]);
        }
        Ok(out)
    }

    pub(super) fn wide_address(&mut self, base: VRef, index: &[VRef], stride: u32) -> R<VRef> {
        let [lo, hi] = *index else { return Err("expected a 64-bit buffer index".into()); };
        let addr = self.def(Opc::IMadWide { signed: false }, Some(lo), Src::Imm(stride), Some(base));
        if self.konst(hi) == Some(0) { return Ok(addr); }
        let upper = self.imad(hi, Src::Imm(stride), Some(VRef { v: addr.v, c: 1 }));
        Ok(self.gather(&[addr, upper]))
    }

    pub(super) fn wide_cmp(&mut self, op: BinOp, a: &[VRef], b: &[VRef]) -> VPred {
        let cmp = match op {
            BinOp::Eq => ICmp::Eq, BinOp::Ne => ICmp::Ne, BinOp::Ge => ICmp::Ge,
            BinOp::Le => ICmp::Le, BinOp::Gt => ICmp::Gt, _ => ICmp::Lt,
        };
        let low = self.isetp(cmp, false, a[0], self.src(b[0]));
        if op == BinOp::Ne {
            return self.isetp_ps(ICmp::Ne, false, PredLogic::Or, a[1], self.src(b[1]), Some((low, false)));
        }
        let equal_and_low = self.isetp_ps(ICmp::Eq, false, PredLogic::And, a[1], self.src(b[1]), Some((low, false)));
        if op == BinOp::Eq { return equal_and_low; }
        let high = if matches!(op, BinOp::Le | BinOp::Lt) { ICmp::Lt } else { ICmp::Gt };
        self.isetp_ps(high, false, PredLogic::Or, a[1], self.src(b[1]), Some((equal_and_low, false)))
    }

    pub(super) fn wide_binary(&mut self, op: BinOp, a: &[VRef], b: &[VRef], rhs_ty: TyId) -> R<Value> {
        if matches!(op, BinOp::Shl | BinOp::Shr) {
            // The PTX shift count is the low u32, including for a wide RHS.
            if !matches!(rhs_ty, TY_U64 | TY_U32 | TY_I32 | TY_AINT) || b.len() != if rhs_ty == TY_U64 { 2 } else { 1 } {
                return Err("wide shift requires a scalar integer count".into());
            }
            let [lo, hi] = a else { return Err("invalid wide shift operand".into()); };
            let count = &b[0];
            let (inner, outer, reverse) = if op == BinOp::Shr { (*hi, *lo, BinOp::Shl) } else { (*lo, *hi, BinOp::Shr) };
            let only = self.arith(op, U32, inner, *count)?;
            let shift = |this: &mut Self, op, value, n| { let n = this.imm(n); this.arith(op, U32, value, n) };
            let joined = if let Some(n) = self.konst(*count) {
                if n >= 64 { self.imm(0) } else if n >= 32 { shift(self, op, inner, n - 32)? } else if n == 0 { outer } else {
                    let x = shift(self, op, outer, n)?;
                    let y = shift(self, reverse, inner, 32 - n)?;
                    self.lop3(x, self.src(y), 0xfc)
                }
            } else {
                let x = self.arith(op, U32, outer, *count)?;
                let width = self.imm(32);
                let short = self.isub(width, *count);
                let long = self.isub(*count, width);
                let y = self.arith(reverse, U32, inner, short)?;
                let z = self.arith(op, U32, inner, long)?;
                let xy = self.lop3(x, self.src(y), 0xfc);
                self.lop3(xy, self.src(z), 0xfc)
            };
            return Ok(if op == BinOp::Shr { vec![joined, only] } else { vec![only, joined] });
        }
        if rhs_ty != TY_U64 || a.len() != 2 || b.len() != 2 { return Err("expected scalar u64 operands".into()); }
        if op.is_compare() {
            let p = self.wide_cmp(op, a, b);
            return Ok(vec![self.bool_of(p, false)]);
        }
        match op {
            BinOp::Add | BinOp::Sub => {
                let x = self.gather(a);
                let y = self.gather(b);
                Ok(words(self.def(Opc::IAdd { wide: true, neg_a: false, neg_b: op == BinOp::Sub }, Some(x), Src::Reg(y), None)))
            }
            BinOp::Mul => {
                let result = self.def(Opc::IMadWide { signed: false }, Some(a[0]), self.src(b[0]), None);
                let mut hi = VRef { v: result.v, c: 1 };
                for (x, y) in [(a[1], b[0]), (b[1], a[0])] {
                    if self.konst(x) != Some(0) { hi = self.imad(x, self.src(y), Some(hi)); }
                }
                Ok(vec![result, hi])
            }
            BinOp::Div | BinOp::Rem => self.wide_div(op, a, b),
            _ => Err(format!("unsupported u64 operator {op:?}")),
        }
    }

    // Restoring long division. Shift a bit of the dividend into the remainder
    // and append each quotient bit in the vacated position.
    fn wide_div(&mut self, op: BinOp, a: &[VRef], b: &[VRef]) -> R<Value> {
        let either = self.lop3(b[0], self.src(b[1]), 0xfc);
        let zero = self.isetp(ICmp::Eq, false, either, Src::Zero);
        let lo = self.sel(zero, true, Some(b[0]), Src::Imm(1));
        let divisor = [lo, b[1]];
        let q = [self.copy(a[0]), self.copy(a[1])];
        let r = [self.zeroed(), self.zeroed()];
        let trips = self.imm(64);
        self.loop_(|l| {
            let bit = l.shr_imm(q[1], 31, false);
            let carry = l.shr_imm(r[0], 31, false);
            let next = [l.imad(r[0], Src::Imm(2), Some(bit)), l.imad(r[1], Src::Imm(2), Some(carry))];
            let sub = l.wide_cmp(BinOp::Ge, &next, &divisor);
            let diff = l.wide_binary(BinOp::Sub, &next, &divisor, TY_U64)?;
            for i in 0..2 {
                let v = l.sel(sub, false, Some(diff[i]), Src::Reg(next[i]));
                l.mov(r[i], v);
            }
            let digit = l.bool_of(sub, false);
            let carry = l.shr_imm(q[0], 31, false);
            let high = l.imad(q[1], Src::Imm(2), Some(carry));
            let low = l.imad(q[0], Src::Imm(2), Some(digit));
            l.mov(q[0], low);
            l.mov(q[1], high);
            let left = l.iadd(trips, Src::Imm(u32::MAX));
            l.mov(trips, left);
            let done = l.isetp(ICmp::Eq, false, left, Src::Zero);
            let done = l.bool_of(done, false);
            l.break_if(done);
            Ok(())
        }, |_| Ok(()))?;
        Ok(if op == BinOp::Div { q } else { r }.to_vec())
    }
}
