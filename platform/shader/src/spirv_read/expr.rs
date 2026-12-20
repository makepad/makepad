#![forbid(unsafe_code)]
use super::*;

impl Func<'_, '_> {
    fn element(&mut self, i: Inst<'_>, v: ExprId, literal: Option<u32>, index: Option<ExprId>) -> Read<ExprId> {
        let t = self.f.ty_of(v);
        let elem = match *self.r.m.get(t) {
            IrTy::Struct(s) => {
                let k = literal.ok_or(i.malformed("dynamic struct index"))?;
                let &n = self.r.members.get(&(t, k)).ok_or(i.malformed("struct index"))?;
                let field = self.r.m.structs.get(s as usize).and_then(|s| s.fields.get(n as usize))
                    .ok_or(i.malformed("struct member"))?;
                return Ok(self.f.expr(ExprKind::Field(v, n), field.ty))
            }
            IrTy::Vec(n, s) => {
                if let Some(k) = literal.filter(|k| *k < u32::from(n)) {
                    return Ok(self.f.expr(ExprKind::Swizzle(v, [k as u8, 0, 0, 0], 1), s.ty_id()))
                }
                if index.is_none() { return Err(i.malformed("lane out of range")) }
                s.ty_id()
            }
            IrTy::Array(elem, n) => {
                if index.is_none() && literal.is_some_and(|k| k >= n) { return Err(i.malformed("array index")) }
                elem
            }
            IrTy::Mat(cols, rows) => {
                if index.is_none() && literal.is_some_and(|k| k >= u32::from(cols)) { return Err(i.malformed("matrix column")) }
                self.r.m.vec_ty(rows, IrScalar::F32)
            }
            _ => return Err(i.malformed("index of non-composite")),
        };
        let idx = match index {
            Some(e) => e,
            None => self.f.expr(ExprKind::Lit(IrLit::U32(literal.ok_or(i.malformed("index"))?)), TY_U32),
        };
        Ok(self.f.expr(ExprKind::Index(v, idx), elem))
    }

    fn access(&mut self, i: Inst<'_>) -> Read<()> {
        let id = i.at(1)?;
        let base = i.at(2)?;
        let mut path = i.rest(3)?.iter().copied();
        let (sc, target) = self.r.pointer(i, i.at(0)?)?;
        let source = self.r.def(i, base)?;
        if self.r.pointer(i, source.at(0)?)?.0 != sc { return Err(i.bad(base, "access chain storage class")) }
        let root = self.wrappers.get(&base).copied().map(Root::Wrapper).or_else(|| self.root(base, None));
        let mut v = match root {
            Some(Root::Wrapper(g)) => {
                let k = path.next().ok_or(i.malformed("wrapper index"))?;
                if self.r.constant(i, k)? != 0 { return Err(i.malformed("wrapper index")) }
                self.global_expr(i, g)?
            }
            Some(Root::Members) => {
                let k = self.r.constant(i, path.next().ok_or(i.malformed("block index"))?)?;
                let member = self.root(base, Some(k)).ok_or(i.bad(base, "missing block member"))?;
                if let Root::Wrapper(g) = member {
                    if path.next().is_some() || self.r.pointer(i, target)?.0 != SC_PHYSICAL_STORAGE_BUFFER {
                        return Err(i.unsupported("device buffer address access"))
                    }
                    self.wrappers.insert(id, g);
                    return Ok(())
                }
                self.root_expr(i, member)?
            }
            _ => self.val(i, base)?,
        };
        for idx in path {
            let literal = self.r.constant(i, idx).ok();
            let index = self.val(i, idx)?;
            v = self.element(i, v, literal, Some(index))?;
        }
        if self.f.ty_of(v) != self.r.ty(i, target)? { return Err(i.bad(id, "access chain result type")) }
        self.values.insert(id, v);
        Ok(())
    }

    pub(super) fn construct(&mut self, i: Inst<'_>, ty: TyId, mut args: Vec<ExprId>) -> Read<ExprId> {
        match *self.r.m.get(ty) {
            IrTy::Vec(n, _) => {
                let width: u32 = args.iter().map(|&a| self.r.m.lanes(self.f.ty_of(a))).sum();
                if width != u32::from(n) { return Err(i.malformed("vector component count")) }
                if args.first().is_some_and(|a| self.r.m.lanes(self.f.ty_of(*a)) == 1 && args.iter().all(|b| b == a)) { args.truncate(1); }
            }
            IrTy::Mat(n, _) if args.len() == n as usize => {}
            IrTy::CooperativeMatrix(_) if args.len() == 1 => {
                let v = self.coop_scalar(i, ty, i.at(2)?)?;
                args = vec![v];
            }
            IrTy::Array(_, n) if args.len() == n as usize => {}
            IrTy::Struct(s) => {
                let fields = &self.r.m.structs.get(s as usize).ok_or(i.malformed("struct"))?.fields;
                let mut padded = Vec::new();
                for (k, &a) in args.iter().enumerate() {
                    let &n = self.r.members.get(&(ty, k as u32)).ok_or(i.malformed("struct argument"))?;
                    if padded.len() < n as usize {
                        let t = fields.get(padded.len()).ok_or(i.malformed("padding field"))?.ty;
                        padded.push(self.f.expr(ExprKind::Construct(Vec::new()), t));
                    }
                    padded.push(a);
                }
                if padded.len() != fields.len() { return Err(i.malformed("struct argument count")) }
                args = padded;
            }
            _ => return Err(i.malformed("composite type or length")),
        }
        Ok(self.f.expr(ExprKind::Construct(args), ty))
    }

    fn shuffle(&mut self, i: Inst<'_>, ty: TyId) -> Read<ExprId> {
        let a = self.val(i, i.at(2)?)?;
        let b = self.val(i, i.at(3)?)?;
        let IrTy::Vec(n, scalar) = *self.r.m.get(ty) else { return Err(i.malformed("shuffle type")) };
        let lanes = i.rest(4)?;
        i.exact(4 + n as usize)?;
        let width = self.r.m.lanes(self.f.ty_of(a));
        if a == b && lanes.iter().all(|&k| k < width) {
            let mut swizzle = [0; 4];
            for (dst, &src) in swizzle.iter_mut().zip(lanes) { *dst = src as u8; }
            return Ok(self.f.expr(ExprKind::Swizzle(a, swizzle, n), ty))
        }
        let mut parts = Vec::new();
        for &k in lanes {
            parts.push(if k == u32::MAX { self.f.expr(ExprKind::Construct(vec![]), scalar.ty_id()) }
                else if k < width { self.element(i, a, Some(k), None)? }
                else { self.element(i, b, Some(k - width), None)? });
        }
        self.construct(i, ty, parts)
    }

    fn insert(&mut self, i: Inst<'_>, ty: TyId) -> Read<ExprId> {
        if i.op == OP_VECTOR_INSERT_DYNAMIC {
            i.exact(5)?;
            let vector = self.val(i, i.at(2)?)?;
            let value = self.val(i, i.at(3)?)?;
            let index = self.val(i, i.at(4)?)?;
            let mut parts = Vec::new();
            for k in 0..self.r.m.lanes(ty) {
                let old = self.element(i, vector, Some(k), None)?;
                let lit = match self.f.ty_of(index) {
                    TY_U32 => IrLit::U32(k), TY_I32 => IrLit::I32(k as i32),
                    _ => return Err(i.unsupported("dynamic insert index type")),
                };
                let idx = self.f.expr(ExprKind::Lit(lit), self.f.ty_of(index));
                let eq = self.f.expr(ExprKind::Binary(BinOp::Eq, index, idx), TY_BOOL);
                parts.push(self.f.expr(ExprKind::Select(eq, value, old), self.f.ty_of(old)));
            }
            return self.construct(i, ty, parts)
        }
        let mut value = self.val(i, i.at(2)?)?;
        let mut base = self.val(i, i.at(3)?)?;
        let mut path = Vec::new();
        i.at(4)?;
        for &k in i.rest(4)? {
            path.push((base, k));
            base = self.element(i, base, Some(k), None)?;
        }
        if self.f.ty_of(base) != self.f.ty_of(value) { return Err(i.malformed("insert type")) }
        for (src, k) in path.into_iter().rev() {
            let t = self.f.ty_of(src);
            let len = match *self.r.m.get(t) {
                IrTy::Vec(n, _) | IrTy::Mat(n, _) => u32::from(n),
                IrTy::Array(_, n) => n,
                IrTy::Struct(s) => {
                    let mut n = 0;
                    while self.r.members.contains_key(&(t, n)) { n += 1; }
                    if self.r.m.structs.get(s as usize).is_none() { return Err(i.malformed("struct")) }
                    n
                }
                _ => return Err(i.malformed("insert destination")),
            };
            self.r.expansion = self.r.expansion.checked_sub(len as usize)
                .ok_or(i.unsupported("composite insert expansion exceeds input size"))?;
            let mut parts = Vec::new();
            for n in 0..len {
                parts.push(if n == k { value } else { self.element(i, src, Some(n), None)? });
            }
            value = self.construct(i, t, parts)?;
        }
        Ok(value)
    }

    fn call(&mut self, i: Inst<'_>, ty: TyId) -> Read<ExprId> {
        let id = i.at(2)?;
        let fi = *self.r.functions.get(&id).ok_or(i.bad(id, "callee"))?;
        let func = self.r.def(i, id)?;
        let sig = self.r.def(i, func.at(3)?)?;
        let params = sig.rest(2)?;
        if sig.op != OP_TYPE_FUNCTION || params.len() != i.rest(3)?.len() {
            return Err(i.bad(id, "function signature"))
        }
        let mut args = Vec::new();
        for (&arg, &param) in i.rest(3)?.iter().zip(params) {
            let a = self.val(i, arg)?;
            args.push(if self.r.def(i, param)?.op == OP_TYPE_POINTER {
                self.f.expr(ExprKind::AddrOf(a), self.f.ty_of(a))
            } else { a });
        }
        Ok(self.f.expr(ExprKind::Call(fi, args), ty))
    }

    fn value_instruction(&mut self, i: Inst<'_>, ty: TyId) -> Read<ExprId> {
        if matches!(i.op, OP_CONVERT_PTR_TO_U | OP_CONVERT_U_TO_PTR | OP_I_ADD | OP_BITWISE_AND) {
            if let Some(v) = self.address(i, ty)? { return Ok(v) }
        }
        match i.op {
            OP_UNDEF => Ok(self.f.expr(ExprKind::Construct(vec![]), ty)),
            OP_ARRAY_LENGTH => {
                i.exact(4)?;
                if ty != TY_U32 { return Err(i.malformed("OpArrayLength result must be u32")) }
                let id = i.at(2)?;
                let member = i.at(3)?;
                let buf = match self.root(id, None) {
                    Some(Root::Wrapper(g)) => {
                        if member != 0 { return Err(i.malformed("OpArrayLength member out of range")) }
                        self.global_expr(i, g)?
                    }
                    Some(Root::Global(g)) => {
                        let block = self.global_expr(i, g)?;
                        self.element(i, block, Some(member), None)?
                    }
                    _ => return Err(i.unsupported("OpArrayLength requires a storage block")),
                };
                if self.r.m.array_length_global(&self.f, &[buf]).is_none() {
                    return Err(i.bad(id, "OpArrayLength requires a runtime storage array"))
                }
                Ok(self.f.expr(ExprKind::Builtin(Builtin::ArrayLength, vec![buf]), ty))
            }
            OP_LOAD => {
                let ptr = i.at(2)?;
                let pointer = self.r.def(i, ptr)?;
                let (_, pointee) = self.r.pointer(i, pointer.at(0)?)?;
                if pointee != i.at(0)? { return Err(i.bad(ptr, "load pointee type")) }
                let p = self.val(i, ptr)?;
                let e = self.f.exprs.get(p as usize).ok_or(i.bad(ptr, "pointer"))?;
                if e.ty != ty && !matches!(self.r.m.get(ty), IrTy::Sampler(_)) {
                    return Err(i.bad(ptr, "load type"))
                }
                if let ExprKind::Global(g) = e.kind {
                    if let Some(&(slot, sg)) = self.r.samplers.get(&g) {
                        if g != sg { self.sampled.insert(i.at(1)?, (p, slot, sg)); }
                    }
                }
                // A load is its own SSA definition, even when the pointer
                // is used again by a different load or a store.
                Ok(self.f.expr(e.kind.clone(), e.ty))
            }
            OP_COPY_OBJECT | OP_COPY_LOGICAL => {
                i.exact(3)?;
                let source = i.at(2)?;
                let v = self.val(i, source)?;
                if self.f.ty_of(v) != ty { return Err(i.bad(source, "copy type")) }
                if let Some(&image) = self.sampled.get(&source) { self.sampled.insert(i.at(1)?, image); }
                Ok(v)
            }
            OP_FUNCTION_CALL => self.call(i, ty),
            OP_COMPOSITE_CONSTRUCT => {
                let args = i.rest(2)?.iter().map(|&id| self.val(i, id)).collect::<Read<Vec<_>>>()?;
                self.construct(i, ty, args)
            }
            OP_VECTOR_SHUFFLE => self.shuffle(i, ty),
            OP_COMPOSITE_INSERT | OP_VECTOR_INSERT_DYNAMIC => self.insert(i, ty),
            OP_VECTOR_EXTRACT_DYNAMIC => {
                i.exact(4)?;
                let v = self.val(i, i.at(2)?)?;
                let index = self.val(i, i.at(3)?)?;
                self.element(i, v, self.r.constant(i, i.at(3)?).ok(), Some(index))
            }
            OP_COMPOSITE_EXTRACT => {
                let d = self.r.def(i, i.at(2)?)?;
                let mut v = self.val(i, i.at(2)?)?;
                if matches!(d.op, OP_S_MUL_EXTENDED | OP_U_MUL_EXTENDED | OP_GROUP_NON_UNIFORM_BALLOT) {
                    let k = if d.op == OP_GROUP_NON_UNIFORM_BALLOT { 0 } else { 1 };
                    if i.rest(3)? != [k] { return Err(i.unsupported("extended result component")) }
                    return Ok(v)
                }
                i.at(3)?;
                for &k in i.rest(3)? { v = self.element(i, v, Some(k), None)?; }
                Ok(v)
            }
            OP_S_MUL_EXTENDED | OP_U_MUL_EXTENDED => {
                i.exact(4)?;
                let a = self.val(i, i.at(2)?)?;
                let b = self.val(i, i.at(3)?)?;
                Ok(self.f.expr(ExprKind::Builtin(Builtin::MulHi, vec![a, b]), self.f.ty_of(a)))
            }
            OP_SAMPLED_IMAGE..=OP_IMAGE_FETCH | OP_IMAGE_READ | OP_IMAGE
            | OP_IMAGE_QUERY_SIZE_LOD | OP_IMAGE_QUERY_SIZE | OP_IMAGE_QUERY_LEVELS => self.image(i, ty),
            OP_ATOMIC_LOAD..=OP_ATOMIC_XOR | OP_ATOMIC_F_ADD_EXT |
            OP_GROUP_NON_UNIFORM_ALL..=OP_GROUP_NON_UNIFORM_F_MAX |
            OP_S_DOT | OP_U_DOT | OP_SU_DOT | OP_COOPERATIVE_MATRIX_LOAD_KHR |
            OP_COOPERATIVE_MATRIX_MUL_ADD_KHR => self.compute(i, ty),
            _ => self.math(i, ty),
        }
    }

    pub(super) fn instruction(&mut self, i: Inst<'_>, first: bool) -> Read<()> {
        match i.op {
            OP_VARIABLE => {
                if !first || i.at(2)? != SC_FUNCTION { return Err(i.malformed("local outside entry block")) }
                let (sc, base) = self.r.pointer(i, i.at(0)?)?;
                if sc != SC_FUNCTION { return Err(i.bad(base, "local storage class")) }
                let ty = self.r.ty(i, base)?;
                let l = self.local(ty, LocalKind::Temp);
                let v = self.f.expr(ExprKind::Local(l), ty);
                let id = i.at(1)?;
                self.values.insert(id, v);
                if let Some(&init) = i.args.get(3) {
                    i.exact(4)?;
                    let d = self.r.def(i, init)?;
                    if !d.is_constant() || d.at(0)? != base { return Err(i.bad(init, "local initializer")) }
                    let init = self.val(i, init)?;
                    self.events.push(Event::Statement(Stmt::Local(l, init)));
                    self.declared.insert(l);
                } else { self.unseen.insert(id); }
            }
            OP_STORE => {
                let id = i.at(0)?;
                let dst_ptr = self.r.def(i, id)?;
                let (sc, pointee) = self.r.pointer(i, dst_ptr.at(0)?)?;
                if !matches!(sc, SC_PRIVATE | SC_FUNCTION | SC_OUTPUT | SC_WORKGROUP |
                    SC_PHYSICAL_STORAGE_BUFFER | SC_STORAGE_BUFFER | SC_UNIFORM) {
                    return Err(i.bad(id, "read-only pointer"))
                }
                let val = self.r.def(i, i.at(1)?)?;
                if val.at(0)? != pointee { return Err(i.bad(id, "store object type")) }
                let rhs = self.val(i, i.at(1)?)?;
                let declare = first && self.unseen.remove(&id);
                let dst = self.val(i, id)?;
                if self.f.ty_of(dst) != self.f.ty_of(rhs) { return Err(i.bad(id, "store type")) }
                let s = match self.f.exprs.get(dst as usize).map(|e| &e.kind) {
                    Some(&ExprKind::Local(l)) if declare => {
                        self.declared.insert(l);
                        let null = self.r.def(i, i.at(1)?)?.op == OP_CONSTANT_NULL;
                        Stmt::Local(l, if null { NO_EXPR } else { rhs })
                    }
                    _ => Stmt::Assign(dst, rhs),
                };
                self.events.push(Event::Statement(s));
            }
            OP_IMAGE_WRITE | OP_CONTROL_BARRIER | OP_MEMORY_BARRIER | OP_ATOMIC_STORE | OP_COOPERATIVE_MATRIX_STORE_KHR => {
                let v = if i.op == OP_IMAGE_WRITE { self.image(i, TY_VOID)? } else { self.compute(i, TY_VOID)? };
                self.events.push(Event::Statement(Stmt::Expr(v)));
            }
            OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN => self.access(i)?,
            OP_LOAD if self.wrappers.contains_key(&i.at(2)?) => {
                let &g = self.wrappers.get(&i.at(2)?).ok_or(i.malformed("device buffer"))?;
                if self.r.pointer(i, i.at(0)?)?.0 != SC_PHYSICAL_STORAGE_BUFFER {
                    return Err(i.unsupported("pointer load"))
                }
                self.wrappers.insert(i.at(1)?, g);
            }
            _ => {
                let id = i.at(1)?;
                let t = if i.op == OP_CONVERT_U_TO_PTR { self.r.pointer(i, i.at(0)?)?.1 } else { i.at(0)? };
                let ty = self.r.ty(i, t)?;
                let start = self.f.exprs.len();
                let v = self.value_instruction(i, ty)?;
                self.values.insert(id, v);
                if ty == TY_VOID {
                    self.events.push(Event::Statement(Stmt::Expr(v)));
                } else if v as usize >= start && !matches!(self.r.m.get(ty), IrTy::Sampler(_) | IrTy::Texture(_))
                    && !matches!(i.op, OP_CONVERT_U_TO_PTR | OP_COPY_OBJECT | OP_COPY_LOGICAL) {
                    let effect = matches!(i.op, OP_FUNCTION_CALL | OP_ATOMIC_LOAD..=OP_ATOMIC_XOR | OP_ATOMIC_F_ADD_EXT);
                    // Reachability walks the arena in order. If a call is
                    // saved, its initializer must stay beside its result.
                    let slot = (i.op == OP_FUNCTION_CALL).then(|| self.f.expr(ExprKind::Construct(vec![]), ty));
                    self.events.push(Event::Def(v, effect, slot));
                }
            }
        }
        Ok(())
    }
}
