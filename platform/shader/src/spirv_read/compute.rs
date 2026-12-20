#![forbid(unsafe_code)]

//! Compute intrinsics. Memory scopes, semantics, packing and signedness
//! must agree with the IR operation's contract.

use super::*;

impl Func<'_, '_> {
    fn compute_expr(&self, i: Inst<'_>, e: ExprId) -> Read<&Expr> {
        self.f.exprs.get(e as usize).ok_or(i.malformed("compute operand"))
    }

    fn compute_arg(&mut self, i: Inst<'_>, n: usize, ty: TyId) -> Read<ExprId> {
        let id = i.at(n)?;
        let e = self.numeric_value(i, id)?;
        if self.compute_expr(i, e)?.ty != ty { return Err(i.bad(id, "compute operand type")) }
        Ok(e)
    }

    fn memory_place(&mut self, i: Inst<'_>, id: u32, write: bool) -> Read<(ExprId, u32)> {
        let p = self.r.def(i, id)?;
        if !matches!(p.op, OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN | OP_CONVERT_U_TO_PTR) {
            return Err(i.bad(id, "expected a buffer element pointer"))
        }
        let (sc, elem) = self.r.pointer(i, p.at(0)?)?;
        let e = self.val(i, id)?;
        if self.compute_expr(i, e)?.ty != self.r.ty(i, elem)? {
            return Err(i.bad(id, "pointer element type"))
        }
        let mut base = e;
        let g = loop {
            match self.compute_expr(i, base)?.kind {
                ExprKind::Index(b, _) | ExprKind::Field(b, _) | ExprKind::Swizzle(b, _, 1) if b < base => base = b,
                ExprKind::Global(g) => break g,
                _ => return Err(i.unsupported("indirect compute pointer")),
            }
        };
        let kind = self.r.m.globals.get(g as usize).ok_or(i.bad(id, "missing buffer"))?.kind;
        match (kind, sc) {
            (IrGlobalKind::Io(IrIo::Workgroup), SC_WORKGROUP) => {}
            (IrGlobalKind::Io(IrIo::Storage(true)), SC_STORAGE_BUFFER) => {}
            (IrGlobalKind::Io(IrIo::Storage(false)), SC_STORAGE_BUFFER) =>
                return Err(i.unsupported("read-only storage buffer")),
            (IrGlobalKind::Io(IrIo::Storage(writable)), SC_PHYSICAL_STORAGE_BUFFER) if !write || writable => {}
            _ => return Err(i.unsupported("buffer access or storage class")),
        }
        Ok((e, sc))
    }

    pub(super) fn compute(&mut self, i: Inst<'_>, ty: TyId) -> Read<ExprId> {
        use Builtin::*;
        let (op, args) = match i.op {
            OP_CONTROL_BARRIER | OP_MEMORY_BARRIER => {
                let at = usize::from(i.op == OP_CONTROL_BARRIER);
                i.exact(at + 2)?;
                let exec = if at == 1 { Some(self.r.constant(i, i.at(0)?)?) } else { None };
                let mem = self.r.constant(i, i.at(at)?)?;
                let sem = self.r.constant(i, i.at(at+1)?)?;
                const LOCAL: u32 = SEMANTICS_ACQUIRE_RELEASE | SEMANTICS_WORKGROUP_MEMORY;
                const UNIFORM: u32 = SEMANTICS_ACQUIRE_RELEASE | SEMANTICS_UNIFORM_MEMORY;
                const BOTH: u32 = LOCAL | SEMANTICS_UNIFORM_MEMORY;
                // The IR strengthens workgroup fences to rendezvous. Neither
                // workgroup barrier can provide a device-wide memory fence.
                let op = match (exec, mem, sem) {
                    (None | Some(SCOPE_WORKGROUP), SCOPE_WORKGROUP, LOCAL) => WorkgroupBarrier,
                    (None | Some(SCOPE_WORKGROUP), SCOPE_WORKGROUP, BOTH) |
                    (None, SCOPE_WORKGROUP, UNIFORM) => Barrier,
                    (Some(SCOPE_SUBGROUP), SCOPE_SUBGROUP, LOCAL) => SubgroupBarrier,
                    (_, SCOPE_DEVICE, _) => return Err(i.unsupported("device-scope memory fence")),
                    (None, _, _) => return Err(i.unsupported(format!("memory barrier scope {mem} or semantics {sem:#x}"))),
                    _ => return Err(i.unsupported("barrier scopes or semantics")),
                };
                (op, vec![])
            }
            OP_U_DOT | OP_S_DOT | OP_SU_DOT => {
                if i.rest(4)? != [PACKED_VECTOR_FORMAT_4X8_BIT] {
                    return Err(i.unsupported("dot product packing"))
                }
                let a = self.compute_arg(i, 2, TY_U32)?;
                let b = self.compute_arg(i, 3, TY_U32)?;
                // SUDot takes the signed input first. The IR takes it last.
                match (i.op, ty) {
                    (OP_U_DOT, TY_U32) => (Dot4U8, vec![a, b]),
                    (OP_S_DOT, TY_I32) => (Dot4I8, vec![a, b]),
                    (OP_SU_DOT, TY_I32) => (Dot4U8I8, vec![b, a]),
                    _ => return Err(i.malformed("dot product result type")),
                }
            }
            OP_ATOMIC_LOAD..=OP_ATOMIC_XOR | OP_ATOMIC_F_ADD_EXT => self.atomic(i, ty)?,
            OP_COOPERATIVE_MATRIX_LOAD_KHR | OP_COOPERATIVE_MATRIX_STORE_KHR => self.matrix_io(i, ty)?,
            OP_COOPERATIVE_MATRIX_MUL_ADD_KHR => {
                i.exact(6)?;
                let a = self.numeric_value(i, i.at(2)?)?;
                let b = self.numeric_value(i, i.at(3)?)?;
                let c = self.compute_arg(i, 4, ty)?;
                let x = self.cooperative(i, self.compute_expr(i, a)?.ty)?;
                let y = self.cooperative(i, self.compute_expr(i, b)?.ty)?;
                let z = self.cooperative(i, ty)?;
                let signed = u32::from(x.scalar.is_signed()) | (u32::from(y.scalar.is_signed()) << 1)
                    | (u32::from(z.scalar.is_signed()) * 12);
                if x.usage != CooperativeUse::A || y.usage != CooperativeUse::B || z.usage != CooperativeUse::Accumulator
                    || x.cols != y.rows || x.rows != z.rows || y.cols != z.cols || i.at(5)? != signed {
                    return Err(i.unsupported("cooperative multiply shape or operands"))
                }
                (CooperativeMulAdd, vec![a, b, c])
            }
            _ => return self.subgroup(i, ty),
        };
        Ok(self.f.expr(ExprKind::Builtin(op, args), ty))
    }

    fn cooperative(&self, i: Inst<'_>, ty: TyId) -> Read<CooperativeMatrix> {
        match self.r.m.types.get(ty as usize) {
            Some(IrTy::CooperativeMatrix(cm)) => Ok(*cm),
            _ => Err(i.malformed("expected cooperative matrix")),
        }
    }

    fn matrix_io(&mut self, i: Inst<'_>, ty: TyId) -> Read<(Builtin, Vec<ExprId>)> {
        let store = i.op == OP_COOPERATIVE_MATRIX_STORE_KHR;
        let (ptr, sc) = self.memory_place(i, i.at(if store { 0 } else { 2 })?, store)?;
        let mut args = vec![ptr];
        let at = if store {
            let matrix = self.numeric_value(i, i.at(1)?)?;
            self.cooperative(i, self.compute_expr(i, matrix)?.ty)?;
            args.push(matrix);
            2
        } else {
            self.cooperative(i, ty)?;
            3
        };
        if self.r.constant(i, i.at(at)?)? > 1 { return Err(i.unsupported("cooperative matrix layout")) }
        let stride = self.numeric_value(i, i.at(at+1)?)?;
        if !matches!(self.compute_expr(i, stride)?.ty, TY_U32 | TY_I32) {
            return Err(i.malformed("cooperative matrix stride type"))
        }
        args.push(stride);
        args.push(self.val(i, i.at(at)?)?);
        let elem = self.compute_expr(i, ptr)?.ty;
        if !matches!(self.r.m.types.get(elem as usize), Some(IrTy::Scalar(_) | IrTy::Vec(..))) {
            return Err(i.unsupported("matrix memory element"))
        }
        let align = ir_layout(&self.r.m, elem).1;
        let shared = MEMORY_ACCESS_NON_PRIVATE_POINTER;
        match (sc, i.rest(at+2)?) {
            (SC_WORKGROUP, &[flags]) if flags == shared => {}
            (SC_PHYSICAL_STORAGE_BUFFER, &[flags, a]) if flags == (shared | MEMORY_ACCESS_ALIGNED) && a == align => {}
            _ => return Err(i.unsupported("cooperative memory access")),
        }
        Ok((if store { Builtin::CooperativeStore } else { Builtin::CooperativeLoad }, args))
    }

    fn atomic(&mut self, i: Inst<'_>, ty: TyId) -> Read<(Builtin, Vec<ExprId>)> {
        use Builtin::*;
        let op = match i.op {
            OP_ATOMIC_LOAD => AtomicLoad,
            OP_ATOMIC_STORE => AtomicStore,
            OP_ATOMIC_COMPARE_EXCHANGE => AtomicCas,
            OP_ATOMIC_EXCHANGE => AtomicExch,
            OP_ATOMIC_I_ADD | OP_ATOMIC_F_ADD_EXT => AtomicAdd,
            OP_ATOMIC_I_SUB => AtomicSub,
            OP_ATOMIC_S_MIN | OP_ATOMIC_U_MIN => AtomicMin,
            OP_ATOMIC_S_MAX | OP_ATOMIC_U_MAX => AtomicMax,
            OP_ATOMIC_AND => AtomicAnd,
            OP_ATOMIC_OR => AtomicOr,
            OP_ATOMIC_XOR => AtomicXor,
            _ => return Err(i.unsupported("atomic operation")),
        };
        let at = if op == AtomicStore { 0 } else { 2 };
        let (p, sc) = self.memory_place(i, i.at(at)?, op != AtomicLoad)?;
        let scope = if sc == SC_WORKGROUP { SCOPE_WORKGROUP } else { SCOPE_DEVICE };
        if self.r.constant(i, i.at(at+1)?)? != scope || self.r.constant(i, i.at(at+2)?)? != 0 {
            return Err(i.unsupported("atomic scope or semantics"))
        }
        let t = self.compute_expr(i, p)?.ty;
        if op != AtomicStore && t != ty { return Err(i.malformed("atomic result type")) }
        let supported = match i.op {
            OP_ATOMIC_F_ADD_EXT => t == TY_F32,
            OP_ATOMIC_S_MIN | OP_ATOMIC_S_MAX => t == TY_I32,
            OP_ATOMIC_U_MIN | OP_ATOMIC_U_MAX => t == TY_U32,
            _ => matches!(t, TY_I32 | TY_U32),
        };
        if !supported { return Err(i.unsupported("atomic data type")) }
        let mut args = vec![p];
        match op {
            AtomicLoad => i.exact(at+3)?,
            AtomicCas => {
                i.exact(at+6)?;
                if self.r.constant(i, i.at(at+3)?)? != 0 { return Err(i.unsupported("compare-exchange failure semantics")) }
                args.push(self.compute_arg(i, at+5, t)?);
                args.push(self.compute_arg(i, at+4, t)?);
            }
            _ => {
                i.exact(at+4)?;
                args.push(self.compute_arg(i, at+3, t)?);
            }
        }
        Ok((op, args))
    }

    fn subgroup(&mut self, i: Inst<'_>, mut ty: TyId) -> Read<ExprId> {
        use Builtin::*;
        if self.r.constant(i, i.at(2)?)? != SCOPE_SUBGROUP { return Err(i.unsupported("subgroup scope")) }
        let (op, args) = match i.op {
            OP_GROUP_NON_UNIFORM_ALL | OP_GROUP_NON_UNIFORM_ANY | OP_GROUP_NON_UNIFORM_BALLOT => {
                i.exact(4)?;
                let pred = self.compute_arg(i, 3, TY_BOOL)?;
                let op = if i.op == OP_GROUP_NON_UNIFORM_BALLOT {
                    if ty != self.r.m.vec_ty(4, IrScalar::U32) { return Err(i.malformed("ballot result type")) }
                    ty = TY_U32;
                    SubgroupBallot
                } else {
                    if ty != TY_BOOL { return Err(i.malformed("vote result type")) }
                    if i.op == OP_GROUP_NON_UNIFORM_ALL { SubgroupAll } else { SubgroupAny }
                };
                (op, vec![pred])
            }
            OP_GROUP_NON_UNIFORM_BROADCAST_FIRST => {
                i.exact(4)?;
                (SubgroupFirst, vec![self.compute_arg(i, 3, ty)?])
            }
            OP_GROUP_NON_UNIFORM_SHUFFLE..=OP_GROUP_NON_UNIFORM_SHUFFLE_DOWN => {
                i.exact(5)?;
                let op = match i.op {
                    OP_GROUP_NON_UNIFORM_SHUFFLE => SubgroupShuffle,
                    OP_GROUP_NON_UNIFORM_SHUFFLE_XOR => SubgroupShuffleXor,
                    OP_GROUP_NON_UNIFORM_SHUFFLE_UP => SubgroupShuffleUp,
                    _ => SubgroupShuffleDown,
                };
                (op, vec![self.compute_arg(i, 3, ty)?, self.compute_arg(i, 4, TY_U32)?])
            }
            _ => {
                i.exact(5)?;
                if i.at(3)? != GROUP_OPERATION_REDUCE { return Err(i.unsupported("subgroup group operation")) }
                let s = match self.r.m.types.get(ty as usize) {
                    Some(IrTy::Scalar(s) | IrTy::Vec(_, s)) => *s,
                    _ => return Err(i.malformed("subgroup reduction type")),
                };
                let op = match i.op {
                    OP_GROUP_NON_UNIFORM_F_ADD if s.is_float() => SubgroupAdd,
                    OP_GROUP_NON_UNIFORM_I_ADD if s.is_int() => SubgroupAdd,
                    OP_GROUP_NON_UNIFORM_F_MIN if s.is_float() => SubgroupMin,
                    OP_GROUP_NON_UNIFORM_S_MIN if s.is_signed() => SubgroupMin,
                    OP_GROUP_NON_UNIFORM_U_MIN if s.is_int() && !s.is_signed() => SubgroupMin,
                    OP_GROUP_NON_UNIFORM_F_MAX if s.is_float() => SubgroupMax,
                    OP_GROUP_NON_UNIFORM_S_MAX if s.is_signed() => SubgroupMax,
                    OP_GROUP_NON_UNIFORM_U_MAX if s.is_int() && !s.is_signed() => SubgroupMax,
                    _ => return Err(i.unsupported("subgroup opcode or type")),
                };
                (op, vec![self.compute_arg(i, 4, ty)?])
            }
        };
        Ok(self.f.expr(ExprKind::Builtin(op, args), ty))
    }
}

// Physical pointers in the software matrix lowering always originate at an
// array element. Retain the place separately and operate on byte offsets,
// so the IR never contains an integer that can be used as a raw pointer.
impl Func<'_, '_> {
    pub(super) fn address(&mut self, i: Inst<'_>, ty: TyId) -> Read<Option<ExprId>> {
        let source = i.at(2)?;
        let result = i.at(1)?;
        if i.op == OP_CONVERT_PTR_TO_U {
            i.exact(3)?;
            let (base, sc) = self.memory_place(i, source, false)?;
            if sc != SC_PHYSICAL_STORAGE_BUFFER || ty != TY_U64 {
                return Err(i.unsupported("address origin"))
            }
            self.array_origin(i, base)?;
            let zero = self.f.expr(ExprKind::Lit(IrLit::U64(0)), TY_U64);
            self.addresses.insert(result, (base, zero));
            return Ok(Some(zero))
        }
        let Some(&(base, offset)) = self.addresses.get(&source) else {
            if i.op == OP_CONVERT_U_TO_PTR { return Err(i.unsupported("integer pointer origin")) }
            return Ok(None)
        };
        let (array, start, scalar, lanes) = self.array_origin(i, base)?;
        let width = scalar.width();
        if i.op == OP_CONVERT_U_TO_PTR {
            i.exact(3)?;
            if self.r.pointer(i, i.at(0)?)?.0 != SC_PHYSICAL_STORAGE_BUFFER || ty != scalar.ty_id()
                || self.r.def(i, source)?.op != OP_BITWISE_AND || width > 4 {
                return Err(i.unsupported("untyped or unaligned matrix pointer"))
            }
            let stride = width * if lanes == 3 { 4 } else { lanes };
            let start = if self.compute_expr(i, start)?.ty == TY_U64 { start } else {
                self.f.expr(ExprKind::Convert(start), TY_U64)
            };
            let shift = self.f.expr(ExprKind::Lit(IrLit::U32(stride.trailing_zeros())), TY_U32);
            let elements = self.f.expr(ExprKind::Binary(BinOp::Shr, offset, shift), TY_U64);
            let index = self.f.expr(ExprKind::Binary(BinOp::Add, start, elements), TY_U64);
            let elem_ty = self.compute_expr(i, base)?.ty;
            let element = self.f.expr(ExprKind::Index(array, index), elem_ty);
            if lanes == 1 { return Ok(Some(element)) }
            let mask = self.f.expr(ExprKind::Lit(IrLit::U64(u64::from(stride - 1))), TY_U64);
            let within = self.f.expr(ExprKind::Binary(BinOp::BitAnd, offset, mask), TY_U64);
            let shift = self.f.expr(ExprKind::Lit(IrLit::U32(width.trailing_zeros())), TY_U32);
            let lane = self.f.expr(ExprKind::Binary(BinOp::Shr, within, shift), TY_U64);
            return Ok(Some(self.f.expr(ExprKind::Index(element, lane), ty)))
        }
        i.exact(4)?;
        if ty != TY_U64 || self.addresses.contains_key(&i.at(3)?) {
            return Err(i.unsupported("matrix address arithmetic"))
        }
        let rhs = self.compute_arg(i, 3, TY_U64)?;
        let next = match i.op {
            OP_I_ADD if matches!(self.compute_expr(i, offset)?.kind, ExprKind::Lit(IrLit::U64(0))) => rhs,
            OP_I_ADD => self.f.expr(ExprKind::Binary(BinOp::Add, offset, rhs), TY_U64),
            OP_BITWISE_AND if matches!(self.compute_expr(i, rhs)?.kind,
                ExprKind::Lit(IrLit::U64(mask)) if mask == !(u64::from(width) - 1)) => {
                self.f.expr(ExprKind::Binary(BinOp::BitAnd, offset, rhs), TY_U64)
            }
            _ => return Err(i.unsupported("matrix address arithmetic")),
        };
        self.addresses.insert(result, (base, next));
        Ok(Some(next))
    }

    fn array_origin(&self, i: Inst<'_>, base: ExprId) -> Read<(ExprId, ExprId, IrScalar, u32)> {
        let expr = self.compute_expr(i, base)?;
        let ExprKind::Index(array, start) = expr.kind else {
            return Err(i.unsupported("address of non-element"))
        };
        let root = self.compute_expr(i, array)?;
        if !matches!(root.kind, ExprKind::Global(_))
            || !matches!(self.r.m.types.get(root.ty as usize), Some(IrTy::Array(elem, 0)) if *elem == expr.ty)
            || !matches!(self.compute_expr(i, start)?.ty, TY_U32 | TY_I32 | TY_U64 | TY_I64) {
            return Err(i.unsupported("address outside a storage array"))
        }
        let (scalar, lanes) = match self.r.m.types.get(expr.ty as usize) {
            Some(IrTy::Scalar(s)) => (*s, 1),
            Some(IrTy::Vec(n @ 2..=4, s)) => (*s, u32::from(*n)),
            _ => return Err(i.unsupported("address of aggregate")),
        };
        Ok((array, start, scalar, lanes))
    }
}

// A sequence is consumed only when every result type, operand and edge in
// the lowering agrees. Intermediate IDs are private to the sequence and
// cannot be referenced by later instructions.
struct Sequence<'s, 'a, 'r> {
    rest: &'s [Inst<'a>],
    head: Inst<'a>,
    r: &'r Reader<'a>,
}

impl<'a> Sequence<'_, 'a, '_> {
    fn take(&mut self, op: u32) -> Read<Inst<'a>> {
        let (&i, rest) = self.rest.split_first().ok_or(self.head.malformed("truncated compute sequence"))?;
        if i.op != op { return Err(i.unsupported("compute sequence opcode")) }
        self.rest = rest;
        Ok(i)
    }

    fn instruction(&mut self, op: u32, args: &[u32]) -> Read<()> {
        let i = self.take(op)?;
        if i.args != args { return Err(i.unsupported("compute sequence operands")) }
        Ok(())
    }

    fn typed(&mut self, op: u32, ty: TyId, n: usize) -> Read<Inst<'a>> {
        let i = self.take(op)?;
        i.exact(n + 2)?;
        if self.r.ty(i, i.at(0)?)? != ty { return Err(i.malformed("compute sequence type")) }
        Ok(i)
    }

    fn value(&mut self, op: u32, ty: TyId, args: &[u32]) -> Read<u32> {
        let i = self.typed(op, ty, args.len())?;
        if i.rest(2)? != args { return Err(i.unsupported("compute sequence operands")) }
        i.at(1)
    }

    fn pointer(&mut self, op: u32, sc: u32, ty: TyId, args: &[u32]) -> Read<u32> {
        let i = self.take(op)?;
        let (space, elem) = self.r.pointer(i, i.at(0)?)?;
        if space != sc || self.r.ty(i, elem)? != ty || i.rest(2)? != args {
            return Err(i.unsupported("compute sequence pointer"))
        }
        i.at(1)
    }

    fn literal(&self, id: u32, lit: IrLit) -> Read<()> {
        if self.r.literals.get(&id) != Some(&lit) { return Err(self.head.bad(id, "compute sequence literal")) }
        Ok(())
    }

    fn atomic_add(&mut self, entry: u32) -> Read<(u32, u32, u32, u32)> {
        let address = self.typed(OP_CONVERT_PTR_TO_U, TY_U64, 1)?;
        let ptr = self.pointer(OP_CONVERT_U_TO_PTR, SC_PHYSICAL_STORAGE_BUFFER, TY_U32, &[address.at(1)?])?;
        let initial = self.typed(OP_ATOMIC_LOAD, TY_U32, 3)?;
        let scope = initial.at(3)?;
        let sem = initial.at(4)?;
        self.literal(scope, IrLit::U32(SCOPE_DEVICE))?;
        self.literal(sem, IrLit::U32(0))?;
        let br = self.take(OP_BRANCH)?;
        br.exact(1)?;
        let header = br.at(0)?;
        self.instruction(OP_LABEL, &[header])?;
        let phi = self.typed(OP_PHI, TY_U32, 4)?;
        if initial.at(2)? != ptr || phi.at(2)? != initial.at(1)? || phi.at(3)? != entry {
            return Err(initial.unsupported("atomic retry loop"))
        }
        let expected = phi.at(1)?;
        let retry = phi.at(5)?;
        let old = self.value(OP_BITCAST, TY_F32, &[expected])?;
        let sum = self.typed(OP_F_ADD, TY_F32, 2)?;
        let next = self.value(OP_BITCAST, TY_U32, &[sum.at(1)?])?;
        let seen = self.value(OP_ATOMIC_COMPARE_EXCHANGE, TY_U32, &[ptr, scope, sem, sem, next, expected])?;
        if sum.at(2)? != old || phi.at(4)? != seen { return Err(phi.unsupported("atomic retry value")) }
        let done = self.value(OP_I_EQUAL, TY_BOOL, &[expected, seen])?;
        let merge = self.take(OP_LOOP_MERGE)?;
        if merge.rest(1)? != [retry, 0] { return Err(merge.unsupported("atomic retry merge")) }
        let end = merge.at(0)?;
        self.instruction(OP_BRANCH_CONDITIONAL, &[done, end, retry])?;
        self.instruction(OP_LABEL, &[retry])?;
        self.instruction(OP_BRANCH, &[header])?;
        self.instruction(OP_LABEL, &[end])?;
        Ok((address.at(2)?, sum.at(3)?, old, end))
    }
}

impl<'a> Func<'_, 'a> {
    pub(super) fn special_sequence(&mut self, stream: &[Inst<'a>], entry: u32) -> Read<(usize, u32)> {
        let Some(&head) = stream.first() else { return Ok((0, 0)) };
        let mut seq = Sequence { rest: stream, head, r: self.r };
        if head.op == OP_U_CONVERT {
            let Some(&(base, offset)) = self.addresses.get(&head.at(2)?) else { return Ok((0, 0)) };
            let (_, _, scalar, _) = self.array_origin(head, base)?;
            let low = seq.value(OP_U_CONVERT, TY_U32, &[head.at(2)?])?;
            let masked = seq.typed(OP_BITWISE_AND, TY_U32, 2)?;
            if masked.at(2)? != low { return Err(masked.unsupported("unmasked matrix address")) }
            seq.literal(masked.at(3)?, IrLit::U32(scalar.width() - 1))?;
            let mask = self.val(masked, masked.at(3)?)?;
            let low = self.f.expr(ExprKind::Convert(offset), TY_U32);
            let byte = self.f.expr(ExprKind::Binary(BinOp::BitAnd, low, mask), TY_U32);
            self.values.insert(masked.at(1)?, byte);
            self.events.push(Event::Def(byte, false, None));
            return Ok((2, 0))
        }
        if head.op == OP_CONVERT_PTR_TO_U && stream.get(1).is_some_and(|i| i.op == OP_CONVERT_U_TO_PTR) {
            let (pointer, value, old, end) = seq.atomic_add(entry)?;
            let consumed = stream.len() - seq.rest.len();
            let (p, sc) = self.memory_place(head, pointer, true)?;
            let v = self.numeric_value(head, value)?;
            if sc != SC_PHYSICAL_STORAGE_BUFFER || self.compute_expr(head, p)?.ty != TY_F32
                || self.compute_expr(head, v)?.ty != TY_F32 {
                return Err(head.unsupported("emulated atomic add operands"))
            }
            let e = self.f.expr(ExprKind::Builtin(Builtin::AtomicAdd, vec![p, v]), TY_F32);
            self.values.insert(old, e);
            self.events.push(Event::Def(e, true, None));
            return Ok((consumed, end))
        }
        if self.addresses.is_empty() || !matches!(head.op, OP_U_GREATER_THAN_EQUAL | OP_I_ADD) {
            return Ok((0, 0))
        }
        let dynamic = head.op == OP_U_GREATER_THAN_EQUAL;
        let at = if dynamic { 4 } else { 0 };
        let Some(&read) = stream.get(at) else { return Ok((0, 0)) };
        if read.op != OP_I_ADD || !stream.get(at + 1).is_some_and(|i| i.op == OP_CONVERT_U_TO_PTR) {
            return Ok((0, 0))
        }
        let address = read.at(2)?;
        let Some(&(source, _)) = self.addresses.get(&address) else { return Ok((0, 0)) };
        if self.r.def(head, address)?.op != OP_CONVERT_PTR_TO_U { return Err(head.unsupported("async copy source")) }
        let length = head.at(2)?;
        let mut bytes = 0;
        let mut end = 0;
        let mut dest = None;
        loop {
            let word = if dynamic {
                let (word, merge) = seq.guarded_word(address, bytes, length)?;
                end = merge;
                word
            } else {
                seq.physical_read(address, bytes, TY_U64)?
            };
            let low = seq.copy_store(bytes, word, false)?;
            let high = seq.copy_store(bytes + 4, word, true)?;
            if low != high || dest.is_some_and(|d| d != low) {
                return Err(head.unsupported("noncontiguous async copy"))
            }
            dest = Some(low);
            bytes += 8;
            if bytes == 16 || !seq.rest.first().is_some_and(|i| i.op == head.op && i.at(2).ok() == Some(length)) {
                break
            }
        }
        let consumed = stream.len() - seq.rest.len();
        let (root, start) = dest.ok_or(head.malformed("empty async copy"))?;
        let destination = self.copy_destination(head, root, start)?;
        let len = if dynamic {
            self.compute_arg(head, 2, TY_U32)?
        } else {
            self.f.expr(ExprKind::Lit(IrLit::U32(bytes)), TY_U32)
        };
        let op = if bytes == 16 { Builtin::AsyncCopy16 } else { Builtin::AsyncCopy8 };
        let copy = self.f.expr(ExprKind::Builtin(op, vec![destination, source, len]), TY_VOID);
        self.events.push(Event::Statement(Stmt::Expr(copy)));
        Ok((consumed, end))
    }
}

// AsyncCopy{8,16} reads each complete 8-byte word in one transaction. A
// dynamic length also emits eight individually guarded byte reads on its
// short path. In particular, do not turn a short read into a wide load.
impl Sequence<'_, '_, '_> {
    fn immediate(&mut self, op: u32, ty: TyId, lhs: u32, value: IrLit) -> Read<u32> {
        let i = self.typed(op, ty, 2)?;
        if i.at(2)? != lhs { return Err(i.unsupported("async copy operand")) }
        self.literal(i.at(3)?, value)?;
        i.at(1)
    }

    fn physical_read(&mut self, base: u32, byte: u32, ty: TyId) -> Read<u32> {
        let at = self.immediate(OP_I_ADD, TY_U64, base, IrLit::U64(u64::from(byte)))?;
        let p = self.pointer(OP_CONVERT_U_TO_PTR, SC_PHYSICAL_STORAGE_BUFFER, ty, &[at])?;
        let load = self.typed(OP_LOAD, ty, 3)?;
        if load.at(2)? != p || load.at(3)? & !MEMORY_ACCESS_NON_PRIVATE_POINTER != MEMORY_ACCESS_ALIGNED
            || load.at(4)? != if ty == TY_U64 { 8 } else { 1 } {
            return Err(load.unsupported("async copy load"))
        }
        load.at(1)
    }

    fn guard(&mut self, op: u32, len: u32, limit: u32) -> Read<(u32, u32, u32)> {
        let pred = self.immediate(op, TY_BOOL, len, IrLit::U32(limit))?;
        let merge = self.take(OP_SELECTION_MERGE)?;
        if merge.rest(1)? != [0] { return Err(merge.unsupported("async copy merge")) }
        let branch = self.take(OP_BRANCH_CONDITIONAL)?;
        branch.exact(3)?;
        if branch.at(0)? != pred { return Err(branch.unsupported("async copy predicate")) }
        self.instruction(OP_LABEL, &[branch.at(1)?])?;
        Ok((branch.at(1)?, branch.at(2)?, merge.at(0)?))
    }

    fn guarded_word(&mut self, base: u32, byte: u32, len: u32) -> Read<(u32, u32)> {
        let (yes, no, merge) = self.guard(OP_U_GREATER_THAN_EQUAL, len, byte + 8)?;
        let full = self.physical_read(base, byte, TY_U64)?;
        self.instruction(OP_BRANCH, &[merge])?;
        self.instruction(OP_LABEL, &[no])?;
        let mut last = no;
        let mut short = 0;
        for k in 0..8 {
            let (read, skip, end) = self.guard(OP_U_GREATER_THAN, len, byte + k)?;
            let b = self.physical_read(base, byte + k, TY_U8)?;
            let wide = self.value(OP_U_CONVERT, TY_U64, &[b])?;
            self.instruction(OP_BRANCH, &[end])?;
            self.instruction(OP_LABEL, &[skip])?;
            self.instruction(OP_BRANCH, &[end])?;
            self.instruction(OP_LABEL, &[end])?;
            let phi = self.typed(OP_PHI, TY_U64, 4)?;
            self.literal(phi.at(4)?, IrLit::U64(0))?;
            if phi.at(2)? != wide || phi.at(3)? != read || phi.at(5)? != skip {
                return Err(phi.unsupported("async copy short read"))
            }
            if k == 0 { short = phi.at(4)?; }
            let part = self.immediate(OP_SHIFT_LEFT_LOGICAL, TY_U64, phi.at(1)?, IrLit::U32(8 * k))?;
            short = self.value(OP_BITWISE_OR, TY_U64, &[short, part])?;
            last = end;
        }
        self.instruction(OP_BRANCH, &[merge])?;
        self.instruction(OP_LABEL, &[merge])?;
        let word = self.value(OP_PHI, TY_U64, &[full, yes, short, last])?;
        Ok((word, merge))
    }

    fn copy_store(&mut self, byte: u32, word: u32, high: bool) -> Read<(u32, u32)> {
        let at = self.typed(OP_I_ADD, TY_U32, 2)?;
        self.literal(at.at(3)?, IrLit::U32(byte))?;
        let index = self.immediate(OP_U_DIV, TY_U32, at.at(1)?, IrLit::U32(16))?;
        let rel = self.immediate(OP_U_MOD, TY_U32, at.at(1)?, IrLit::U32(16))?;
        let lane = self.immediate(OP_U_DIV, TY_U32, rel, IrLit::U32(4))?;
        self.immediate(OP_U_MOD, TY_U32, rel, IrLit::U32(4))?;
        let bits = if high { self.immediate(OP_SHIFT_RIGHT_LOGICAL, TY_U64, word, IrLit::U32(32))? } else { word };
        let value = self.value(OP_U_CONVERT, TY_U32, &[bits])?;
        let root = self.rest.first().ok_or(at.malformed("async copy pointer"))?.at(2)?;
        let p = self.pointer(OP_ACCESS_CHAIN, SC_WORKGROUP, TY_U32, &[root, index, lane])?;
        let store = self.take(OP_STORE)?;
        if store.at(0)? != p || store.at(1)? != value || !matches!(store.rest(2)?, [] | [MEMORY_ACCESS_NON_PRIVATE_POINTER]) {
            return Err(store.unsupported("async copy store"))
        }
        Ok((root, at.at(2)?))
    }
}

impl Func<'_, '_> {
    fn copy_destination(&mut self, i: Inst<'_>, root: u32, start: u32) -> Read<ExprId> {
        let Some(Root::Global(g)) = self.root(root, None) else { return Err(i.bad(root, "workgroup array")) };
        let global = self.r.m.globals.get(g as usize).ok_or(i.bad(root, "workgroup array"))?;
        let Some(&IrTy::Array(elem, n)) = self.r.m.types.get(global.ty as usize) else {
            return Err(i.bad(root, "async copy destination array"))
        };
        if n == 0 || global.kind != IrGlobalKind::Io(IrIo::Workgroup)
            || !matches!(self.r.m.types.get(elem as usize), Some(IrTy::Vec(4, IrScalar::U32))) {
            return Err(i.unsupported("async copy destination layout"))
        }
        let base = self.val(i, root)?;
        let offset = self.numeric_value(i, start)?;
        let ExprKind::Binary(BinOp::Add, zero, bytes) = self.compute_expr(i, offset)?.kind else {
            return Err(i.unsupported("async copy destination offset"))
        };
        let ExprKind::Binary(BinOp::Mul, idx, stride) = self.compute_expr(i, bytes)?.kind else {
            return Err(i.unsupported("async copy destination stride"))
        };
        if !matches!(self.compute_expr(i, zero)?.kind, ExprKind::Lit(IrLit::U32(0)))
            || !matches!(self.compute_expr(i, stride)?.kind, ExprKind::Lit(IrLit::U32(16)))
            || self.compute_expr(i, idx)?.ty != TY_U32 {
            return Err(i.unsupported("async copy destination index"))
        }
        Ok(self.f.expr(ExprKind::Index(base, idx), elem))
    }
}
