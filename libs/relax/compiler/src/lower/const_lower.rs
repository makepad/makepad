//! Constants: promotion, constant bytes, literals and statics.

use super::*;

impl<'a> Lcx<'a> {
    // ------------------------------------------------------------ expressions

    /// Const operands are qualified by their value, not every possible value of their
    /// type: `None::<Mutex<Box<_>>>` contains neither a destructor nor an UnsafeCell.
    pub(super) fn const_promotable(&self, e: ExprId) -> bool {
        use relax_types::mir::transform::qualifs::ConstQualifsProvider;
        let e = strip_paren(self.ast(), e);
        let Some(Res::Def(d)) = self.b.res.get(&e.0).copied() else { return false; };
        if !matches!(self.u.prog.def(d).kind, DefKind::Const | DefKind::AssocConst) { return false; }
        let provider = relax_types::mir::build::driver::BuildProvider { prog: &self.u.prog, tcx: &self.u.tcx, memo: Default::default() };
        provider.mir_const_qualif(d).is_ok_and(|q| !q.tainted_by_errors && !q.needs_drop && !q.has_mut_interior)
    }

    /// Is an aggregate of the ADT type `t` qualified only by its operands (rustc Qualif::
    /// is_structural_in_adt_value: no `Drop` impl of its own, not `UnsafeCell`; a union is
    /// judged by its type)?
    pub(super) fn adt_value_structural(&self, t: TyId) -> bool {
        match self.kind(t) {
            TyKind::Adt(d, ..) => self.u.tcx.adt_destructor(d).is_none() && self.u.tcx.adts.get(&d).is_some_and(|a| !a.is_union() && !a.is_unsafe_cell()),
            _ => false,
        }
    }

    /// Does the value the rvalue `e` builds hold neither a destructor nor an `UnsafeCell`
    /// (rustc_const_eval/src/check_consts/qualifs.rs: NeedsDrop and HasMutInterior, Qualif::
    /// in_rvalue)? The value, not every value of its type: `Phase::Choose` of an enum whose
    /// other variants own a `Box` has nothing to drop, and `&Phase::Choose` returned inside a
    /// struct must not point at the callee's stack.
    pub(super) fn value_unqualified(&mut self, e: ExprId) -> bool {
        let t = self.body_ty(e);
        let env = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
        if !self.u.tcx.needs_drop(&self.u.prog, env, t) && self.u.tcx.is_freeze(&self.u.prog, env, t) {
            return true;
        }
        let ast = self.ast();
        match ast.expr(e).kind() {
            ExprKind::Paren(x) => self.value_unqualified(x),
            ExprKind::Array(v) | ExprKind::Tuple(v) => ast.list(v).iter().all(|x| self.value_unqualified(*x)),
            // (qualifs.rs in_rvalue: a repeat is qualified by its operand)
            ExprKind::Repeat(x, _) => self.value_unqualified(x),
            // (qualifs.rs in_place: a field's type may hold a qualif, then its base's value decides)
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => self.value_unqualified(x),
            ExprKind::Path(_) => match self.b.res.get(&e.0).copied() {
                Some(Res::Def(d)) => match self.u.prog.def(d).kind {
                    DefKind::Const | DefKind::AssocConst => self.const_promotable(e),
                    // a unit variant / unit struct: an aggregate without operands
                    DefKind::Variant | DefKind::Struct => self.adt_value_structural(t),
                    _ => false,
                },
                _ => false,
            },
            ExprKind::Struct(row) if ast.row(row).base == crate::ast::OptExprId::NONE && !ast.row(row).rest() => {
                self.adt_value_structural(t) && ast.list(ast.row(row).fields()).iter().all(|f| self.value_unqualified(f.expr))
            }
            ExprKind::Call(f, args) => {
                matches!(self.b.res.get(&strip_paren(ast, f).0), Some(Res::Def(d)) if matches!(self.u.prog.def(*d).kind, DefKind::Variant | DefKind::Struct))
                    && self.adt_value_structural(t)
                    && ast.list(args).iter().all(|x| self.value_unqualified(*x))
            }
            _ => false,
        }
    }

    /// Can the rvalue `e` be promoted to a static (rustc promote_consts: built only from
    /// literals, constants, constructors and operations that cannot fail, of a value without
    /// a destructor or interior mutability)?
    pub(super) fn promotable(&mut self, e: ExprId) -> bool {
        let t = self.body_ty(e);
        if self.unsized_ty(t) { return false; }
        if (self.u.tcx.needs_drop(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), t)
            || !self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), t))
            && !self.value_unqualified(e) {
            return self.const_promotable(e);
        }
        let ast = self.ast();
        match ast.expr(e).kind() {
            ExprKind::Lit(_) => true,
            ExprKind::Paren(x) => self.promotable(x),
            ExprKind::Unary(UnOp::Neg | UnOp::Not, x) => self.promotable(x) && !self.b.binops.contains_key(&e.0),
            ExprKind::Array(v) | ExprKind::Tuple(v) => ast.list(v).iter().all(|x| self.promotable(*x)),
            // rustc_mir_transform/src/promote_consts.rs: Validator::validate_rvalue validates a
            // Repeat's operand; its count is a constant of the array type (`&[0; 3][..]`)
            ExprKind::Repeat(x, _) => self.promotable(x),
            // rustc_mir_transform/src/promote_consts.rs: Validator::validate_rvalue accepts a
            // primitive BinaryOp of promotable operands (`&[0.0, PSI, -PSI / 4.0]` is a static),
            // except raw/fn pointer operands and an integer `/` or `%` whose divisor is not a
            // known non-zero constant (or is -1 with a dividend that may be MIN). `&&` / `||`
            // are control flow, overloaded operators calls: neither is promoted.
            ExprKind::Binary(op, a, b) => {
                if matches!(op, BinOp::And | BinOp::Or) || self.b.binops.contains_key(&e.0) {
                    return false;
                }
                let at = self.body_ty(a);
                if matches!(self.kind(at), TyKind::Ptr(..) | TyKind::FnPtr(..)) || !self.promotable(a) || !self.promotable(b) {
                    return false;
                }
                if matches!(op, BinOp::Div | BinOp::Rem) && matches!(self.kind(at), TyKind::Int(_)) {
                    let it = self.int_ty(at);
                    let Some(d) = self.promoted_int(b) else { return false };
                    if d == 0 {
                        return false;
                    }
                    if it.signed && d == -1 {
                        let min = -(1i128 << (it.bits as u32 - 1));
                        return self.promoted_int(a).is_some_and(|n| n != min);
                    }
                }
                true
            }
            ExprKind::Path(_) => match self.b.res.get(&e.0) {
                // rustc_mir_transform/src/promote_consts.rs: Validator::validate_operand
                // accepts constants, including FnDef operands (`&VTable { f: g::<T> }`).
                Some(Res::Def(d)) => matches!(self.u.prog.def(*d).kind, DefKind::Const | DefKind::AssocConst | DefKind::Variant | DefKind::Struct | DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn),
                // rustc_mir_transform/src/promote_consts.rs:379-397: a substituted
                // const parameter is a constant operand. Without this,
                // `&VTable { tag: N, .. }` returns a stack temporary unless inlining
                // happens to keep the borrowed value inside the caller's frame.
                Some(Res::ConstParam(i)) => self.b.args.get(*i as usize).is_some_and(|a| matches!(self.kind(*a), TyKind::Const(c) if matches!(self.u.tcx.tys.const_kind(c), relax_types::consts::ConstKind::Value(_)))),
                _ => false,
            },
            // braced struct literals of promotable fields (no `..base`)
            ExprKind::Struct(row) if ast.row(row).base == crate::ast::OptExprId::NONE && !ast.row(row).rest() => ast.list(ast.row(row).fields()).iter().all(|f| self.promotable(f.expr)),
            // rustc_mir_transform/src/promote_consts.rs: Validator::validate_rvalue
            // permits reification, but not PointerExposeProvenance.
            ExprKind::Cast(x, _) => !(matches!(self.kind(t), TyKind::Int(_))
                && matches!(self.kind(self.body_ty(x)), TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::FnDef(..))) && self.promotable(x),
            // an inline const (`const { .. }`, `offset_of!`'s expansion) is a constant: rustc
            // promotes it (lowered here as code; promote_rvalue stores its value statically)
            ExprKind::ConstBlock(_) => true,
            // rustc_mir_transform/src/promote_consts.rs: Validator::validate_rvalue: a closure is
            // an aggregate of its captures, so one that captures nothing is a constant (`&VTable {
            // f: |p| .., g: |p| .. }`, reified to `fn` pointers, outlives the fn that returns it)
            ExprKind::Closure(_) => matches!(self.kind_ref(t), TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty: captures, .. })
                if matches!(self.kind_ref(*captures), TyKind::Tuple(ts) if ts.is_empty())),
            ExprKind::AddrOf(false, false, x) => self.promotable(x),
            // rustc_mir_transform/src/promote_consts.rs: Validator::validate_place: a field of a
            // promotable temporary (`&[C.id, 6]` reads `C`'s temporary), not of a union; a Deref
            // projection (an autoderef) is not promoted
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                let bt = self.body_ty(x);
                self.b.field_idx.get(&e.0).is_some_and(|&(d, _)| d == 0)
                    && !matches!(self.kind(bt), TyKind::Adt(d, ..) if self.u.tcx.adts.get(&d).is_some_and(|a| a.is_union()))
                    && self.promotable(x)
            }
            ExprKind::Call(f, args) => {
                let ctor = matches!(self.b.res.get(&strip_paren(ast, f).0), Some(Res::Def(d)) if matches!(self.u.prog.def(*d).kind, DefKind::Variant | DefKind::Struct));
                // rustc_mir_transform/src/promote_consts.rs: Validator::validate_call.
                // Runtime calls require #[rustc_promotable], even in an unsafe fn.
                let call = match self.kind(self.body_ty(f)) {
                    TyKind::FnDef(d, ..) => self.u.tcx.fn_sig(&self.u.prog, d).is_some_and(|s| s.is_const() && s.rustc_promotable())
                        && self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), t)
                        && self.promotable(f),
                    _ => false,
                };
                (ctor || call) && ast.list(args).iter().all(|x| self.promotable(*x))
            }
            _ => false,
        }
    }

    /// The value of the promotable integer operand `x` (rustc promote_consts: try_eval_scalar
    /// of a division's constant operand), sign-extended; None when it cannot be evaluated here.
    pub(super) fn promoted_int(&mut self, x: ExprId) -> Option<i128> {
        let t = self.body_ty(x);
        let it = self.int_ty(t);
        let addr = self.u.promoted_addr_shared(self.b, x, t, self.cur_fn).ok()??;
        let n = (it.bits / 8) as usize;
        let mut raw = [0u8; 16];
        raw[..n].copy_from_slice(unsafe { std::slice::from_raw_parts(addr as *const u8, n) });
        let v = u128::from_le_bytes(raw);
        let sh = 128 - it.bits as u32;
        Some(if it.signed { ((v << sh) as i128) >> sh } else { v as i128 })
    }

    /// Queue literal promotions together. A missing value has already
    /// invalidated this pass in lower_checked_body. The retry still reads
    /// every address and its dependencies at the normal use site.
    pub(super) fn missing_literal_borrows(&self) -> bool {
        let u = self.u;
        if !u.cache_target_only || self.const_init || !crate::jit::want_consts_active()
            || u.session.options.check_target != crate::options::CheckTarget::Host { return false; }
        let mut missing = false;
        self.each_borrowed_literal(&mut |x| {
            let t = self.body_ty(x);
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            if u.tcx.tys.is_concrete(t) && u.layout_of(t).size != 0
                && u.tcx.is_freeze(&u.prog, env, t) && !u.tcx.needs_drop(&u.prog, env, t)
            {
                missing |= crate::jit::want_promoted_literal(u, self.b, x, t, self.cur_fn);
            }
        });
        missing
    }

    /// The checked tables include nested functions. Only this slot's
    /// borrows belong in its request, and inline consts run in another mode.
    pub(super) fn each_borrowed_literal(&self, visit: &mut dyn FnMut(ExprId)) {
        use relax_types::ast_visit::{walk_expr, Visitor};
        struct Sites<'a, 'v> {
            ast: &'a Ast,
            body: &'a Body,
            visit: &'v mut dyn FnMut(ExprId),
        }
        impl<'a> Visitor<'a> for Sites<'a, '_> {
            fn ast(&self) -> &'a Ast { self.ast }

            fn expr(&mut self, e: ExprId) {
                let b = self.body;
                let (x, method_args) = match self.ast.expr(e).kind() {
                    ExprKind::Closure(_) | ExprKind::Async(..) | ExprKind::ConstBlock(_) => return,
                    ExprKind::AddrOf(false, false, x) => (Some(x), None),
                    ExprKind::MethodCall(x, row) if b.methods.get(&e.0).is_some_and(|m| m.autoref == 1) => {
                        (Some(x), Some(self.ast.row(row).args))
                    }
                    _ => (None, None),
                };
                if let Some(x) = x {
                    let literal = match self.ast.expr(x).kind() {
                        ExprKind::Lit(_) => true,
                        ExprKind::Array(xs) | ExprKind::Tuple(xs) => !self.ast.list(xs).is_empty()
                            && self.ast.list(xs).iter().all(|&a| matches!(self.ast.expr(a).kind(), ExprKind::Lit(_))),
                        _ => false,
                    };
                    if literal {
                        let typed = |id| b.has_expr(id) && b.expr_typed.get(b.expr_ix(id));
                        if typed(e) && typed(x) { (self.visit)(x); }
                        if let Some(args) = method_args {
                            for &a in self.ast.list(args) { self.expr(a); }
                        }
                        return;
                    }
                }
                walk_expr(self, e);
            }
        }
        let Some(block) = self.b.body else { return };
        let ast = self.ast();
        let mut sites = Sites { ast, body: self.b, visit };
        match *self.u.fns[self.cur_fn as usize].key() {
            FnKey::Inst(d, _) if matches!(self.u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn)
                && !self.b.closures.contains(&(crate::tcx::ASYNC_FN_BODY | block.0)) => sites.block(block),
            FnKey::Closure(_, ce, _) if ce & crate::tcx::ASYNC_FN_BODY == 0 => {
                if let ExprKind::Closure(row) = ast.expr(ExprId(ce)).kind() { sites.expr(ast.row(row).body); }
            }
            _ => {}
        }
    }

    /// Constant promotion: the rvalue `x` stored in static memory, its address (None for an
    /// unsized type).
    pub(super) fn promote_rvalue(&mut self, x: ExprId, shared: bool) -> Option<VReg> {
        let xt = self.body_ty(x);
        if self.unsized_ty(xt) {
            return None;
        }
        // `&CONST` (shared, no interior mutability): the constant's own evaluated allocation,
        // which is immutable (rustc interns it; const_val copies out of it for every by-value
        // use). Not a writable static refilled with a copy of it at every evaluation.
        let xs = strip_paren(self.ast(), x);
        if shared && matches!(self.ast().expr(xs).kind(), ExprKind::Path(_)) && self.layout(xt).size > 0
            && (self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), xt) || self.const_promotable(xs)) {
            if let Some(Res::Def(d)) = self.b.res.get(&xs.0).copied() {
                if matches!(self.u.prog.def(d).kind, DefKind::Const | DefKind::AssocConst) {
                    let args = self.b.res_args.get(&xs.0).copied().unwrap_or_default();
                    let args = self.mono_list(args);
                    if let Some(addr) = self.u.const_addr_shared(d, args) {
                        let s = self.u.data_sym(addr);
                        let p = self.f.vreg(Cls::I);
                        self.emit(Inst::Addr(p, s));
                        return Some(p);
                    }
                }
            }
        }
        // rustc_mir_transform/src/promote_consts.rs: Promoter::promote_temp extracts
        // the initializer; it never runs again in the borrowing function.
        if shared && !self.const_init && self.layout(xt).size > 0 && self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), xt) {
            match self.u.promoted_addr_shared(self.b, x, xt, self.cur_fn) {
                Ok(Some(addr)) => {
                    let s = self.u.data_sym(addr);
                    let p = self.f.vreg(Cls::I);
                    self.emit(Inst::Addr(p, s));
                    return Some(p);
                }
                // a front that goes on to note the body's other values; this lowering is dropped
                Ok(None) => {
                    let p = self.f.vreg(Cls::I);
                    self.emit(Inst::Iconst(p, 1));
                    return Some(p);
                }
                Err(e) => {
                    self.err(self.ast().expr(x).lo, e);
                    return None;
                }
            }
        }
        // a const or static initializer's borrowed call of a const fn is rustc's promoted
        // (promote_consts.rs validate_call: promote_all_fn), a constant evaluated on its own: in
        // a constant-evaluation twin its steps are counted apart from the initializer's
        let own = shared && self.ctfe_steps && self.const_init && !self.in_promoted && self.promoted_call(x);
        if own {
            self.in_promoted = true;
            self.promoted_steps(true);
        }
        let (blk0, at0) = (self.cur, self.f.blocks.insts(self.cur as usize).len());
        let v = self.lower_expr(x);
        if own {
            self.promoted_steps(false);
            self.in_promoted = false;
        }
        let l = self.layout(xt);
        if l.size == 0 {
            // a promoted zero-sized value has no storage: its address is its alignment (as
            // rustc places ZST constants; `&()` is 0x1)
            let p = self.f.vreg(Cls::I);
            self.emit(Inst::Iconst(p, l.align.max(1) as i64));
            return Some(p);
        }
        // a value of constants only, borrowed shared and without interior mutability: one
        // read-only allocation per content (rustc interns constant allocations; `&0u8` twice is
        // one address), written at compile time
        if shared && l.size > 0 && self.cur == blk0 && self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), xt) {
            if let Some((buf, ptrs)) = self.const_bytes(&v, l, blk0, at0) {
                // with pointers to data objects (the `&str` pieces of `format_args!`): an object
                // of the value's type, its pointer words found and linked by walking the type
                let addr = if ptrs { self.u.data(&buf, l.align.max(1) as u64, crate::syms::DataKind::Typed(xt)) } else { self.u.data_dedup(&buf, l.align.max(1) as u64) };
                let addr = self.u.data_sym(addr);
                let p = self.f.vreg(Cls::I);
                self.emit(Inst::Addr(p, addr));
                return Some(p);
            }
        }
        let addr = self.u.rw_sym(l.size.max(1) as u64, l.align.max(8) as u64, Some(xt));
        let p = self.f.vreg(Cls::I);
        self.emit(Inst::Addr(p, addr));
        self.store_val(p, 0, xt, v);
        Some(p)
    }

    /// The bytes of value `v` (layout `l`) when the instructions emitted for it (block `blk`
    /// from `at`) only make constants: register leaves defined by constants, or a fresh slot
    /// written only by stores of constants (array / aggregate literals). None otherwise. The
    /// constants include addresses of data objects (string literals, constant allocations):
    /// the flag says whether a pointer-sized word holds one (the bytes then hold the address).
    pub(super) fn const_bytes(&self, v: &Val, l: &Layout, blk: u32, at: usize) -> Option<(Vec<u8>, bool)> {
        let insts = &self.f.blocks.insts(blk as usize)[at..];
        let mut consts: HashMap<VReg, u64> = HashMap::default();
        // vregs holding a data object's address (+ offset): constants only as whole pointer words
        let mut ptr_regs: Vec<VReg> = Vec::new();
        let mut ptrs = false;
        let pw = self.u.ptr_bytes() as usize;
        let data_addr = |s: &relax_backend::rir::Sym| -> Option<u64> {
            match self.u.syms.kind(s.id) {
                Some(crate::syms::SymKind::Data(_)) => Some(self.u.syms.addr(*s)),
                _ => None,
            }
        };
        let width = |m: Mem| match m {
            Mem::Int(n, _) => n as usize,
            Mem::F32 => 4,
            Mem::F64 => 8,
        };
        // (fallible, as rustc's interpreter allocates: a value too large for the compiler's memory is left to the
        // static allocation, which reports "tried to allocate more memory than available to compiler")
        let mut buf = Vec::new();
        buf.try_reserve_exact(l.size as usize).ok()?;
        buf.resize(l.size as usize, 0u8);
        match v {
            Val::L(regs) => {
                let leaves = l.leaves.as_ref()?;
                if regs.len() != leaves.len() {
                    return None;
                }
                for i in insts {
                    match i {
                        Inst::Iconst(d, k) => {
                            consts.insert(*d, *k as u64);
                        }
                        Inst::Fconst(d, b, _) => {
                            consts.insert(*d, *b);
                        }
                        Inst::Addr(d, s) => {
                            if let Some(a) = data_addr(s) {
                                consts.insert(*d, a);
                                ptr_regs.push(*d);
                            }
                        }
                        _ => {}
                    }
                }
                for (r, lf) in regs.iter().zip(leaves.iter()) {
                    let b = *consts.get(r)?;
                    let (o, n) = (lf.off as usize, width(lf.mem));
                    if ptr_regs.contains(r) {
                        if n != pw || o % pw != 0 {
                            return None;
                        }
                        ptrs = true;
                    }
                    buf.get_mut(o..o + n)?.copy_from_slice(&b.to_le_bytes()[..n]);
                }
                Some((buf, ptrs))
            }
            Val::M(base, off0) => {
                // addresses derived from fresh slots: vreg -> (slot, offset in it). Only the
                // stores into the value's own slot make its bytes: an element's temporaries
                // (the inner arrays of `&[&[1, 2], &[3]]`, promoted on their own) are other
                // slots, written before the value and never read back into it -- a read of one
                // (a copy or load) is not a plain constant and stops the scan below.
                let mut addrs: HashMap<VReg, (u32, i64)> = HashMap::default();
                // (slot, offset of the store, width, value, a data address?) in order
                let mut stores: Vec<(u32, i64, usize, u64, bool)> = Vec::new();
                for i in insts {
                    match i {
                        Inst::Iconst(d, k) => {
                            consts.insert(*d, *k as u64);
                        }
                        Inst::Fconst(d, b, _) => {
                            consts.insert(*d, *b);
                        }
                        Inst::Addr(d, s) => match data_addr(s) {
                            Some(a) => {
                                consts.insert(*d, a);
                                ptr_regs.push(*d);
                            }
                            None => return None,
                        },
                        Inst::SlotAddr(d, s) => {
                            addrs.insert(*d, (*s, 0));
                        }
                        Inst::IBin(IOp::Add, _, d, a, k) if addrs.contains_key(a) => {
                            let (s, o) = addrs[a];
                            addrs.insert(*d, (s, o + *consts.get(k)? as i64));
                        }
                        Inst::Store(m, b, o, src) if addrs.contains_key(b) => {
                            let (s, at) = addrs[b];
                            stores.push((s, at + *o as i64, width(*m), *consts.get(src)?, ptr_regs.contains(src)));
                        }
                        // anything else touching a slot address (calls, copies, moves) or any
                        // other work: not a plain constant
                        _ => return None,
                    }
                }
                let (slot, at0) = *addrs.get(base)?;
                let start = at0 + *off0 as i64;
                for (s, at, n, val, ptr) in stores {
                    if s != slot {
                        continue;
                    }
                    let at = at - start;
                    if at < 0 {
                        return None;
                    }
                    if ptr {
                        if n != pw || at as usize % pw != 0 {
                            return None;
                        }
                        ptrs = true;
                    }
                    buf.get_mut(at as usize..at as usize + n)?.copy_from_slice(&val.to_le_bytes()[..n]);
                }
                Some((buf, ptrs))
            }
        }
    }

    pub(super) fn lower_lit(&mut self, e: ExprId, k: LitKind, t: TyId) -> Val {
        let (lo, hi) = self.ast().expr_span(e);
        let text = self.src_text(lo, hi);
        match k {
            LitKind::Int | LitKind::Float => match self.kind(t) {
                TyKind::Float(p) => {
                    let num = strip_num(&text);
                    if p == Prim::F32 {
                        let v: f32 = num.parse().unwrap_or(0.0);
                        let d = self.f.vreg(Cls::F32);
                        self.emit(Inst::Fconst(d, v.to_bits() as u64, false));
                        Val::L(SmallVRegs::single(d))
                    } else {
                        let v: f64 = num.parse().unwrap_or(0.0);
                        let d = self.f.vreg(Cls::F64);
                        self.emit(Inst::Fconst(d, v.to_bits(), true));
                        Val::L(SmallVRegs::single(d))
                    }
                }
                _ if self.is_wide(t) => {
                    let v = crate::const_fold::parse_int_lit(&text).unwrap_or(0);
                    let lo = self.iconst(v as u64 as i64);
                    let hi = self.iconst((v >> 64) as u64 as i64);
                    Val::L(SmallVRegs::pair(lo, hi))
                }
                _ => {
                    let v = crate::const_fold::parse_int_lit(&text).unwrap_or(0) as i64;
                    let it = self.int_ty(t);
                    let v = extend_const(v, it);
                    Val::L(SmallVRegs::single(self.iconst(v)))
                }
            },
            LitKind::Bool(b) => Val::L(SmallVRegs::single(self.iconst(b as i64))),
            LitKind::Char => {
                let s = unescape_str(&text);
                let c = s.chars().next().unwrap_or('\0');
                Val::L(SmallVRegs::single(self.iconst(c as i64)))
            }
            LitKind::Byte => {
                let b = unescape_bytes(&text);
                Val::L(SmallVRegs::single(self.iconst(*b.first().unwrap_or(&0) as i64)))
            }
            LitKind::Str | LitKind::RawStr => {
                let s = unescape_str(&text);
                let addr = self.u.lit_sym(s.as_bytes());
                let p = self.f.vreg(Cls::I);
                self.emit(Inst::Addr(p, addr));
                let l = self.iconst(s.len() as i64);
                Val::L(SmallVRegs::pair(p, l))
            }
            LitKind::ByteStr => {
                let b = unescape_bytes(&text);
                let addr = self.u.lit_sym(&b);
                let p = self.f.vreg(Cls::I);
                self.emit(Inst::Addr(p, addr));
                Val::L(SmallVRegs::single(p))
            }
            LitKind::CStr => {
                // a fat &CStr: the bytes with their nul (CStr { inner: [c_char] })
                let mut b = unescape_bytes(&text);
                b.push(0);
                let addr = self.u.lit_sym(&b);
                let p = self.f.vreg(Cls::I);
                self.emit(Inst::Addr(p, addr));
                let l = self.iconst(b.len() as i64);
                Val::L(SmallVRegs::pair(p, l))
            }
        }
    }

    pub(super) fn lower_def_value(&mut self, e: ExprId, d: DefId, t: TyId) -> Val {
        let k = self.u.prog.def(d).kind;
        match k {
            DefKind::Const | DefKind::AssocConst => {
                let args = self.b.res_args.get(&e.0).copied().unwrap_or_default();
                let args = self.mono_list(args);
                self.const_val(d, args, t)
            }
            DefKind::Static => {
                crate::boundary::note_static(self.u, self.b.def, &self.b.args, d, t);
                let p = if let Some(addr) = self.check_provided_static(d, t) {
                    let sym = self.u.shared_static_sym(d, addr);
                    let p = self.f.vreg(Cls::I);
                    self.emit(Inst::Addr(p, sym));
                    p
                } else {
                    self.static_ptr(d)
                };
                self.read_place(&Place::Mem(p, 0), t)
            }
            // a section bound the linker defines (`__start_<name>`): the program's own static
            // memory, the end of its laid-out section (sections.rs)
            DefKind::ForeignStatic if self.u.is_section_bound(d) => {
                let p = self.static_ptr(d);
                self.read_place(&Place::Mem(p, 0), t)
            }
            DefKind::ForeignStatic => match self.u.foreign_code_sym(d) {
                // `extern { static X: T; }`: the C global's current value
                Some(addr) => {
                    let p = self.f.vreg(Cls::I);
                    self.emit(Inst::Addr(p, addr));
                    self.read_place(&Place::Mem(p, 0), t)
                }
                None => {
                    let n = self.u.prog.def_path(d);
                    self.err(self.pos, format!("foreign static `{}` not found in the loaded libraries -- link it (#[link])", n));
                    self.dummy_val(t)
                }
            },
            DefKind::Variant | DefKind::Struct => {
                let vi = if k == DefKind::Variant { self.u.prog.def(d).sub } else { 0 };
                // a tuple constructor as a value: a zero-sized fn item (calls and reification go
                // through FnKey::Inst, which jit fn_id maps to the constructor shim)
                if let TyKind::FnDef(..) = self.kind(t) {
                    return self.unit();
                }
                // unit variant / unit struct value
                self.build_enum(t, vi, Vec::new())
            }
            // fn items are zero-sized values; calls resolve them directly
            _ => self.unit(),
        }
    }

    /// The address of static `d`: the calling thread's copy of a `#[thread_local]` one
    /// (Unit::thread_local_place), any other's storage in the running domain.
    pub(super) fn static_ptr(&mut self, d: DefId) -> VReg {
        let p = self.f.vreg(Cls::I);
        let def = self.u.prog.def(d);
        let ast = &self.u.prog.files[def.file as usize].ast;
        let no_threads = self.u.web_target && !self.u.prog.crates[def.krate as usize].cfg.set.iter().any(|s| s == "target_feature=atomics");
        if !no_threads && crate::lang_items::has_attr(&self.u.prog, def.file, ast.list(ast.item(def.item).attrs), "thread_local") {
            if self.u.aot_target && !self.u.web_target {
                // The image's PT_TLS template initializes every thread's copy. Its linker assigns
                // the offset from the thread pointer.
                self.static_addr(d);
                let place = self.u.syms.intern(crate::syms::SymKind::ThreadLocal(d), 0);
                self.emit(Inst::TlsStatic(p, place));
                return p;
            }
            let Some(pl) = self.u.thread_local_place_shared(d) else {
                self.err(self.pos, format!("could not evaluate static {} -- see its own error", self.u.prog.def_path(d)));
                self.emit(Inst::Iconst(p, 0));
                return p;
            };
            self.emit(if pl.fixed { Inst::TlsStatic(p, pl.sym) } else { Inst::TlsAddr(p, pl.sym) });
            if let Some(size) = pl.init {
                // the thread's first access: its copy starts as the static's value (the image in
                // the static's own storage, rebased for the running domain), then the flag is set
                let flag = self.f.vreg(Cls::I);
                self.emit(Inst::Load(Mem::Int(1, false), flag, p, size as i32));
                let init = self.f.block();
                let done = self.f.block();
                self.term(Term::Branch(flag, done, init));
                self.switch(init);
                let image = self.static_addr(d);
                let image = self.u.syms.intern(crate::syms::SymKind::Static(d), image);
                let src = self.f.vreg(Cls::I);
                self.emit(Inst::Addr(src, image));
                self.emit(Inst::Copy(p, src, size));
                let one = self.iconst(1);
                self.emit(Inst::Store(Mem::Int(1, false), p, size as i32, one));
                self.goto(done);
                self.switch(done);
            }
            return p;
        }
        let addr = self.static_addr(d);
        let addr = self.u.syms.intern(crate::syms::SymKind::Static(d), addr);
        self.emit(Inst::Addr(p, addr));
        p
    }

    /// Static `d`'s storage. Its initializer failed (address 0, reported as its own error):
    /// this build fails too, as for a constant, rather than running code through a null address.
    pub(super) fn static_addr(&mut self, d: DefId) -> u64 {
        let addr = self.u.static_addr_shared(d);
        if addr == 0 {
            self.err(self.pos, format!("could not evaluate static {} -- see its own error", self.u.prog.def_path(d)));
        }
        addr
    }

    /// The error of a use of constant `d` that has no value: its own error says why. One whose body
    /// has type errors is not evaluated (jit::const_refused): the build this use ends then fails
    /// for errors the check reports, and that failure is not reported again (TAINTED_CONST_USE).
    pub(super) fn const_use_error(&self, d: DefId, args: &[TyId]) -> String {
        let path = self.u.prog.def_path(d);
        if crate::jit::const_refused(self.u, d, args) { format!("could not evaluate constant {}: {}", path, crate::jit::TAINTED_CONST_USE) }
        else { format!("could not evaluate constant {} -- see its own error", path) }
    }

    pub(super) fn const_val(&mut self, d: DefId, args: Vec<TyId>, t: TyId) -> Val {
        match self.u.const_addr_shared(d, args.clone()) {
            Some(addr) => {
                let addr = self.u.data_sym(addr);
                let l = self.layout(t);
                // scalars become immediates (a pointer: its symbol)
                if let Some(leaves) = &l.leaves {
                    if leaves.len() == 1 {
                        let lf = leaves[0];
                        if let Some(v) = self.const_leaf_at(addr.plus(lf.off as i64), lf) {
                            return Val::L(SmallVRegs::single(v));
                        }
                    }
                }
                // an aggregate is copied out of the constant's allocation: every use of a const
                // is a fresh value (rustc: a `Constant` operand, mir_build as_operand; the
                // evaluated allocation is immutable and only promoted shared borrows point into
                // it). A Val::M of the allocation itself would be adopted as the storage of
                // `let mut h = C;` (bind_pat) or of `&mut C`'s temporary, and writes would land
                // in the constant
                let p = self.f.vreg(Cls::I);
                self.emit(Inst::Addr(p, addr));
                self.read_place(&Place::Mem(p, 0), t)
            }
            None => {
                let e = self.const_use_error(d, &args);
                self.err(self.pos, e);
                self.dummy_val(t)
            }
        }
    }

    pub(super) fn const_leaf(&mut self, raw: u64, lf: Leaf) -> VReg {
        match lf.cls {
            Cls::I => {
                let v = match lf.mem {
                    Mem::Int(1, true) => raw as u8 as i8 as i64,
                    Mem::Int(2, true) => raw as u16 as i16 as i64,
                    Mem::Int(4, true) => raw as u32 as i32 as i64,
                    _ => raw as i64,
                };
                self.iconst(v)
            }
            Cls::F32 => {
                let d = self.f.vreg(Cls::F32);
                self.emit(Inst::Fconst(d, raw & 0xffff_ffff, false));
                d
            }
            // type layouts never have vector leaves
            Cls::F64 | Cls::V128 | Cls::V256 | Cls::V512 => {
                let d = self.f.vreg(Cls::F64);
                self.emit(Inst::Fconst(d, raw, true));
                d
            }
        }
    }
}
