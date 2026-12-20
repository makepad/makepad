// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;

fn arithmetic(s: IrScalar, op: FloatOp) -> Result<()> {
    let kind = match s {
        IrScalar::F32 => return Ok(()),
        IrScalar::F16 => FloatType::F16,
        IrScalar::BF16 => FloatType::Bf16,
        _ => return Err("expected floating point operands".into()),
    };
    Cap::Packed(kind, op).require()?;
    Err("Apple9 packed arithmetic unavailable".into())
}

impl Lower<'_> {
    pub(super) fn literal(&mut self, lit: IrLit) -> Result<Value> {
        let bits = match lit {
            IrLit::Bool(x) => u32::from(x),
            IrLit::U32(x) => x,
            IrLit::I32(x) => x as u32,
            IrLit::U8(x) => x.into(),
            IrLit::U16(x) => x.into(),
            IrLit::I8(x) => x as u32,
            IrLit::I16(x) => x as u32,
            IrLit::F32(x) => x.to_bits(),
            IrLit::F16(x) => {
                let r = self.out.literal(x.to_bits())?;
                return Ok(vec![Word::Gpr(self.out.half(&r, false, false)?)])
            }
            IrLit::BF16(x) => bf16_bits(x).into(),
            _ => return Err(format!("unsupported Apple9 literal {lit:?}").into()),
        };
        Ok(vec![Word::Const(bits)])
    }

    pub(super) fn narrow(&mut self, r: &Reg, s: IrScalar) -> Result<Reg> {
        let bits = s.width() * 8;
        if bits == 32 { return Ok(r.clone()) }
        let mask = self.out.literal((1 << bits) - 1)?;
        let low = self.out.bit(Bit::And, r, &mask)?;
        if !s.is_signed() { return Ok(low) }
        let sign = self.out.literal(1 << (bits - 1))?;
        let biased = self.out.bit(Bit::Xor, &low, &sign)?;
        self.out.add(&biased, &sign, true, 0)
    }

    pub(super) fn pack(&mut self, a: &Reg, b: &Reg) -> Result<Reg> {
        let lo = self.narrow(a, IrScalar::U16)?;
        let hi = self.out.shift(b, false, 16)?;
        self.out.bit(Bit::Or, &lo, &hi)
    }

    pub(super) fn convert(&mut self, r: &Reg, from: IrScalar, to: IrScalar) -> Result<Reg> {
        use IrScalar::*;
        match (from, to) {
            _ if from == to => return Ok(r.clone()),
            (F32, F16) | (F16, F32) => return self.out.half(r, to == F32, false),
            (BF16, F32) => Cap::Convert { from: FloatType::Bf16, to: FloatType::F32 }.require()?,
            (F32, BF16) => Cap::Convert { from: FloatType::F32, to: FloatType::Bf16 }.require()?,
            _ if from.is_int() && to.is_int() => return self.narrow(r, to),
            _ => {}
        }
        Err(format!("unverified Apple9 conversion {from:?} to {to:?}").into())
    }

    pub(super) fn unary(&mut self, op: UnOp, s: IrScalar, a: &Reg) -> Result<Reg> {
        let mask = match op {
            UnOp::Not => 1,
            UnOp::BitNot => u32::MAX,
            UnOp::Neg if s == IrScalar::F32 => 1 << 31,
            UnOp::Neg if s.is_int() => {
                let neg = self.out.add(&self.out.zero.clone(), a, true, 0)?;
                return self.narrow(&neg, s)
            }
            _ => return Err(format!("unsupported Apple9 {op:?} on {s:?}").into()),
        };
        let m = self.out.literal(mask)?;
        let result = self.out.bit(Bit::Xor, a, &m)?;
        self.narrow(&result, s)
    }

    pub(super) fn binary(&mut self, op: BinOp, ty: TyId, left: &[Reg], rhs: ExprId) -> Result<Vec<Reg>> {
        use BinOp::*;
        let s = self.scalar(ty)?;
        if matches!(op, LogicAnd | LogicOr) && left.len() == 1 {
            let dst = self.out.snapshot(&left[0])?;
            let at = self.out.when(&dst, op == LogicOr)?;
            let right = self.one(rhs)?;
            self.out.copy(&dst, &right)?;
            self.out.end(at)?;
            return Ok(vec![dst])
        }
        if matches!(op, Shl | Shr) {
            if op == Shr && s.is_signed() { return Err("unverified Apple9 arithmetic right shift".into()) }
            let shift = self.constant(rhs).filter(|n| *n < 32).ok_or("Apple9 shift needs an immediate in 0..32")?;
            return left.iter().map(|a| {
                let r = self.out.shift(a, op == Shr, shift as u8)?;
                self.narrow(&r, s)
            }).collect()
        }
        let right = self.eval(rhs)?;
        (0..left.len().max(right.len())).map(|i| {
            let (a, b) = (lane(left, i)?, lane(&right, i)?);
            if op.is_compare() { return self.compare(op, s, a, b) }
            if s.is_float() {
                let fp = match op {
                    Add => FloatOp::Add,
                    Sub => FloatOp::Sub,
                    Mul => FloatOp::Mul,
                    _ => return Err(format!("unverified Apple9 floating point {op:?}").into()),
                };
                arithmetic(s, fp)?;
                return self.out.float(fp, a, b, None)
            }
            let r = match op {
                BitAnd | LogicAnd => self.out.bit(Bit::And, a, b)?,
                BitOr | LogicOr => self.out.bit(Bit::Or, a, b)?,
                BitXor => self.out.bit(Bit::Xor, a, b)?,
                Add | Sub => self.out.add(a, b, op == Sub, 0)?,
                Mul => self.out.imad(a, b, &self.out.zero.clone())?,
                _ => return Err(format!("unsupported Apple9 integer {op:?}").into()),
            };
            self.narrow(&r, s)
        }).collect()
    }

    fn compare(&mut self, op: BinOp, s: IrScalar, a: &Reg, b: &Reg) -> Result<Reg> {
        use BinOp::*;
        let (lt, gt) = match s {
            IrScalar::F32 => (Pred::Flt, Pred::Fgt),
            _ if s.is_float() => return Err(format!("unverified Apple9 comparison on {s:?}").into()),
            _ if s.is_signed() => (Pred::Ilt, Pred::Igt),
            _ => (Pred::Ult, Pred::Ugt),
        };
        if op == Lt || op == Gt { return self.out.compare(if op == Lt { lt } else { gt }, a, b, false) }
        if !s.is_float() {
            if op == Le || op == Ge { return self.out.compare(if op == Le { gt } else { lt }, a, b, true) }
            let diff = self.out.bit(Bit::Xor, a, b)?;
            return self.out.compare(Pred::Ugt, &diff, &self.out.zero.clone(), op == Eq)
        }
        // Inverting an ordered float predicate alone would accept NaNs.
        let mask = self.out.literal(0x7fff_ffff)?;
        let inf = self.out.literal(f32::INFINITY.to_bits())?;
        let mut unordered = Vec::new();
        for r in [a, b] {
            let abs = self.out.bit(Bit::And, r, &mask)?;
            unordered.push(self.out.compare(Pred::Ugt, &abs, &inf, false)?);
        }
        let nan = self.out.bit(Bit::Or, &unordered[0], &unordered[1])?;
        let cmp = self.out.compare(if op == Le { gt } else { lt }, a, b, false)?;
        let mut ne = self.out.bit(Bit::Or, &nan, &cmp)?;
        if matches!(op, Eq | Ne) {
            let greater = self.out.compare(gt, a, b, false)?;
            ne = self.out.bit(Bit::Or, &ne, &greater)?;
        }
        if op == Ne { Ok(ne) } else { self.unary(UnOp::Not, IrScalar::Bool, &ne) }
    }

    pub(super) fn builtin(&mut self, op: Builtin, args: &[ExprId], ty: TyId) -> Result<Value> {
        use Builtin::*;
        use ComputeId::*;
        let ids = |ids: [ComputeId; 3]| Ok(ids.into_iter().map(Word::Id).collect());
        match op {
            GlobalId => ids([GlobalX, GlobalY, GlobalZ]),
            GroupId => ids([ThreadgroupX, ThreadgroupY, ThreadgroupZ]),
            LocalId => ids([LocalX, LocalY, LocalZ]),
            GroupCount => self.counts(0, 0, 3),
            ArrayLength => {
                let g = self.m.array_length_global(self.f, args).ok_or("expected runtime array")?;
                let offset = self.layout.array_length_offset(g).ok_or("missing array length")?;
                self.counts(self.layout.param_binding.ok_or("missing length root")? as u8, offset, 1)
            }
            PackHalf2 => {
                let v = self.eval(args[0])?;
                let [a, b] = &v[..] else { return Err("pack_half2 expects vec2f".into()) };
                let lo = self.out.half(a, false, false)?;
                let hi = self.out.half(b, false, false)?;
                Ok(vec![Word::Gpr(self.pack(&lo, &hi)?)])
            }
            Unpack2f16 | Unpack2x16Float => {
                let src = self.one(args[0])?;
                Ok(words(vec![self.out.half(&src, true, false)?, self.out.half(&src, true, true)?]))
            }
            Fma | Min | Max => {
                let s = self.scalar(ty)?;
                let a = self.eval(args[0])?;
                let b = self.eval(args[1])?;
                let c = if op == Fma {
                    arithmetic(s, FloatOp::Fma)?;
                    self.eval(args[2])?
                } else { vec![] };
                (0..self.m.lanes(ty) as usize).map(|i| {
                    let (a, b) = (lane(&a, i)?, lane(&b, i)?);
                    if op == Fma {
                        return self.out.float(FloatOp::Fma, a, b, Some(lane(&c, i)?)).map(Word::Gpr)
                    }
                    let test = self.compare(if op == Min { BinOp::Lt } else { BinOp::Gt }, s, a, b)?;
                    let dst = self.out.snapshot(b)?;
                    let at = self.out.when(&test, false)?;
                    self.out.copy(&dst, a)?;
                    self.out.end(at)?;
                    Ok(Word::Gpr(dst))
                }).collect()
            }
            _ => Err(format!("unsupported Apple9 builtin {op:?}").into()),
        }
    }
}
