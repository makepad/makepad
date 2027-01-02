//! Arithmetic, comparisons, 128-bit operations and casts.

use super::*;

impl<'a> Lcx<'a> {
    /// `a cond b` (Lt/Le/Gt/Ge) for tuples / arrays of primitives, lexicographically.
    pub(super) fn lex_cmp(&mut self, pa: &Place, pb: &Place, t: TyId, cond: Cond) -> Option<VReg> {
        let ea = self.prim_elems(pa, t)?;
        let eb = self.prim_elems(pb, t)?;
        let res = self.f.vreg(Cls::I);
        let join = self.f.block();
        let strict = match cond {
            Cond::Lt | Cond::Le => Cond::Lt,
            _ => Cond::Gt,
        };
        for ((xa, et), (xb, _)) in ea.iter().zip(eb.iter()) {
            let x = self.read_place(xa, *et);
            let x = self.to_leaves(x, *et);
            let y = self.read_place(xb, *et);
            let y = self.to_leaves(y, *et);
            let fl = matches!(self.kind_ref(*et), TyKind::Float(_));
            let f64_ = self.is_f64(*et);
            let signed = matches!(self.kind_ref(*et), TyKind::Int(_)) && self.int_ty(*et).signed;
            let eq = self.f.vreg(Cls::I);
            if fl {
                self.emit(Inst::FCmp(Cond::Eq, f64_, eq, x[0], y[0]));
            } else {
                self.emit(Inst::ICmp(Cond::Eq, signed, eq, x[0], y[0]));
            }
            let next = self.f.block();
            let differ = self.f.block();
            self.term(Term::Branch(eq, next, differ));
            self.switch(differ);
            if fl {
                self.emit(Inst::FCmp(strict, f64_, res, x[0], y[0]));
            } else {
                self.emit(Inst::ICmp(strict, signed, res, x[0], y[0]));
            }
            self.goto(join);
            self.switch(next);
        }
        // every element equal: only `<=` / `>=` hold
        let all_eq = matches!(cond, Cond::Le | Cond::Ge) as i64;
        self.emit(Inst::Iconst(res, all_eq));
        self.goto(join);
        self.switch(join);
        Some(res)
    }

    // ------------------------------------------------------------ operators

    /// `<`/`<=`/`>`/`>=` with no operator resolution recorded on a type that is not built in:
    /// a PartialOrd method call (rustc: comparison operators on non-builtin types are
    /// `PartialOrd::lt/le/gt/ge(&a, &b)`). Tuples and arrays of primitives compare inline.
    pub(super) fn trait_ordering(&self, op: BinOp, t: TyId) -> bool {
        let prim = |k: &TyKind| matches!(k, TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char);
        matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge)
            && !matches!(self.kind(t), TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Ptr(..) | TyKind::FnPtr(..))
            && !match self.kind(t) {
                TyKind::Tuple(v) => self.u.tcx.tys.list(v).iter().all(|e| prim(&self.kind(*e))),
                TyKind::Array(e, n) => prim(&self.kind(e)) && n.try_to_target_usize(&self.u.tcx.tys).is_some_and(|n| n <= 64),
                _ => false,
            }
    }

    /// Comparison operators borrow both operands, including unsized places.
    pub(super) fn lower_cmp_call(&mut self, a: ExprId, b: ExprId, method: DefId, args: &[TyId], t: TyId) -> Val {
        let at = self.body_ty(a);
        let bt = self.body_ty(b);
        let (pa, ta) = self.lower_place(a);
        let ra = self.ref_to_place(&pa, ta);
        // a right operand coerced to the impl's Rhs is borrowed as the coerced value: `&usize <
        // &&usize` is `PartialOrd::lt(&a, &(*b as &usize))` (the one `PartialOrd<&B> for &A` impl
        // fixes Rhs before the operand is coerced, rustc op.rs). Borrowing the operand's own place
        // handed the impl a `&&&usize` as a `&&usize`, and it compared a pointer with the value
        // (relax issue 87).
        let (pb, tb, bt) = match args.get(1) {
            Some(&rhs) if rhs != bt && self.b.coerce(b.0).is_some() => {
                let v = self.lower_expr_coerced(b, rhs);
                (self.val_to_place(v), rhs, rhs)
            }
            _ => {
                let (pb, tb) = self.lower_place(b);
                (pb, tb, bt)
            }
        };
        let rb = self.ref_to_place(&pb, tb);
        let instance = self.resolve_instance(method, args);
        let rta = self.u.tcx.tys.intern(TyKind::Ref(false, at, crate::types::RegionId::ERASED));
        let rtb = self.u.tcx.tys.intern(TyKind::Ref(false, bt, crate::types::RegionId::ERASED));
        self.emit_instance(instance, vec![(Val::L(ra), rta), (Val::L(rb), rtb)], t)
    }

    pub(super) fn lower_binary(&mut self, op: BinOp, a: ExprId, b: ExprId, t: TyId) -> Val {
        match op {
            BinOp::And | BinOp::Or => {
                let res = self.f.vreg(Cls::I);
                let rhs = self.f.block();
                let short = self.f.block();
                let join = self.f.block();
                // both operands of a lazy boolean operator are terminating scopes (rustc
                // region.rs resolve_expr): their temporaries drop right after the operand, so a
                // skipped right-hand side never drops temporaries it did not create
                let at = self.body_ty(a);
                let mark = self.scratch.stmt_temps.len();
                let av = self.lower_expr(a);
                let av = self.to_leaves(av, at);
                self.drop_stmt_temps_from(mark);
                // a diverging operand (`return false && ..`) has no value: what follows is dead
                if av.is_empty() {
                    self.term(Term::Unreachable);
                } else if op == BinOp::And {
                    self.term(Term::Branch(av[0], rhs, short));
                } else {
                    self.term(Term::Branch(av[0], short, rhs));
                }
                self.switch(short);
                self.emit(Inst::Iconst(res, if op == BinOp::And { 0 } else { 1 }));
                self.goto(join);
                self.switch(rhs);
                let bt = self.body_ty(b);
                let mark = self.scratch.stmt_temps.len();
                let bv = self.lower_expr(b);
                let bv = self.to_leaves(bv, bt);
                self.drop_stmt_temps_from(mark);
                if bv.is_empty() {
                    // `true || return false`: the right operand diverges
                    self.term(Term::Unreachable);
                } else {
                    self.emit(Inst::Mov(res, bv[0]));
                    self.goto(join);
                }
                self.switch(join);
                Val::L(SmallVRegs::single(res))
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let at = self.body_ty(a);
                if self.trait_ordering(op, at) {
                    // A concrete non-primitive operand still needs PartialOrd when no
                    // operator resolution was recorded on the typed body.
                    let name = match op {
                        BinOp::Lt => "lt",
                        BinOp::Le => "le",
                        BinOp::Gt => "gt",
                        _ => "ge",
                    };
                    let method = self.u.tcx.lang_items.get(LangItem::PartialOrd).and_then(|td| {
                        self.u.prog.traits[self.u.prog.def(td).sub as usize].iter().copied().find(|it| self.u.prog.name(*it) == name)
                    });
                    let Some(method) = method else {
                        self.err(self.pos, format!("missing PartialOrd::{}", name));
                        return self.dummy_val(t);
                    };
                    return self.lower_cmp_call(a, b, method, &[at, self.body_ty(b)], t);
                }
                let av = self.lower_expr(a);
                // (`fn_ptr == fn_item`: the rhs reified to the lhs pointer type)
                let bv = self.lower_expr_coerced(b, at);
                // `&a < &b` on primitives compares the values
                let (av, bv, at) = match self.kind(at) {
                    TyKind::Ref(_, inner, _) if matches!(self.kind_ref(inner), TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Ref(..) | TyKind::FnPtr(..)) => {
                        let bt = self.body_ty(b);
                        let (x, xt) = self.prim_leaves(av, at);
                        let (y, _) = self.prim_leaves(bv, bt);
                        if matches!(self.kind_ref(xt), TyKind::Ref(..)) {
                            (Val::L(x), Val::L(y), at)
                        } else {
                            (Val::L(x), Val::L(y), xt)
                        }
                    }
                    _ => (av, bv, at),
                };
                let cond = match op {
                    BinOp::Eq => Cond::Eq,
                    BinOp::Ne => Cond::Ne,
                    BinOp::Lt => Cond::Lt,
                    BinOp::Le => Cond::Le,
                    BinOp::Gt => Cond::Gt,
                    _ => Cond::Ge,
                };
                match self.kind(at) {
                    TyKind::Float(_) => {
                        let f64_ = self.is_f64(at);
                        let av = self.to_leaves(av, at);
                        let bv = self.to_leaves(bv, at);
                        let d = self.f.vreg(Cls::I);
                        self.emit(Inst::FCmp(cond, f64_, d, av[0], bv[0]));
                        Val::L(SmallVRegs::single(d))
                    }
                    // a fat raw pointer (`*const [T]`, `*const dyn Tr`) compares (address, metadata)
                    // like rustc (slice length / vtable included; ordering lexicographic)
                    TyKind::Ptr(_, inner) if self.unsized_ty(inner) => {
                        let av = self.to_leaves(av, at);
                        let bv = self.to_leaves(bv, at);
                        let res = self.f.vreg(Cls::I);
                        let join = self.f.block();
                        let eq0 = self.f.vreg(Cls::I);
                        self.emit(Inst::ICmp(Cond::Eq, false, eq0, av[0], bv[0]));
                        let same = self.f.block();
                        let differ = self.f.block();
                        self.term(Term::Branch(eq0, same, differ));
                        self.switch(differ);
                        let c = match cond {
                            Cond::Le => Cond::Lt,
                            Cond::Ge => Cond::Gt,
                            c => c,
                        };
                        self.emit(Inst::ICmp(c, false, res, av[0], bv[0]));
                        self.goto(join);
                        self.switch(same);
                        let m1 = av.get(1).copied().unwrap_or(av[0]);
                        let m2 = bv.get(1).copied().unwrap_or(bv[0]);
                        self.emit(Inst::ICmp(cond, false, res, m1, m2));
                        self.goto(join);
                        self.switch(join);
                        Val::L(SmallVRegs::single(res))
                    }
                    TyKind::Int(_) | TyKind::Bool | TyKind::Char | TyKind::Ptr(..) | TyKind::FnPtr(..) => {
                        let signed = self.int_ty(at).signed && matches!(self.kind_ref(at), TyKind::Int(_));
                        let av = self.to_leaves(av, at);
                        let bv = self.to_leaves(bv, at);
                        let d = self.f.vreg(Cls::I);
                        self.emit(Inst::ICmp(cond, signed, d, av[0], bv[0]));
                        Val::L(SmallVRegs::single(d))
                    }
                    _ => {
                        if cond == Cond::Eq || cond == Cond::Ne {
                            let c = self.eq_vals(av, bv, at);
                            if cond == Cond::Ne {
                                let d = self.f.vreg(Cls::I);
                                self.emit(Inst::ICmpI(Cond::Eq, false, d, c, 0));
                                return Val::L(SmallVRegs::single(d));
                            }
                            return Val::L(SmallVRegs::single(c));
                        }
                        // tuples / arrays of primitives (no impl selected): lexicographic, as
                        // core's tuple and array PartialOrd impls (`partial_cmp` per element:
                        // the first unequal pair decides, NaN pairs compare false)
                        let pa = self.val_to_place(av);
                        let pb = self.val_to_place(bv);
                        match self.lex_cmp(&pa, &pb, at, cond) {
                            Some(r) => Val::L(SmallVRegs::single(r)),
                            None => {
                                self.err(self.pos, "ordering comparison of non-primitive types is not supported yet".to_string());
                                Val::L(SmallVRegs::single(self.iconst(0)))
                            }
                        }
                    }
                }
            }
            _ => {
                let at = self.body_ty(a);
                let bt = self.body_ty(b);
                let av = self.lower_expr(a);
                let (av, lt) = self.prim_leaves(av, at);
                let bv = self.lower_expr(b);
                let (bv, bt) = self.prim_leaves(bv, bt);
                if av.is_empty() || bv.is_empty() {
                    let (x, y) = (crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, at), crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, bt));
                    self.err(self.pos, format!("internal: arithmetic on `{}` and `{}` without values -- Relax bug, report it", x, y));
                    return self.dummy_val(t);
                }
                if !self.scalar_operands(op, t, lt, bt, a, false) {
                    return self.dummy_val(t);
                }
                let r = self.arith(op, t, av[0], bv[0], bt);
                Val::L(SmallVRegs::single(r))
            }
        }
    }

    /// The address of fn item `d` as a value (fn pointer, `as` cast): a foreign fn is the
    /// symbol the loader resolves -- the address a direct call uses -- never a JIT slot.
    pub(super) fn fn_item_addr(&mut self, d: DefId, args: Vec<TyId>) -> VReg {
        let r = self.f.vreg(Cls::I);
        if self.u.prog.def(d).kind == DefKind::ForeignFn {
            if let Some(a) = self.u.foreign_code_sym(d) {
                self.emit(Inst::Addr(r, a));
                return r;
            }
        }
        let instance = Instance::resolve_for_fn_ptr(&self.u.tcx, &self.u.prog, d, &args).expect("fn pointer instance");
        let id = self.u.instance_fn_id(instance);
        self.check_loader_only(id);
        self.emit(Inst::FnAddr(r, id));
        r
    }

    // ------------------------------------------------------------ 128-bit integers (lo, hi)

    pub(super) fn wide_signed(&self, t: TyId) -> bool {
        matches!(self.u.tcx.tys.kind(t), TyKind::Int(Prim::I128))
    }

    /// The unsigned integer type of an address (u64; wasm32: u32, its arithmetic wraps there).
    pub(super) fn ptr_ty(&self) -> IntTy {
        if self.pb() == 4 { relax_backend::rir::U32 } else { U64 }
    }

    pub(super) fn ibin(&mut self, op: IOp, signed: bool, a: VReg, b: VReg) -> VReg {
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(op, IntTy { bits: 64, signed }, d, a, b));
        d
    }

    pub(super) fn and_k(&mut self, a: VReg, k: i64) -> VReg {
        let kk = self.iconst(k);
        self.ibin(IOp::And, false, a, kk)
    }

    /// logical shift right by a constant
    pub(super) fn shr_k(&mut self, a: VReg, k: i64) -> VReg {
        let kk = self.iconst(k);
        self.ibin(IOp::Shr, false, a, kk)
    }

    pub(super) fn popcount64(&mut self, x: VReg) -> VReg {
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::IBit(relax_backend::rir::BitOp::Popcnt, d, x));
        d
    }

    /// leading zeros of a 64-bit value (64 for 0)
    pub(super) fn clz64(&mut self, x: VReg) -> VReg {
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::IBit(relax_backend::rir::BitOp::Clz, d, x));
        d
    }

    /// trailing zeros of a 64-bit value (64 for 0)
    pub(super) fn ctz64(&mut self, x: VReg) -> VReg {
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::IBit(relax_backend::rir::BitOp::Ctz, d, x));
        d
    }

    pub(super) fn rev64(&mut self, x: VReg) -> VReg {
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::IBit(relax_backend::rir::BitOp::Rev, d, x));
        d
    }

    pub(super) fn bswap64(&mut self, x: VReg) -> VReg {
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::IBit(relax_backend::rir::BitOp::Bswap, d, x));
        d
    }

    pub(super) fn icmp(&mut self, c: Cond, signed: bool, a: VReg, b: VReg) -> VReg {
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::ICmp(c, signed, d, a, b));
        d
    }

    /// (lo, hi) of an integer value of type `t` (narrower ints are extended).
    pub(super) fn wide_parts(&mut self, v: Val, t: TyId) -> (VReg, VReg) {
        let (r, t) = self.prim_leaves(v, t);
        if self.is_wide(t) {
            return (r[0], r.get(1).copied().unwrap_or(r[0]));
        }
        let it = self.int_ty(t);
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::Conv(Conv::IntToInt(IntTy { bits: 64, signed: it.signed }), d, r[0]));
        let hi = if it.signed {
            let k = self.iconst(63);
            self.ibin(IOp::Shr, true, d, k)
        } else {
            self.iconst(0)
        };
        (d, hi)
    }

    /// 64 x 64 -> high 64 bits of the unsigned product: one MulHi (umulh / mul's rdx / the wasm
    /// helper), as wide_mul_overflow uses. It was built from four 32-bit products, shifts and adds
    /// (~20 instructions where rustc emits `umulh`): every u128 product -- the std hasher's
    /// folded multiply, so every HashMap key of JIT code -- paid it (RACEPAR, city drive's
    /// LocalShadows::render: 29% of its samples in fast.rs folded_multiply).
    pub(super) fn mulhi_u64(&mut self, x: VReg, y: VReg) -> VReg {
        self.ibin(IOp::MulHi, false, x, y)
    }

    // N:rustc_mir_build/src/builder/expr/as_rvalue.rs:457-541; round-30 RIR design.
    pub(super) fn checked_wide_arith(&mut self, op: BinOp, ty: TyId, a: (VReg, VReg), b: (VReg, VReg)) -> Option<(VReg, VReg)> {
        let signed = self.wide_signed(ty);
        if self.overflow_checks && matches!(op, BinOp::Shl | BinOp::Shr) {
            self.shift_check(op, 128, (b.0, Some(b.1)));
        }
        let result = self.wide_arith(op, signed, a, b)?;
        if self.overflow_checks && matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul) {
            let overflow = if op == BinOp::Mul {
                self.wide_mul_overflow(signed, a, b, result)
            } else if signed {
                self.signed_overflow(op, a.1, b.1, result.1)
            } else if op == BinOp::Add {
                self.wide_cmp(BinOp::Lt, false, result, a)
            } else {
                self.wide_cmp(BinOp::Lt, false, a, b)
            };
            self.overflow_assert(overflow, arithmetic_overflow_message(op));
        }
        Some(result)
    }

    pub(super) fn wide_mul_overflow(&mut self, signed: bool, a: (VReg, VReg), b: (VReg, VReg), result: (VReg, VReg)) -> VReg {
        // Widen the product to four u64 limbs, then compare its upper half with
        // the result's sign extension (zero extension for unsigned multiplication).
        let p00h = self.ibin(IOp::MulHi, false, a.0, b.0);
        let p01l = self.ibin(IOp::Mul, false, a.0, b.1);
        let p01h = self.ibin(IOp::MulHi, false, a.0, b.1);
        let p10l = self.ibin(IOp::Mul, false, a.1, b.0);
        let p10h = self.ibin(IOp::MulHi, false, a.1, b.0);
        let p11l = self.ibin(IOp::Mul, false, a.1, b.1);
        let p11h = self.ibin(IOp::MulHi, false, a.1, b.1);
        let mid = self.ibin(IOp::Add, false, p00h, p01l);
        let c1 = self.icmp(Cond::Lt, false, mid, p00h);
        let mid2 = self.ibin(IOp::Add, false, mid, p10l);
        let c2 = self.icmp(Cond::Lt, false, mid2, mid);
        let zero = self.iconst(0);
        let mut high = (p11l, p11h);
        for limb in [p01h, p10h, c1, c2] {
            high = self.wide_arith(BinOp::Add, false, high, (limb, zero)).unwrap();
        }
        let expected = if signed {
            let shift = self.iconst(63);
            let sa = self.ibin(IOp::Shr, true, a.1, shift);
            let sb = self.ibin(IOp::Shr, true, b.1, shift);
            let ac = (self.ibin(IOp::And, false, a.0, sb), self.ibin(IOp::And, false, a.1, sb));
            let bc = (self.ibin(IOp::And, false, b.0, sa), self.ibin(IOp::And, false, b.1, sa));
            high = self.wide_arith(BinOp::Sub, false, high, ac).unwrap();
            high = self.wide_arith(BinOp::Sub, false, high, bc).unwrap();
            self.ibin(IOp::Shr, true, result.1, shift)
        } else { zero };
        self.wide_cmp(BinOp::Ne, false, high, (expected, expected))
    }

    /// Arithmetic / bit ops on (lo, hi) pairs.
    pub(super) fn wide_arith(&mut self, op: BinOp, signed: bool, a: (VReg, VReg), b: (VReg, VReg)) -> Option<(VReg, VReg)> {
        self.f.used_features |= IrFeature::Int128.bit();
        if matches!(op, BinOp::Div | BinOp::Rem) {
            return Some(self.wide_divrem(op == BinOp::Rem, signed, a, b));
        }
        Some(match op {
            BinOp::Add => {
                let lo = self.ibin(IOp::Add, false, a.0, b.0);
                let c = self.icmp(Cond::Lt, false, lo, a.0);
                let h = self.ibin(IOp::Add, false, a.1, b.1);
                (lo, self.ibin(IOp::Add, false, h, c))
            }
            BinOp::Sub => {
                let lo = self.ibin(IOp::Sub, false, a.0, b.0);
                let c = self.icmp(Cond::Lt, false, a.0, b.0);
                let h = self.ibin(IOp::Sub, false, a.1, b.1);
                (lo, self.ibin(IOp::Sub, false, h, c))
            }
            BinOp::Mul => {
                let lo = self.ibin(IOp::Mul, false, a.0, b.0);
                let h0 = self.mulhi_u64(a.0, b.0);
                let c1 = self.ibin(IOp::Mul, false, a.0, b.1);
                let c2 = self.ibin(IOp::Mul, false, a.1, b.0);
                let h1 = self.ibin(IOp::Add, false, h0, c1);
                (lo, self.ibin(IOp::Add, false, h1, c2))
            }
            BinOp::BitAnd => (self.ibin(IOp::And, false, a.0, b.0), self.ibin(IOp::And, false, a.1, b.1)),
            BinOp::BitOr => (self.ibin(IOp::Or, false, a.0, b.0), self.ibin(IOp::Or, false, a.1, b.1)),
            BinOp::BitXor => (self.ibin(IOp::Xor, false, a.0, b.0), self.ibin(IOp::Xor, false, a.1, b.1)),
            BinOp::Shl | BinOp::Shr => {
                // n = b.lo & 127: n >= 64, n == 0, else the two words exchange bits
                let m = self.iconst(127);
                let n = self.ibin(IOp::And, false, b.0, m);
                let lo = self.f.vreg(Cls::I);
                let hi = self.f.vreg(Cls::I);
                let k64 = self.iconst(64);
                let big = self.icmp(Cond::Ge, false, n, k64);
                let (bb, small, join) = (self.f.block(), self.f.block(), self.f.block());
                self.term(Term::Branch(big, bb, small));
                self.switch(bb);
                let n2 = self.ibin(IOp::Sub, false, n, k64);
                if op == BinOp::Shl {
                    let h = self.ibin(IOp::Shl, false, a.0, n2);
                    self.emit(Inst::Mov(hi, h));
                    self.emit(Inst::Iconst(lo, 0));
                } else {
                    let l = self.ibin(IOp::Shr, signed, a.1, n2);
                    self.emit(Inst::Mov(lo, l));
                    if signed {
                        let k63 = self.iconst(63);
                        let s = self.ibin(IOp::Shr, true, a.1, k63);
                        self.emit(Inst::Mov(hi, s));
                    } else {
                        self.emit(Inst::Iconst(hi, 0));
                    }
                }
                self.goto(join);
                self.switch(small);
                let zero = self.iconst(0);
                let is0 = self.icmp(Cond::Eq, false, n, zero);
                let (z, nz) = (self.f.block(), self.f.block());
                self.term(Term::Branch(is0, z, nz));
                self.switch(z);
                self.emit(Inst::Mov(lo, a.0));
                self.emit(Inst::Mov(hi, a.1));
                self.goto(join);
                self.switch(nz);
                let rn = self.ibin(IOp::Sub, false, k64, n);
                if op == BinOp::Shl {
                    let l = self.ibin(IOp::Shl, false, a.0, n);
                    let h0 = self.ibin(IOp::Shl, false, a.1, n);
                    let carry = self.ibin(IOp::Shr, false, a.0, rn);
                    let h = self.ibin(IOp::Or, false, h0, carry);
                    self.emit(Inst::Mov(lo, l));
                    self.emit(Inst::Mov(hi, h));
                } else {
                    let l0 = self.ibin(IOp::Shr, false, a.0, n);
                    let carry = self.ibin(IOp::Shl, false, a.1, rn);
                    let l = self.ibin(IOp::Or, false, l0, carry);
                    let h = self.ibin(IOp::Shr, signed, a.1, n);
                    self.emit(Inst::Mov(lo, l));
                    self.emit(Inst::Mov(hi, h));
                }
                self.goto(join);
                self.switch(join);
                (lo, hi)
            }
            _ => return None,
        })
    }

    /// 128-bit `/` and `%`: a zero divisor panics, and for signed MIN / -1 (rustc's
    /// "attempt to divide/calculate the remainder with overflow" checks, emitted whatever the
    /// overflow-checks setting: Reference expressions/operator-expr.md, division table note †
    /// and [expr.operator.int-overflow.div]);
    /// the quotient/remainder itself comes from a runtime helper (two u64 halves in, two out).
    pub(super) fn wide_divrem(&mut self, rem: bool, signed: bool, a: (VReg, VReg), b: (VReg, VReg)) -> (VReg, VReg) {
        let (zmsg, omsg) = if rem {
            ("attempt to calculate the remainder with a divisor of zero", "attempt to calculate the remainder with overflow")
        } else {
            ("attempt to divide by zero", "attempt to divide with overflow")
        };
        let z = self.iconst(0);
        let any = self.ibin(IOp::Or, false, b.0, b.1);
        let nz = self.f.vreg(Cls::I);
        self.emit(Inst::ICmp(Cond::Ne, false, nz, any, z));
        let ok = self.f.block();
        let bad = self.f.block();
        self.term(Term::Branch(nz, ok, bad));
        self.switch(bad);
        let site = self.u.site_sym(self.b.file, self.pos, zmsg);
        let sv = self.sym_val(site);
        let rt = self.u.rs.panic_site;
        let call = self.f.ops.call(Callee::Host(rt), [sv], []);
        self.emit(call);
        self.term(Term::Unreachable);
        self.switch(ok);
        if signed {
            // MIN = (lo 0, hi 1 << 63), -1 = (all ones, all ones)
            let m1 = self.iconst(-1);
            let hmin = self.iconst(i64::MIN);
            let c1 = self.icmp(Cond::Eq, false, b.0, m1);
            let c2 = self.icmp(Cond::Eq, false, b.1, m1);
            let c3 = self.icmp(Cond::Eq, false, a.0, z);
            let c4 = self.icmp(Cond::Eq, false, a.1, hmin);
            let x = self.ibin(IOp::And, false, c1, c2);
            let y = self.ibin(IOp::And, false, c3, c4);
            let both = self.ibin(IOp::And, false, x, y);
            let ok2 = self.f.block();
            let bad2 = self.f.block();
            self.term(Term::Branch(both, bad2, ok2));
            self.switch(bad2);
            let site = self.u.site_sym(self.b.file, self.pos, omsg);
            let sv = self.sym_val(site);
            let call = self.f.ops.call(Callee::Host(rt), [sv], []);
            self.emit(call);
            self.term(Term::Unreachable);
            self.switch(ok2);
        }
        let f: rt_fn_ty!(fn(u64, u64, u64, u64, u64) -> WideRet) = rt_divrem128;
        let mode = self.iconst((rem as i64) | ((signed as i64) << 1));
        let (lo, hi) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
        let fs = self.u.syms.intern(crate::syms::SymKind::Rt("divrem128"), f as usize as u64);
        let call = self.f.ops.call(Callee::Host(fs), [mode, a.0, a.1, b.0, b.1], [lo, hi]);
        self.emit(call);
        (lo, hi)
    }

    pub(super) fn wide_cmp(&mut self, op: BinOp, signed: bool, a: (VReg, VReg), b: (VReg, VReg)) -> VReg {
        self.f.used_features |= IrFeature::Int128.bit();
        let one = self.iconst(1);
        match op {
            BinOp::Eq | BinOp::Ne => {
                let e0 = self.icmp(Cond::Eq, false, a.0, b.0);
                let e1 = self.icmp(Cond::Eq, false, a.1, b.1);
                let e = self.ibin(IOp::And, false, e0, e1);
                if op == BinOp::Eq {
                    e
                } else {
                    self.ibin(IOp::Xor, false, e, one)
                }
            }
            _ => {
                // a < b <=> hi(a) < hi(b) || (hi equal && lo(a) <u lo(b)); others by swapping/negating
                let (x, y, neg) = match op {
                    BinOp::Lt => (a, b, false),
                    BinOp::Gt => (b, a, false),
                    BinOp::Ge => (a, b, true),
                    _ => (b, a, true), // Le = !(b < a)
                };
                let hlt = self.icmp(Cond::Lt, signed, x.1, y.1);
                let heq = self.icmp(Cond::Eq, false, x.1, y.1);
                let llt = self.icmp(Cond::Lt, false, x.0, y.0);
                let t0 = self.ibin(IOp::And, false, heq, llt);
                let lt = self.ibin(IOp::Or, false, hlt, t0);
                if neg {
                    self.ibin(IOp::Xor, false, lt, one)
                } else {
                    lt
                }
            }
        }
    }

    /// Expressions with a 128-bit operand or result.
    pub(super) fn lower_wide(&mut self, e: ExprId, t: TyId) -> Val {
        self.f.used_features |= IrFeature::Int128.bit();
        let ast = self.ast();
        let ex = ast.expr(e);
        match &ex.kind() {
            ExprKind::Binary(op, a, b) if matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) => {
                let at = self.body_ty(*a);
                // `&a < &b`: the referenced integers' sign (the loads go through the references)
                let pt = self.prim_peeled(at);
                let signed = self.wide_signed(pt) || (!self.is_wide(pt) && self.int_ty(pt).signed);
                let av = self.lower_expr(*a);
                let x = self.wide_parts(av, at);
                let bt = self.body_ty(*b);
                let bv = self.lower_expr(*b);
                let y = self.wide_parts(bv, bt);
                Val::L(SmallVRegs::single(self.wide_cmp(*op, signed, x, y)))
            }
            ExprKind::Binary(op, a, b) => {
                let (at, bt) = (self.body_ty(*a), self.body_ty(*b));
                let (lt, rt) = (self.prim_peeled(at), self.prim_peeled(bt));
                if !self.scalar_operands(*op, t, lt, rt, *a, true) {
                    return self.dummy_val(t);
                }
                let av = self.lower_expr(*a);
                let x = self.wide_parts(av, at);
                let bv = self.lower_expr(*b);
                let y = self.wide_parts(bv, bt);
                if !self.is_wide(t) && matches!(op, BinOp::Shl | BinOp::Shr) {
                    if self.overflow_checks { self.shift_check(*op, self.int_ty(t).bits as u32, (y.0, Some(y.1))); }
                    return Val::L(SmallVRegs::single(self.arith(*op, t, x.0, y.0, bt)));
                }
                // A factor whose value fits one 64-bit word (`a as i128` of a 64-bit or narrower integer,
                // a literal): `a as i128 * b as i128` never overflows, so it is one widening multiply
                // (imul / smulh; mul / umulh) and no check -- rustc's, where a general 128-bit product
                // and its overflow check take eleven 64-bit multiplies (exact geometry predicates: a large app's
                // slicer cross and dot products, 18% of its segment splitting under the JIT); a full
                // 128-bit value by one word (`d as i128 * num`, `2 * n`) is four multiplies and the
                // check of its third word (rustc's inline smulo of a sign-extended factor)
                if *op == BinOp::Mul && self.is_wide(t) {
                    let signed = self.wide_signed(t);
                    let (wa, wb) = (self.fits_word(*a, signed), self.fits_word(*b, signed));
                    if wa && wb {
                        let lo = self.ibin(IOp::Mul, false, x.0, y.0);
                        let hi = self.ibin(IOp::MulHi, signed, x.0, y.0);
                        return Val::L(SmallVRegs::pair(lo, hi));
                    }
                    if self.overflow_checks && (wa || wb) {
                        let (full, word) = if wb { (x, y.0) } else { (y, x.0) };
                        let (lo, hi) = self.checked_mul_by_word(signed, full, word);
                        return Val::L(SmallVRegs::pair(lo, hi));
                    }
                }
                match self.checked_wide_arith(*op, t, x, y) {
                    Some((lo, hi)) => Val::L(SmallVRegs::pair(lo, hi)),
                    None => {
                        self.err(ex.lo, "128-bit division/remainder is not supported yet -- divide u64 halves".to_string());
                        self.dummy_val(t)
                    }
                }
            }
            ExprKind::AssignOp(op, a, b) => {
                // the value first, then the place (built-in compound assignment)
                let bt = self.body_ty(*b);
                let bv = self.lower_expr(*b);
                let y = self.wide_parts(bv, bt);
                self.want_mut = true;
                let (pl, pt) = self.lower_place(*a);
                self.want_mut = false;
                let cur = self.read_place(&pl, pt);
                if !self.scalar_operands(*op, pt, pt, self.prim_peeled(bt), *a, true) {
                    return self.unit();
                }
                let x = self.wide_parts(cur, pt);
                if !self.is_wide(pt) && matches!(op, BinOp::Shl | BinOp::Shr) {
                    if self.overflow_checks { self.shift_check(*op, self.int_ty(pt).bits as u32, (y.0, Some(y.1))); }
                    let value = self.arith(*op, pt, x.0, y.0, bt);
                    self.write_place(&pl, pt, Val::L(SmallVRegs::single(value)));
                    return self.unit();
                }
                match self.checked_wide_arith(*op, pt, x, y) {
                    Some((lo, hi)) => self.write_place(&pl, pt, Val::L(SmallVRegs::pair(lo, hi))),
                    None => self.err(ex.lo, "128-bit division/remainder is not supported yet -- divide u64 halves".to_string()),
                }
                self.unit()
            }
            ExprKind::Unary(UnOp::Neg, x) => {
                let xt = self.body_ty(*x);
                let v = self.lower_expr(*x);
                let p = self.wide_parts(v, xt);
                let z = (self.iconst(0), self.iconst(0));
                if self.overflow_checks && self.wide_signed(t) && !self.negated_literal(*x) {
                    let min = (self.iconst(0), self.iconst(i64::MIN));
                    let overflow = self.wide_cmp(BinOp::Eq, false, p, min);
                    self.overflow_assert(overflow, "attempt to negate with overflow");
                }
                let (lo, hi) = self.wide_arith(BinOp::Sub, true, z, p).unwrap();
                Val::L(SmallVRegs::pair(lo, hi))
            }
            ExprKind::Unary(UnOp::Not, x) => {
                let xt = self.body_ty(*x);
                let v = self.lower_expr(*x);
                let p = self.wide_parts(v, xt);
                let m = self.iconst(-1);
                Val::L(SmallVRegs::pair(self.ibin(IOp::Xor, false, p.0, m), self.ibin(IOp::Xor, false, p.1, m)))
            }
            ExprKind::Cast(x, _) => {
                if let Some(discr) = self.variant_path_discr(*x).filter(|_| self.is_wide(t)) {
                    return self.variant_discr_cast(discr, t);
                }
                let xt = self.body_ty(*x);
                let v = self.lower_expr(*x);
                if matches!(self.kind(xt), TyKind::Adt(..)) { return self.cast(v, xt, t); }
                match (self.is_wide(xt), self.kind(t)) {
                    (true, TyKind::Int(_)) if !self.is_wide(t) => {
                        let p = self.wide_parts(v, xt);
                        let it = self.int_ty(t);
                        let d = self.f.vreg(Cls::I);
                        self.emit(Inst::Conv(Conv::IntToInt(it), d, p.0));
                        Val::L(SmallVRegs::single(d))
                    }
                    (true, TyKind::Float(_)) => {
                        // Convert the complete integer with one rounding step. Converting
                        // signed halves separately cancels small negatives to zero (or a
                        // multiple of 2048); it also double-rounds large values and f32.
                        let p = self.wide_parts(v, xt);
                        let f64_ = self.is_f64(t);
                        let mode = self.iconst(self.wide_signed(xt) as i64);
                        let name = if f64_ { "wide_f64" } else { "wide_f32" };
                        let addr = wide_float_addrs()[f64_ as usize];
                        let fs = self.u.syms.intern(crate::syms::SymKind::Rt(name), addr);
                        let d = self.f.vreg(if f64_ { Cls::F64 } else { Cls::F32 });
                        let call = self.f.ops.call(Callee::Host(fs), [mode, p.0, p.1], [d]);
                        self.emit(call);
                        Val::L(SmallVRegs::single(d))
                    }
                    (_, TyKind::Int(_)) if self.is_wide(t) && matches!(self.kind_ref(xt), TyKind::Int(_) | TyKind::Bool | TyKind::Char) => {
                        let (lo, hi) = self.wide_parts(v, xt);
                        Val::L(SmallVRegs::pair(lo, hi))
                    }
                    (true, TyKind::Int(_)) => v,
                    (false, TyKind::Int(_)) if matches!(self.kind_ref(xt), TyKind::Float(_)) => {
                        // float -> i128/u128, saturating with NaN -> 0 (Reference
                        // expressions/operator-expr.md numeric cast): split at 2^64 as
                        // hi = trunc(x / 2^64), lo = x - hi * 2^64 (borrowing one from hi when
                        // that is negative), each converted with the saturating 64-bit conversion
                        let signed = self.wide_signed(t);
                        let x = match self.kind(xt) {
                            TyKind::Float(Prim::F32) => {
                                let r = self.to_leaves(v, xt);
                                let d = self.f.vreg(Cls::F64);
                                self.emit(Inst::Conv(Conv::F32ToF64, d, r[0]));
                                d
                            }
                            _ => self.to_leaves(v, xt)[0],
                        };
                        let fk = |s: &mut Self, bits: f64| {
                            let k = s.f.vreg(Cls::F64);
                            s.emit(Inst::Fconst(k, bits.to_bits(), true));
                            k
                        };
                        // magnitude |x| (NaN stays NaN -> 0), clamped to what the type holds
                        // (2^128 - 1 / 2^127 - 1 / 2^127 for negatives), split exactly at 2^64:
                        // hi = trunc(m / 2^64) and lo = m - hi * 2^64 are exact in f64 for any m
                        let inv = fk(self, 1.0 / 18446744073709551616.0);
                        let two64 = fk(self, 18446744073709551616.0);
                        let ax = self.f.vreg(Cls::F64);
                        self.emit(Inst::FUnary(FUn::Abs, true, ax, x));
                        let neg = if signed {
                            let z = fk(self, 0.0);
                            let n = self.f.vreg(Cls::I);
                            self.emit(Inst::FCmp(Cond::Lt, true, n, x, z));
                            Some(n)
                        } else {
                            None
                        };
                        let m = match neg {
                            // unsigned: negatives saturate to 0
                            None => {
                                let z = fk(self, 0.0);
                                let c = self.f.vreg(Cls::F64);
                                self.emit(Inst::FBin(FOp::Max, true, c, x, z));
                                c
                            }
                            // signed: |x| up to 2^127 (the conversion below saturates hi at
                            // i64::MAX for positives; 2^127 negated is i128::MIN)
                            Some(_) => {
                                let lim = fk(self, 170141183460469231731687303715884105728.0);
                                let c = self.f.vreg(Cls::F64);
                                self.emit(Inst::FBin(FOp::Min, true, c, ax, lim));
                                c
                            }
                        };
                        let hf = self.f.vreg(Cls::F64);
                        self.emit(Inst::FBin(FOp::Mul, true, hf, m, inv));
                        let hi0 = self.f.vreg(Cls::I);
                        self.emit(Inst::Conv(Conv::FToInt(true, IntTy { bits: 64, signed: false }), hi0, hf));
                        let hif = self.f.vreg(Cls::F64);
                        self.emit(Inst::Conv(Conv::IntToF(IntTy { bits: 64, signed: false }, true), hif, hi0));
                        let mm = self.f.vreg(Cls::F64);
                        self.emit(Inst::FBin(FOp::Mul, true, mm, hif, two64));
                        let r = self.f.vreg(Cls::F64);
                        self.emit(Inst::FBin(FOp::Sub, true, r, m, mm));
                        let lo0 = self.f.vreg(Cls::I);
                        self.emit(Inst::Conv(Conv::FToInt(true, IntTy { bits: 64, signed: false }), lo0, r));
                        let (lo, hi) = match neg {
                            None => {
                                // At 2^128 the saturated high limb converts back to
                                // 2^64, so the subtraction above gives zero, not the
                                // required all-ones low limb. Saturate both limbs
                                // explicitly; this also handles positive infinity.
                                let limit = fk(self, 340282366920938463463374607431768211456.0);
                                let big = self.f.vreg(Cls::I);
                                self.emit(Inst::FCmp(Cond::Ge, true, big, x, limit));
                                let zero = self.iconst(0);
                                let mask = self.ibin(IOp::Sub, false, zero, big);
                                (self.ibin(IOp::Or, false, lo0, mask), self.ibin(IOp::Or, false, hi0, mask))
                            }
                            Some(n) => {
                                // positives above i128::MAX saturate: hi >= 2^63 -> MAX
                                let big = self.f.vreg(Cls::I);
                                let k63 = self.iconst(i64::MAX);
                                self.emit(Inst::ICmp(Cond::Gt, false, big, hi0, k63));
                                let posbig = {
                                    let one = self.iconst(1);
                                    let notneg = self.ibin(IOp::Xor, false, n, one);
                                    self.ibin(IOp::And, false, big, notneg)
                                };
                                // m = -(posbig) (all ones when saturating): hi = hi ^ (m & (hi ^ MAX)), lo |= m
                                let zero = self.iconst(0);
                                let msk = self.ibin(IOp::Sub, false, zero, posbig);
                                let hx = self.ibin(IOp::Xor, false, hi0, k63);
                                let hm = self.ibin(IOp::And, false, msk, hx);
                                let hi1 = self.ibin(IOp::Xor, false, hi0, hm);
                                let lo1 = self.ibin(IOp::Or, false, lo0, msk);
                                // negate when x < 0: (lo, hi) ^ s - s with s = -neg
                                let sgn = self.ibin(IOp::Sub, false, zero, n);
                                let lx = self.ibin(IOp::Xor, false, lo1, sgn);
                                let hx2 = self.ibin(IOp::Xor, false, hi1, sgn);
                                let (l2, h2) = self.wide_arith(BinOp::Sub, true, (lx, hx2), (sgn, sgn)).unwrap();
                                // NaN -> 0 (Min(NaN, lim) gave lim)
                                let ok = self.f.vreg(Cls::I);
                                self.emit(Inst::FCmp(Cond::Eq, true, ok, x, x));
                                let keep = self.ibin(IOp::Sub, false, zero, ok);
                                (self.ibin(IOp::And, false, l2, keep), self.ibin(IOp::And, false, h2, keep))
                            }
                        };
                        Val::L(SmallVRegs::pair(lo, hi))
                    }
                    _ => {
                        self.err(ex.lo, "this 128-bit conversion is not supported yet".to_string());
                        self.dummy_val(t)
                    }
                }
            }
            _ => {
                self.err(ex.lo, "this 128-bit operation is not supported yet".to_string());
                self.dummy_val(t)
            }
        }
    }

    /// Leaves of a primitive operand, loading through references to primitives
    /// (`&x + y`, `*a ^ &b`): returns the leaves and the primitive type.
    pub(super) fn prim_leaves(&mut self, v: Val, t: TyId) -> (SmallVRegs, TyId) {
        let mut r = self.to_leaves(v, t);
        let mut t = t;
        while let TyKind::Ref(_, inner, _) = self.kind(t) {
            if !matches!(self.kind_ref(inner), TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Ref(..) | TyKind::FnPtr(..)) {
                break;
            }
            let v = self.load_val(r[0], 0, inner);
            r = self.to_leaves(v, inner);
            t = inner;
        }
        (r, t)
    }

    /// `t` with its references to primitives peeled: prim_leaves' type, without the loads.
    pub(super) fn prim_peeled(&self, mut t: TyId) -> TyId {
        while let TyKind::Ref(_, inner, _) = self.kind(t) {
            if !matches!(self.kind_ref(inner), TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Ref(..) | TyKind::FnPtr(..)) {
                break;
            }
            t = inner;
        }
        t
    }

    /// Built-in arithmetic takes primitive scalars of the operator's type `t` (a shift's amount:
    /// any integer). Anything else reaching IBin/FBin is a typeck gap that computes on an
    /// address or a mismatched value (`256u32 >> &big` once shifted by the reference's address):
    /// an internal error at the expression, never a silent result. `two_words`: the caller is
    /// lower_wide; a one-word caller given a 128-bit operand would compute its low half alone
    /// (`&a + &b` on i128 once left the high half of the result unwritten).
    pub(super) fn scalar_operands(&mut self, op: BinOp, t: TyId, lt: TyId, rt: TyId, at: ExprId, two_words: bool) -> bool {
        let (kt, kl, kr) = (self.kind(t), self.kind(lt), self.kind(rt));
        let scalar = matches!(kt, TyKind::Int(_) | TyKind::Float(_)) || (matches!(kt, TyKind::Bool) && matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor));
        let shift = matches!(op, BinOp::Shl | BinOp::Shr);
        let words = two_words || !(self.is_wide(t) || self.is_wide(lt) || self.is_wide(rt));
        if scalar && words && kl == kt && if shift { matches!(kt, TyKind::Int(_)) && matches!(kr, TyKind::Int(_)) } else { kr == kt } {
            return true;
        }
        let s = |l: &Self, x| crate::typeck::ty_to_string(false, &l.u.prog, &l.u.tcx, x);
        let (x, y, z) = (s(self, lt), s(self, rt), s(self, t));
        let lo = self.ast().expr(at).lo;
        let why = if words { "an operand is not a primitive of the operator's type, a type check gap" } else { "a 128-bit operation on the one-word path, a lowering gap" };
        self.err(lo, format!("internal: built-in `{:?}` on `{}` and `{}` (operator type `{}`): {} -- Relax bug, report it", op, x, y, z, why));
        false
    }

    /// Arithmetic on primitive operands of type `t` (rhs type `bt` matters for shifts).
    pub(super) fn arith(&mut self, op: BinOp, t: TyId, a: VReg, b: VReg, bt: TyId) -> VReg {
        match self.kind(t) {
            TyKind::Float(_) => {
                let f64_ = self.is_f64(t);
                let d = self.f.vreg(if f64_ { Cls::F64 } else { Cls::F32 });
                let fop = match op {
                    BinOp::Add => FOp::Add,
                    BinOp::Sub => FOp::Sub,
                    BinOp::Mul => FOp::Mul,
                    BinOp::Div => FOp::Div,
                    BinOp::Rem => {
                        // a - trunc(a / b) * b is not exact; call the host fmod
                        let rt = if f64_ { self.u.rs.fmod } else { self.u.rs.fmodf };
                        let call = self.f.ops.call(Callee::Host(rt), [a, b], [d]);
                        self.emit(call);
                        return d;
                    }
                    _ => FOp::Add,
                };
                self.emit(Inst::FBin(fop, f64_, d, a, b));
                d
            }
            _ => {
                let it = self.int_ty(t);
                let d = self.f.vreg(Cls::I);
                let iop = match op {
                    BinOp::Add => IOp::Add,
                    BinOp::Sub => IOp::Sub,
                    BinOp::Mul => IOp::Mul,
                    BinOp::Div => IOp::Div,
                    BinOp::Rem => IOp::Rem,
                    BinOp::BitAnd => IOp::And,
                    BinOp::BitOr => IOp::Or,
                    BinOp::BitXor => IOp::Xor,
                    BinOp::Shl => IOp::Shl,
                    BinOp::Shr => IOp::Shr,
                    _ => IOp::Add,
                };
                if iop == IOp::Div || iop == IOp::Rem {
                    self.div_check(b, it, a, op == BinOp::Rem);
                }
                let b = if iop == IOp::Shl || iop == IOp::Shr {
                    if self.overflow_checks { self.shift_check(op, it.bits as u32, (b, None)); }
                    let _ = bt;
                    let m = self.iconst(it.bits as i64 - 1);
                    let mb = self.f.vreg(Cls::I);
                    self.emit(Inst::IBin(IOp::And, U64, mb, b, m));
                    mb
                } else {
                    b
                };
                self.emit(Inst::IBin(iop, it, d, a, b));
                if self.overflow_checks && matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul) {
                    let overflow = self.bin_overflow(op, it, a, b, d);
                    self.overflow_assert(overflow, arithmetic_overflow_message(op));
                }
                d
            }
        }
    }

    // N:rustc_mir_build/src/builder/expr/as_rvalue.rs:103-123,457-541.
    // Round-30 design: checked arithmetic's flag is computed with existing RIR ops.
    // N:rustc_mir_build/src/thir/cx/expr.rs:676-683 lowers -literal as a literal.
    /// Does the value of the 128-bit operand `expr` fit one 64-bit word -- signed (i64) for a
    /// signed type, unsigned (u64) for an unsigned one -- whatever it is at run time? Then its
    /// high word is its low word's sign (zero). `x as T` of a narrower integer (a signed one into
    /// a signed type, or one of fewer than 64 bits; an unsigned one into an unsigned type), an
    /// integer literal in range, a negated literal in a signed type; parenthesized or not.
    pub(super) fn fits_word(&self, mut expr: ExprId, signed: bool) -> bool {
        let mut negated = false;
        loop {
            let ex = self.ast().expr(expr);
            match ex.kind() {
                ExprKind::Paren(inner) => expr = inner,
                ExprKind::Unary(UnOp::Neg, inner) if signed && !negated => {
                    negated = true;
                    expr = inner;
                }
                ExprKind::Cast(inner, _) if !negated => {
                    let xt = self.body_ty(inner);
                    if !matches!(self.kind_ref(xt), TyKind::Int(_)) || self.is_wide(xt) {
                        return false;
                    }
                    let it = self.int_ty(xt);
                    return if signed { it.signed || it.bits < 64 } else { !it.signed };
                }
                ExprKind::Lit(LitKind::Int) => {
                    let Some(v) = crate::const_fold::parse_int_lit(&self.src_text(ex.lo, self.ast().expr_hi(expr))) else { return false };
                    return if negated { v <= 1u128 << 63 } else if signed { v <= i64::MAX as u128 } else { v <= u64::MAX as u128 };
                }
                _ => return false,
            }
        }
    }

    /// `full * word` under overflow checks, `word` a 64-bit value (its high word its sign, or zero
    /// for unsigned): full = x1 * 2^64 + x0, so the product is x0 * word (x0 unsigned) plus
    /// x1 * word shifted up a word. Its three words: the 128-bit result and a third, which must
    /// be the result's sign (zero) for the product to fit.
    pub(super) fn checked_mul_by_word(&mut self, signed: bool, full: (VReg, VReg), word: VReg) -> (VReg, VReg) {
        let lo = self.ibin(IOp::Mul, false, full.0, word);
        let mut hi0 = self.ibin(IOp::MulHi, false, full.0, word);
        if signed {
            // the unsigned high product counts a negative word as word + 2^64: take x0 back off
            let k63 = self.iconst(63);
            let mask = self.ibin(IOp::Shr, true, word, k63);
            let over = self.ibin(IOp::And, false, full.0, mask);
            hi0 = self.ibin(IOp::Sub, false, hi0, over);
        }
        let lo1 = self.ibin(IOp::Mul, false, full.1, word);
        let hi1 = self.ibin(IOp::MulHi, signed, full.1, word);
        let hi = self.ibin(IOp::Add, false, hi0, lo1);
        let carry = self.icmp(Cond::Lt, false, hi, hi0);
        let mut third = self.ibin(IOp::Add, false, hi1, carry);
        let expected = if signed {
            let k63 = self.iconst(63);
            let sign0 = self.ibin(IOp::Shr, true, hi0, k63);
            third = self.ibin(IOp::Add, false, third, sign0);
            self.ibin(IOp::Shr, true, hi, k63)
        } else {
            self.iconst(0)
        };
        let overflow = self.icmp(Cond::Ne, false, third, expected);
        self.overflow_assert(overflow, arithmetic_overflow_message(BinOp::Mul));
        (lo, hi)
    }

    pub(super) fn negated_literal(&self, mut expr: ExprId) -> bool {
        loop {
            match self.ast().expr(expr).kind() {
                ExprKind::Paren(inner) => expr = inner,
                ExprKind::Lit(LitKind::Int) => return true,
                _ => return false,
            }
        }
    }

    pub(super) fn overflow_assert(&mut self, overflow: VReg, message: &str) {
        let bad = self.f.block();
        let ok = self.f.block();
        self.term(Term::Branch(overflow, bad, ok));
        self.switch(bad);
        self.panic_here(message);
        self.switch(ok);
    }

    /// Overflow of a word-sized, already truncated arithmetic result.
    pub(super) fn bin_overflow(&mut self, op: BinOp, it: IntTy, a: VReg, b: VReg, d: VReg) -> VReg {
        if op == BinOp::Mul {
            if it.bits < 64 {
                let full = self.ibin(IOp::Mul, it.signed, a, b);
                self.icmp(Cond::Ne, false, full, d)
            } else {
                let high = self.ibin(IOp::MulHi, it.signed, a, b);
                let expected = if it.signed {
                    let shift = self.iconst(63);
                    self.ibin(IOp::Shr, true, d, shift)
                } else { self.iconst(0) };
                self.icmp(Cond::Ne, false, high, expected)
            }
        } else if it.signed {
            self.signed_overflow(op, a, b, d)
        } else if op == BinOp::Add {
            self.icmp(Cond::Lt, false, d, a)
        } else {
            self.icmp(Cond::Lt, false, a, b)
        }
    }

    pub(super) fn signed_overflow(&mut self, op: BinOp, a: VReg, b: VReg, result: VReg) -> VReg {
        let lhs = self.ibin(IOp::Xor, false, a, result);
        let rhs = self.ibin(IOp::Xor, false, if op == BinOp::Add { b } else { a },
            if op == BinOp::Add { result } else { b });
        let signs = self.ibin(IOp::And, false, lhs, rhs);
        let zero = self.iconst(0);
        self.icmp(Cond::Lt, true, signs, zero)
    }

    pub(super) fn shift_check(&mut self, op: BinOp, bits: u32, rhs: (VReg, Option<VReg>)) {
        let width = self.iconst(bits as i64);
        let mut overflow = self.icmp(Cond::Ge, false, rhs.0, width);
        if let Some(high) = rhs.1 {
            let zero = self.iconst(0);
            let high = self.icmp(Cond::Ne, false, high, zero);
            overflow = self.ibin(IOp::Or, false, overflow, high);
        }
        self.overflow_assert(overflow, arithmetic_overflow_message(op));
    }

    pub(super) fn div_check(&mut self, b: VReg, it: IntTy, a: VReg, rem: bool) {
        let z = self.iconst(0);
        let c = self.f.vreg(Cls::I);
        self.emit(Inst::ICmp(Cond::Ne, false, c, b, z));
        let ok = self.f.block();
        let bad = self.f.block();
        self.term(Term::Branch(c, ok, bad));
        self.switch(bad);
        let site = self.u.site_sym(self.b.file, self.pos, if rem { "attempt to calculate the remainder with a divisor of zero" } else { "attempt to divide by zero" });
        let s = self.sym_val(site);
        let rt = self.u.rs.panic_site;
        let call = self.f.ops.call(Callee::Host(rt), [s], []);
        self.emit(call);
        self.term(Term::Unreachable);
        self.switch(ok);
        if it.signed {
            // MIN / -1 overflows
            let m1 = self.iconst(-1);
            let min = self.iconst(extend_const(1i64 << (it.bits as u32 - 1).min(63), it));
            let c1 = self.f.vreg(Cls::I);
            self.emit(Inst::ICmp(Cond::Eq, true, c1, b, m1));
            let c2 = self.f.vreg(Cls::I);
            self.emit(Inst::ICmp(Cond::Eq, true, c2, a, min));
            let both = self.f.vreg(Cls::I);
            self.emit(Inst::IBin(IOp::And, U64, both, c1, c2));
            let ok2 = self.f.block();
            let bad2 = self.f.block();
            self.term(Term::Branch(both, bad2, ok2));
            self.switch(bad2);
            let site = self.u.site_sym(self.b.file, self.pos, if rem { "attempt to calculate the remainder with overflow" } else { "attempt to divide with overflow" });
            let s = self.sym_val(site);
            let rt = self.u.rs.panic_site;
            let call = self.f.ops.call(Callee::Host(rt), [s], []);
            self.emit(call);
            self.term(Term::Unreachable);
            self.switch(ok2);
        }
    }

    /// An enum one of whose explicit discriminants has no value (its evaluation failed, or met a
    /// cycle) has no code: its layout and tags would hold a stand-in, a value rustc never builds a
    /// program with. The body that needs the enum's layout fails as a use of that constant does.
    pub(super) fn check_explicit_discriminants(&mut self, t: TyId) {
        let u = self.u;
        let TyKind::Adt(ad, _, _) = *u.tcx.tys.kind(t) else { return };
        let Some(adt) = u.tcx.adts.get(&ad) else { return };
        if !adt.is_enum {
            return;
        }
        for v in &adt.variants {
            if let crate::tcx::VariantDiscr::Explicit(c) = v.discr {
                if adt.eval_explicit_discr(&u.tcx, &u.prog, c).is_err() {
                    let e = self.const_use_error(c, &[]);
                    self.err(self.pos, e);
                    return;
                }
            }
        }
    }

    /// `variant_cast_discr` of a cast's operand that is a path (in parentheses or not).
    pub(super) fn variant_path_discr(&self, x: ExprId) -> Option<(Option<DefId>, u32, TyId)> {
        let x = strip_paren(self.ast(), x);
        if !matches!(self.ast().expr(x).kind(), ExprKind::Path(..)) {
            return None;
        }
        let Some(&Res::Def(d)) = self.b.res.get(&x.0) else { return None };
        variant_cast_discr(self.u, d, self.body_ty(x))
    }

    /// `variant_path_discr`'s discriminant cast to the integer type `t`. The explicit
    /// discriminant is read as any constant is (rustc: an unevaluated constant operand of its
    /// anonymous constant): one that fails, or needs the constant being evaluated, is that
    /// constant's own error, never a stand-in value.
    pub(super) fn variant_discr_cast(&mut self, (explicit, offset, rt): (Option<DefId>, u32, TyId), t: TyId) -> Val {
        let (lo, hi) = match explicit {
            Some(d) => {
                let v = self.const_val(d, Vec::new(), rt);
                let base = self.wide_parts(v, rt);
                if offset == 0 {
                    base
                } else {
                    let off = (self.iconst(offset as i64), self.iconst(0));
                    self.wide_arith(BinOp::Add, false, base, off).unwrap()
                }
            }
            None => (self.iconst(offset as i64), self.iconst(0)),
        };
        if self.is_wide(t) {
            return Val::L(SmallVRegs::pair(lo, hi));
        }
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Conv(Conv::IntToInt(self.int_ty(t)), r, lo));
        Val::L(SmallVRegs::single(r))
    }

    pub(super) fn cast(&mut self, v: Val, from: TyId, to: TyId) -> Val {
        let fk = self.kind(from);
        let tk = self.kind(to);
        // `f as fn(..)` / `f as usize` / `f as *mut ()` of a fn item, `|..| .. as fn(..)` of a
        // non-capturing closure (both zero-sized): the function's address
        let reify = match &fk {
            TyKind::FnDef(d, args, _) if matches!(tk, TyKind::FnPtr(..) | TyKind::Int(_) | TyKind::Ptr(..)) => Some(Ok((*d, args.clone()))),
            TyKind::Closure(..) if matches!(tk, TyKind::FnPtr(..)) => {
                let instance = Instance::resolve_closure(&self.u.tcx, &self.u.prog, from, relax_types::upvar::ClosureKind::FnOnce);
                Some(Err(self.u.instance_fn_id_for(instance, from)))
            },
            _ => None,
        };
        if let Some(fa) = reify {
            let r = match fa {
                Ok((d, args)) => self.fn_item_addr(d, self.u.tcx.tys.list(args).to_vec()),
                Err(id) => {
                    let r = self.f.vreg(Cls::I);
                    self.emit(Inst::FnAddr(r, id));
                    r
                }
            };
            if let TyKind::Int(_) = tk {
                let it = self.int_ty(to);
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::Conv(Conv::IntToInt(it), d, r));
                return Val::L(SmallVRegs::single(d));
            }
            return Val::L(SmallVRegs::single(r));
        }
        if let TyKind::Adt(d, _, _) = fk {
            if self.u.tcx.adts.get(&d).is_some_and(|a| a.is_enum) {
                let place = self.val_to_place(v);
                let addr = self.place_addr(&place, from);
                let Some(mut words) = self.load_disc(addr, 0, from, true) else { return self.unit(); };
                let repr = self.u.tcx.adts[&d].repr_int.unwrap_or(Prim::Isize);
                let signed = self.u.tcx.tys.int_info(repr).1;
                if self.is_wide(to) {
                    if words.len() == 1 {
                        let hi = if signed { { let shift = self.iconst(63); self.ibin(IOp::Shr, true, words[0], shift) } } else { self.iconst(0) };
                        words.push(hi);
                    }
                    return Val::L(words);
                }
                let result = self.f.vreg(Cls::I);
                self.emit(Inst::Conv(Conv::IntToInt(self.int_ty(to)), result, words[0]));
                return Val::L(SmallVRegs::single(result));
            }
        }
        let v = self.to_leaves(v, from);
        if v.is_empty() {
            return Val::L(v);
        }
        let x = v[0];
        match (&fk, &tk) {
            (TyKind::Float(_), TyKind::Float(_)) => {
                let ff = self.is_f64(from);
                let tf = self.is_f64(to);
                if ff == tf {
                    return Val::L(SmallVRegs::single(x));
                }
                let d = self.f.vreg(if tf { Cls::F64 } else { Cls::F32 });
                self.emit(Inst::Conv(if tf { Conv::F32ToF64 } else { Conv::F64ToF32 }, d, x));
                Val::L(SmallVRegs::single(d))
            }
            (TyKind::Float(_), TyKind::Int(_)) => {
                let ff = self.is_f64(from);
                let it = self.int_ty(to);
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::Conv(Conv::FToInt(ff, it), d, x));
                Val::L(SmallVRegs::single(d))
            }
            (TyKind::Int(_), TyKind::Float(_)) | (TyKind::Bool, TyKind::Float(_)) => {
                let it = self.int_ty(from);
                let tf = self.is_f64(to);
                let d = self.f.vreg(if tf { Cls::F64 } else { Cls::F32 });
                self.emit(Inst::Conv(Conv::IntToF(it, tf), d, x));
                Val::L(SmallVRegs::single(d))
            }
            (_, TyKind::Int(_)) | (_, TyKind::Char) => {
                // int/bool/char/pointer -> int: re-extend to the target type
                let it = self.int_ty(to);
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::Conv(Conv::IntToInt(it), d, x));
                Val::L(SmallVRegs::single(d))
            }
            (TyKind::Ref(..), TyKind::Ptr(..)) | (TyKind::Ptr(..), TyKind::Ptr(..)) => {
                // fat -> thin keeps the data pointer
                let n = self.layout(to).leaves.as_ref().map_or(1, |l| l.len());
                let mut v = v;
                v.truncate(n);
                Val::L(v)
            }
            (TyKind::Int(_), TyKind::Ptr(..)) if crate::web::BASE != 0 && self.int_ty(from).bits == 32 && self.u.prog.session.options.check_target == crate::options::CheckTarget::Web(crate::options::PtrWidth::W64) => {
                // the wasm64 web target: a 32-bit integer cast to a pointer is a wasm address, the
                // offset into the linear memory's 4 GB window (web.rs); on wasm32 a pointer is that
                // offset already
                let x = if self.int_ty(from).signed {
                    let z = self.f.vreg(Cls::I);
                    self.emit(Inst::IBinI(IOp::And, U64, z, x, 0xffff_ffff));
                    z
                } else { x };
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::IBinI(IOp::Or, U64, d, x, crate::web::BASE as i64));
                Val::L(SmallVRegs::single(d))
            }
            (TyKind::Int(_), TyKind::Ptr(..)) if self.pb() == 4 && self.int_ty(from).bits > 32 => {
                // wasm32: an address is 32 bits; a wider integer truncates (as rustc's inttoptr)
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::Conv(Conv::IntToInt(relax_backend::rir::U32), d, x));
                Val::L(SmallVRegs::single(d))
            }
            (TyKind::FnPtr(..), _) | (TyKind::Int(_), TyKind::Ptr(..)) => Val::L(v),
            _ => Val::L(v),
        }
    }
}

// N:rustc_middle/src/mir/terminator.rs: AssertKind::description.
pub(super) fn arithmetic_overflow_message(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "attempt to add with overflow",
        BinOp::Sub => "attempt to subtract with overflow",
        BinOp::Mul => "attempt to multiply with overflow",
        BinOp::Shl => "attempt to shift left with overflow",
        BinOp::Shr => "attempt to shift right with overflow",
        _ => unreachable!(),
    }
}
