//! Patterns: bindings and tests.

use super::*;

impl<'a> Lcx<'a> {
    // ------------------------------------------------------------ patterns

    pub(super) fn bind_pat(&mut self, p: PatId, v: Val, t: TyId) {
        let ast = self.ast();
        match ast.pat(p) {
            Pat::Ident { sub, by_ref: false, .. } if sub.is_none() && !self.b.pat_res.contains_key(&p.0) && !self.b.pat_bind_ref.contains_key(&p.0) => {
                if let Some(&li) = self.b.pat_local.get(&p.0) {
                    // an aggregate rvalue in memory is a fresh temporary (or a by-pointer
                    // parameter copy): the local takes it over instead of copying it
                    self.drop_local_before_rebind(li);
                    if let (Val::M(base, off), None) = (&v, &self.locals[li as usize]) {
                        let l = self.layout(t);
                        if l.leaves.is_none() {
                            if *off == 0 {
                                let depth = self.decl_depth[li as usize].unwrap_or(self.scopes.len() - 1);
                                self.storage_lives_to(*base, depth, Some(l.size));
                            }
                            let a = self.addr_add(*base, *off);
                            self.locals[li as usize] = Some(LocalSt::Slot(a));
                            self.own_local(li);
                            return;
                        }
                    }
                    let pl = self.local_place(li);
                    self.write_place(&pl, t, v);
                    self.own_local(li);
                }
            }
            _ => {
                let place = self.val_to_place(v);
                self.bind_pat_place(p, &place, t);
            }
        }
    }

    /// Binds the variables of an (already tested) pattern from a place.
    pub(super) fn bind_pat_place(&mut self, p: PatId, place: &Place, t: TyId) {
        let saved = self.pat_path.clone();
        if self.b.pat_derefs.get(&p.0).map_or(false, |n| *n > 0) {
            self.pat_path = None;
        }
        self.bind_pat_place_inner(p, place, t);
        self.pat_path = saved;
    }

    /// bind_pat_place one projection deeper: (variant, field) appended to `pat_path`.
    pub(super) fn bind_pat_field(&mut self, p: PatId, place: &Place, t: TyId, vi: u32, fi: u32) {
        let saved = self.pat_path.clone();
        if let Some(pp) = &mut self.pat_path {
            pp.push((vi, fi));
        }
        self.bind_pat_place(p, place, t);
        self.pat_path = saved;
    }

    pub(super) fn bind_pat_place_inner(&mut self, p: PatId, place: &Place, t: TyId) {
        let ast = self.ast();
        let (pd, td) = self.pat_deref(p, place, t);
        let (place, t) = (&pd, td);
        match ast.pat(p) {
            Pat::Wild | Pat::Rest | Pat::Lit(_) | Pat::Range(..) | Pat::Path(_) => {}
            Pat::Ident { by_ref, sub, .. } => {
                if self.b.pat_res.contains_key(&p.0) {
                    return;
                }
                if let Some(&li) = self.b.pat_local.get(&p.0) {
                    let lt = self.monomorphize(self.b.locals[li as usize].ty);
                    let by_ref = *by_ref || self.b.pat_bind_ref.contains_key(&p.0);
                    let v = if by_ref {
                        match place {
                            // an unsized place (slice / str): the reference is (ptr, len)
                            Place::Regs(r) if self.unsized_ty(t) => Val::L(r.clone()),
                            _ => {
                                let a = self.place_addr(place, t);
                                Val::L(vec![a])
                            }
                        }
                    } else {
                        if self.needs_drop_glue(t) {
                            // a binding that moves out of a borrow: through a `&` pattern, or
                            // of a scrutinee place this body does not own (E0507/8/9)
                            let illegal = if self.pat_through_ref {
                                Some("cannot move out of a value which is behind a reference, in a `&` pattern (E0507)".to_string())
                            } else if self.match_root.is_none() {
                                self.match_scrut.filter(|&x| self.is_place_expr(x)).and_then(|x| self.illegal_move(x))
                            } else { None };
                            if let Some(msg) = illegal {
                                self.err(self.pos, msg);
                            }
                            // moving out of the matched place: its owner no longer drops it
                            // (only this part of it when the path is known)
                            let mv = match self.match_root {
                                Some(MatchRoot::Local(r)) => match self.pat_path.clone() {
                                    Some(p) => Some(PendingMove::Field(r, p)),
                                    None => Some(PendingMove::Local(r)),
                                },
                                Some(MatchRoot::Temp(f)) => match self.pat_path.clone() {
                                    // a part of the temporary: only that part is not dropped
                                    Some(p) if !p.is_empty() => Some(PendingMove::TempPart(f, p)),
                                    _ => Some(PendingMove::Temp(f)),
                                },
                                None => None,
                            };
                            if let Some(mv) = mv {
                                match &mut self.defer_moves {
                                    Some(v) => v.push(mv),
                                    None => self.do_move(mv),
                                }
                            }
                        }
                        self.read_place(place, t)
                    };
                    self.drop_local_before_rebind(li);
                    let pl = self.local_place(li);
                    self.write_place(&pl, lt, v);
                    if !by_ref {
                        self.own_local(li);
                    }
                }
                if let Some(s) = &sub.get() {
                    self.bind_pat_place(*s, place, t);
                }
            }
            Pat::Paren(x) => self.bind_pat_place(*x, place, t),
            Pat::Box(x) => {
                self.pat_path = None;
                self.bind_pat_place(*x, place, t)
            }
            Pat::Ref(_, x) => {
                let inner = match self.kind(t) {
                    TyKind::Ref(_, i, _) => i,
                    _ => t,
                };
                let ptr = self.read_place(place, t);
                let ptr = self.to_leaves(ptr, t);
                if !ptr.is_empty() {
                    self.pat_path = None;
                    // `&[a, ..]` against `&[T]`: the pointee place keeps the length
                    let pl = if self.unsized_ty(inner) { Place::Regs(ptr) } else { Place::Mem(ptr[0], 0) };
                    let through_ref = matches!(self.kind(t), TyKind::Ref(..));
                    let saved = std::mem::replace(&mut self.pat_through_ref, through_ref);
                    self.bind_pat_place(*x, &pl, inner);
                    self.pat_through_ref = saved;
                }
            }
            Pat::Tuple(v) => {
                let n = match self.kind(t) {
                    TyKind::Tuple(x) => self.u.tcx.tys.list(x).len(),
                    _ => 0,
                };
                let idx = seq_indices(ast, ast.list(*v), n);
                for (pi, fi) in idx {
                    let (fp, ft) = self.project(place, t, 0, fi);
                    self.bind_pat_field(ast.list(*v)[pi], &fp, ft, 0, fi);
                }
            }
            Pat::TupleStruct(r) => {
                let fields = ast.list(ast.row(*r).fields);
                let vi = self.variant_of_pat(p);
                let n = self.variant_len(t, vi);
                let idx = seq_indices(ast, fields, n);
                for (pi, fi) in idx {
                    let (fp, ft) = self.project(place, t, vi, fi);
                    self.bind_pat_field(fields[pi], &fp, ft, vi, fi);
                }
            }
            Pat::Struct(r) => {
                let vi = self.variant_of_pat(p);
                for fp in ast.list(ast.row(*r).fields()) {
                    let fname = { let tx = self.ident_text(fp.name); match crate::ast::tuple_index(tx).ok_or(()) { Ok(n) => n | 0x8000_0000, Err(_) => self.u.prog.syms.get(tx).unwrap_or(u32::MAX) } };
                    if let Some(fi) = self.field_index(t, vi, fname) {
                        let (pl, ft) = self.project(place, t, vi, fi);
                        self.bind_pat_field(fp.pat, &pl, ft, vi, fi);
                    }
                }
            }
            Pat::Slice(v) => {
                let v = ast.list(*v).to_vec();
                let sp = match self.slice_pat(&v, place, t) {
                    Some(x) => x,
                    None => return,
                };
                // moving array elements out by pattern: a fixed-length array tracks each
                // element (rustc move paths of constant indices); a slice / `x @ ..` part, the
                // whole owner
                let fixed = matches!(self.kind_ref(t), TyKind::Array(..)) && sp.len.is_none();
                let base_path = if fixed { self.pat_path.clone() } else { None };
                self.pat_path = None;
                for (i, x) in v.iter().enumerate() {
                    if Some(i) == sp.rest {
                        if let Pat::Ident { by_ref, .. } = ast.pat(*x) {
                            let (pl, st) = self.slice_pat_rest(&sp, v.len());
                            self.pat_path = None;
                            // `x @ ..` of a fixed-length array moves the elements it covers, each
                            // its own move path (rustc subslice move paths): the others still drop
                            let by_value = !*by_ref && !self.b.pat_bind_ref.contains_key(&x.0) && self.needs_drop_glue(sp.elem);
                            match (&base_path, by_value) {
                                (Some(bp), true) => {
                                    let after = v.len() - i - 1;
                                    let mut mvs = Vec::new();
                                    for idx in i..(sp.n as usize - after) {
                                        let mut p2 = bp.clone();
                                        p2.push((ARRAY_STEP, idx as u32));
                                        match self.match_root {
                                            Some(MatchRoot::Local(r)) => mvs.push(PendingMove::Field(r, p2)),
                                            Some(MatchRoot::Temp(f)) => mvs.push(PendingMove::TempPart(f, p2)),
                                            None => {}
                                        }
                                    }
                                    for mv in mvs {
                                        match &mut self.defer_moves {
                                            Some(dv) => dv.push(mv),
                                            None => self.do_move(mv),
                                        }
                                    }
                                    let saved_root = self.match_root.take();
                                    self.bind_pat_place(*x, &pl, st);
                                    self.match_root = saved_root;
                                }
                                _ => self.bind_pat_place(*x, &pl, st),
                            }
                        }
                        continue;
                    }
                    let pl = self.slice_pat_elem(&sp, v.len(), i);
                    self.pat_path = base_path.clone().map(|mut p| {
                        let idx = match sp.rest {
                            Some(r) if i > r => sp.n as usize - (v.len() - i),
                            _ => i,
                        };
                        p.push((ARRAY_STEP, idx as u32));
                        p
                    });
                    self.bind_pat_place(*x, &pl, sp.elem);
                }
            }
            Pat::Or(alts) if self.or_force.contains_key(&p.0) => {
                let k = self.or_force[&p.0];
                let a = ast.list(*alts)[k];
                self.bind_pat_place(a, place, t);
            }
            Pat::Or(alts) => {
                // bind the alternative that matched (rustc: each alternative binds the same names)
                let alts = alts.clone();
                let mut bound = Vec::new();
                self.pat_binding_locals(p, &mut bound);
                if bound.is_empty() {
                    return;
                }
                let sel = match self.or_sel.get(&p.0) {
                    Some(r) => *r,
                    None => {
                        // irrefutable position (`let (Ok(x) | Err(x)) = r;`): find the alternative now
                        let none = self.f.block();
                        let go = self.f.block();
                        self.test_pat(p, place, t, none);
                        self.goto(go);
                        self.switch(none);
                        self.term(Term::Unreachable);
                        self.switch(go);
                        self.or_sel[&p.0]
                    }
                };
                // the bound locals get their storage here, before the branches (a slot address
                // made in one alternative's block would not dominate the others)
                let mut lis = Vec::new();
                self.pat_binding_locals(ast.list(alts)[0], &mut lis);
                for li in lis {
                    self.local_place(li);
                }
                let join = self.f.block();
                for (i, a) in ast.list(alts).iter().enumerate() {
                    if i + 1 < alts.len() {
                        let k = self.iconst(i as i64);
                        let c = self.icmp(Cond::Eq, false, sel, k);
                        let yes = self.f.block();
                        let no = self.f.block();
                        self.term(Term::Branch(c, yes, no));
                        self.switch(yes);
                        self.bind_pat_place(*a, place, t);
                        self.goto(join);
                        self.switch(no);
                    } else {
                        self.bind_pat_place(*a, place, t);
                        self.goto(join);
                    }
                }
                self.switch(join);
            }
            Pat::Mac(_) => {}
        }
    }

    /// Binds pattern `p` to the value `v: t` kept as a temporary of scope `scope`: what the pattern
    /// does not move out of it drops when that scope ends (per part).
    pub(super) fn bind_pat_owned(&mut self, p: PatId, v: Val, t: TyId, scope: usize) {
        let place = self.val_to_place(v);
        let a = self.place_addr(&place, t);
        let f = self.f.vreg(Cls::I);
        self.entry_inits.push(Inst::Iconst(f, 0));
        self.emit(Inst::Iconst(f, 1));
        let saved = (self.match_root, self.pat_path.take());
        self.match_root = Some(MatchRoot::Temp(f));
        self.pat_path = Some(Vec::new());
        // the argument is a variable declared before the pattern's bindings: it drops after them
        let pos = self.scopes.get(scope).map_or(0, |s| s.len());
        self.bind_pat_place(p, &Place::Mem(a, 0), t);
        self.match_root = saved.0;
        self.pat_path = saved.1;
        if scope < self.scope_temps.len() {
            self.push_scope_temp_at(scope, (a, t, Some(f)), pos);
        }
    }

    /// Does pattern `p` move a value that needs dropping out of what it matches (a by-value
    /// binding of such a type)? Without one, a place is only read / borrowed, never consumed.
    pub(super) fn pat_moves_droppable(&mut self, p: PatId) -> bool {
        let ast = self.ast();
        match ast.pat(p).clone() {
            Pat::Ident { by_ref, sub, .. } => {
                let mut moves = false;
                if !by_ref && !self.b.pat_bind_ref.contains_key(&p.0) && !self.b.pat_res.contains_key(&p.0) {
                    if let Some(&li) = self.b.pat_local.get(&p.0) {
                        let lt = self.monomorphize(self.b.locals[li as usize].ty);
                        moves = self.needs_drop_glue(lt);
                    }
                }
                moves || sub.map_or(false, |x| self.pat_moves_droppable(x))
            }
            Pat::TupleStruct(r) => ast.list(ast.row(r).fields).iter().any(|x| self.pat_moves_droppable(*x)),
            Pat::Tuple(v) | Pat::Slice(v) | Pat::Or(v) => ast.list(v).iter().any(|x| self.pat_moves_droppable(*x)),
            Pat::Struct(r) => ast.list(ast.row(r).fields()).iter().any(|f| self.pat_moves_droppable(f.pat)),
            Pat::Ref(_, x) | Pat::Paren(x) | Pat::Box(x) => self.pat_moves_droppable(x),
            _ => false,
        }
    }

    /// Does pattern `p` bind anything by mutable reference (`ref mut x` or binding mode)?
    pub(super) fn pat_binds_mut_ref(&self, p: PatId) -> bool {
        let ast = self.ast();
        match ast.pat(p) {
            Pat::Ident { by_ref, mutbl, sub, .. } => {
                (*by_ref && *mutbl) || self.b.pat_bind_ref.get(&p.0) == Some(&2) || sub.map_or(false, |x| self.pat_binds_mut_ref(x))
            }
            Pat::TupleStruct(r) => ast.list(ast.row(*r).fields).iter().any(|x| self.pat_binds_mut_ref(*x)),
            Pat::Tuple(v) | Pat::Slice(v) | Pat::Or(v) => ast.list(*v).iter().any(|x| self.pat_binds_mut_ref(*x)),
            Pat::Struct(r) => ast.list(ast.row(*r).fields()).iter().any(|f| self.pat_binds_mut_ref(f.pat)),
            Pat::Ref(_, x) | Pat::Paren(x) | Pat::Box(x) => self.pat_binds_mut_ref(*x),
            _ => false,
        }
    }

    /// Does pattern `p` bind anything by reference (`ref x`, or by the default binding mode)?
    pub(super) fn pat_binds_by_ref(&self, p: PatId) -> bool {
        let mut lis = Vec::new();
        self.pat_binding_locals(p, &mut lis);
        let ast = self.ast();
        let mut found = false;
        fn walk(s: &Lcx, ast: &Ast, p: PatId, found: &mut bool) {
            match ast.pat(p) {
                Pat::Ident { by_ref, sub, .. } => {
                    if *by_ref || s.b.pat_bind_ref.contains_key(&p.0) {
                        *found = true;
                    }
                    if let Some(x) = &sub.get() {
                        walk(s, ast, *x, found);
                    }
                }
                Pat::TupleStruct(r) => for x in ast.list(ast.row(*r).fields) { walk(s, ast, *x, found); },
                Pat::Tuple(v) | Pat::Slice(v) | Pat::Or(v) => {
                    for x in ast.list(*v) {
                        walk(s, ast, *x, found);
                    }
                }
                Pat::Struct(r) => {
                    for f in ast.list(ast.row(*r).fields()) {
                        walk(s, ast, f.pat, found);
                    }
                }
                Pat::Ref(_, x) | Pat::Paren(x) | Pat::Box(x) => walk(s, ast, *x, found),
                _ => {}
            }
        }
        let _ = lis;
        walk(self, ast, p, &mut found);
        found
    }

    /// Elements of a tuple / array type (types and their places in `pl`), primitives only.
    pub(super) fn prim_elems(&mut self, pl: &Place, t: TyId) -> Option<Vec<(Place, TyId)>> {
        let is_prim = |k: &TyKind| matches!(k, TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char);
        match self.kind(t) {
            TyKind::Tuple(v) => {
                let mut out = Vec::new();
                for i in 0..self.u.tcx.tys.list(v).len() {
                    if !is_prim(&self.kind(self.u.tcx.tys.list(v)[i])) {
                        return None;
                    }
                    out.push(self.project(pl, t, 0, i as u32));
                }
                Some(out)
            }
            TyKind::Array(e, n) if is_prim(&self.kind(e)) && n.try_to_target_usize(&self.u.tcx.tys).is_some_and(|n| n <= 64) => {
                let n = n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length");
                let l = self.layout(e);
                let stride = crate::layout::round_up(l.size, l.align);
                let base = self.place_addr(pl, t);
                let mut out = Vec::new();
                for i in 0..n as u32 {
                    let a = self.addr_add(base, (i * stride) as i32);
                    out.push((Place::Mem(a, 0), e));
                }
                Some(out)
            }
            _ => None,
        }
    }

    /// Locals bound by pattern `p` (in pattern order).
    pub(super) fn pat_binding_locals(&self, p: PatId, out: &mut Vec<u32>) {
        let ast = self.ast();
        match ast.pat(p) {
            Pat::Ident { sub, .. } => {
                if let Some(&li) = self.b.pat_local.get(&p.0) {
                    if !self.b.pat_res.contains_key(&p.0) {
                        out.push(li);
                    }
                }
                if let Some(s) = &sub.get() {
                    self.pat_binding_locals(*s, out);
                }
            }
            Pat::TupleStruct(r) => for x in ast.list(ast.row(*r).fields) { self.pat_binding_locals(*x, out); },
            Pat::Tuple(v) | Pat::Slice(v) | Pat::Or(v) => {
                for x in ast.list(*v) {
                    self.pat_binding_locals(*x, out);
                }
            }
            Pat::Struct(r) => {
                for f in ast.list(ast.row(*r).fields()) {
                    self.pat_binding_locals(f.pat, out);
                }
            }
            Pat::Ref(_, x) | Pat::Paren(x) | Pat::Box(x) => self.pat_binding_locals(*x, out),
            _ => {}
        }
    }

    /// The parts of a place matched by a slice pattern: element base address, dynamic
    /// length (slices) or constant length (arrays), element type and stride.
    pub(super) fn slice_pat(&mut self, v: &[PatId], place: &Place, t: TyId) -> Option<SlicePat> {
        let ast = self.ast();
        let rest = v.iter().position(|x| crate::typeck::is_rest_pat(ast, *x));
        let fixed = v.len() - rest.is_some() as usize;
        let (elem, base, len, n) = match self.kind(t) {
            TyKind::Array(e, n) => {
                let n = n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length");
                let a = self.place_addr(place, t);
                (e, a, None, n)
            }
            TyKind::Slice(e) => match place {
                Place::Regs(r) if r.len() == 2 => (e, r[0], Some(r[1]), 0),
                _ => {
                    self.err(self.pos, "internal error: slice place without a length".to_string());
                    return None;
                }
            },
            _ => return None,
        };
        let el = self.layout(elem);
        let stride = crate::layout::round_up(el.size, el.align);
        Some(SlicePat { base, len, n, elem, stride, rest, fixed })
    }

    /// Place of pattern `i` (of `count`) of a slice pattern.
    pub(super) fn slice_pat_elem(&mut self, sp: &SlicePat, count: usize, i: usize) -> Place {
        let before = match sp.rest {
            Some(r) => i < r,
            None => true,
        };
        if before {
            return Place::Mem(sp.base, (i as u32 * sp.stride) as i32);
        }
        // after the rest: element (len - (count - i))
        let from_end = (count - i) as u64;
        match sp.len {
            None => Place::Mem(sp.base, ((sp.n.saturating_sub(from_end)) as u32 * sp.stride) as i32),
            Some(len) => {
                let k = self.iconst(from_end as i64);
                let idx = self.ibin(IOp::Sub, false, len, k);
                let s = self.iconst(sp.stride as i64);
                let off = self.ibin(IOp::Mul, false, idx, s);
                let a = self.ibin(IOp::Add, false, sp.base, off);
                Place::Mem(a, 0)
            }
        }
    }

    /// Place and type of the `name @ ..` part of a slice pattern.
    pub(super) fn slice_pat_rest(&mut self, sp: &SlicePat, count: usize) -> (Place, TyId) {
        let r = sp.rest.unwrap_or(0);
        let after = (count - r - 1) as u64;
        let off = (r as u32 * sp.stride) as i32;
        match sp.len {
            None => {
                let m = sp.n.saturating_sub(sp.fixed as u64);
                let t = self.u.tcx.tys.intern(TyKind::Array(sp.elem, self.u.tcx.tys.const_usize(m)));
                (Place::Mem(sp.base, off), t)
            }
            Some(len) => {
                let a = self.addr_add(sp.base, off);
                let k = self.iconst((r as u64 + after) as i64);
                let l = self.ibin(IOp::Sub, false, len, k);
                let t = self.u.tcx.tys.intern(TyKind::Slice(sp.elem));
                (Place::Regs(vec![a, l]), t)
            }
        }
    }

    pub(super) fn ident_text(&self, id: Ident) -> &'a str {
        let f = &self.u.prog.files[self.b.file as usize];
        let p: *const crate::parser::ParsedFile = &**f;
        let f = unsafe { &*p };
        f.text(id)
    }

    pub(super) fn variant_of_pat(&self, p: PatId) -> u32 {
        match self.b.pat_res.get(&p.0) {
            Some(Res::Def(d)) => {
                let def = self.u.prog.def(*d);
                if def.kind == DefKind::Variant {
                    def.sub
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    pub(super) fn variant_len(&self, t: TyId, vi: u32) -> usize {
        if let TyKind::Adt(d, _, _) = self.u.tcx.tys.kind(t) {
            if let Some(a) = self.u.tcx.adts.get(d) {
                return a.variants.get(vi as usize).map_or(0, |v| v.fields.len());
            }
        }
        0
    }

    pub(super) fn field_index(&self, t: TyId, vi: u32, name: u32) -> Option<u32> {
        if let TyKind::Adt(d, _, _) = self.u.tcx.tys.kind(t) {
            if let Some(a) = self.u.tcx.adts.get(d) {
                let v = a.variants.get(vi as usize)?;
                for (i, f) in v.fields.iter().enumerate() {
                    if f.name == name {
                        return Some(i as u32);
                    }
                }
            }
        }
        None
    }

    /// Emits the test of a refutable pattern: falls through on match, jumps to `fail` otherwise.
    /// Match ergonomics: the place a pattern matches after peeling its recorded references.
    pub(super) fn pat_deref(&mut self, p: PatId, place: &Place, t: TyId) -> (Place, TyId) {
        let n = match self.b.pat_derefs.get(&p.0) {
            Some(n) => *n,
            None => return (place.clone(), t),
        };
        let mut pl = place.clone();
        let mut pt = t;
        for _ in 0..n {
            let inner = match self.kind(pt) {
                TyKind::Ref(_, i, _) => i,
                _ => break,
            };
            let v = self.read_place(&pl, pt);
            let r = self.to_leaves(v, pt);
            pl = if self.unsized_ty(inner) { Place::Regs(r) } else { Place::Mem(r[0], 0) };
            pt = inner;
        }
        (pl, pt)
    }

    pub(super) fn test_pat(&mut self, p: PatId, place: &Place, t: TyId, fail: u32) {
        let ast = self.ast();
        let (pd, td) = self.pat_deref(p, place, t);
        let (place, t) = (&pd, td);
        match ast.pat(p) {
            Pat::Wild | Pat::Rest => {}
            Pat::Ident { sub, .. } => {
                if let Some(Res::Def(d)) = self.b.pat_res.get(&p.0).copied() {
                    self.test_def_pat(p, d, place, t, fail);
                }
                if let Some(s) = &sub.get() {
                    self.test_pat(*s, place, t, fail);
                }
            }
            Pat::Path(_) => {
                if let Some(Res::Def(d)) = self.b.pat_res.get(&p.0).copied() {
                    self.test_def_pat(p, d, place, t, fail);
                }
            }
            Pat::Paren(x) | Pat::Box(x) => self.test_pat(*x, place, t, fail),
            Pat::Lit(e) => {
                let v = self.read_place(place, t);
                let lv = self.lower_expr_coerced(*e, t);
                let c = self.eq_vals(v, lv, t);
                let ok = self.f.block();
                self.term(Term::Branch(c, ok, fail));
                self.switch(ok);
            }
            Pat::Range(a, b, incl) => {
                let v = self.read_place(place, t);
                let v = self.to_leaves(v, t);
                let fl = matches!(self.kind_ref(t), TyKind::Float(_));
                let signed = self.int_ty(t).signed;
                let f64_ = self.is_f64(t);
                if let Some(a) = &a.get() {
                    let av = self.lower_expr(*a);
                    let av = self.to_leaves(av, t);
                    let c = self.f.vreg(Cls::I);
                    if fl {
                        self.emit(Inst::FCmp(Cond::Ge, f64_, c, v[0], av[0]));
                    } else {
                        self.emit(Inst::ICmp(Cond::Ge, signed, c, v[0], av[0]));
                    }
                    let ok = self.f.block();
                    self.term(Term::Branch(c, ok, fail));
                    self.switch(ok);
                }
                if let Some(b) = &b.get() {
                    let bv = self.lower_expr(*b);
                    let bv = self.to_leaves(bv, t);
                    let c = self.f.vreg(Cls::I);
                    let cond = if *incl { Cond::Le } else { Cond::Lt };
                    if fl {
                        self.emit(Inst::FCmp(cond, f64_, c, v[0], bv[0]));
                    } else {
                        self.emit(Inst::ICmp(cond, signed, c, v[0], bv[0]));
                    }
                    let ok = self.f.block();
                    self.term(Term::Branch(c, ok, fail));
                    self.switch(ok);
                }
            }
            Pat::Tuple(v) => {
                let n = match self.kind(t) {
                    TyKind::Tuple(x) => self.u.tcx.tys.list(x).len(),
                    _ => 0,
                };
                let idx = seq_indices(ast, ast.list(*v), n);
                for (pi, fi) in idx {
                    let (fp, ft) = self.project(place, t, 0, fi);
                    self.test_pat(ast.list(*v)[pi], &fp, ft, fail);
                }
            }
            Pat::TupleStruct(r) => {
                let fields = ast.list(ast.row(*r).fields);
                let vi = self.variant_of_pat(p);
                self.test_variant(p, place, t, fail);
                let n = self.variant_len(t, vi);
                let idx = seq_indices(ast, fields, n);
                for (pi, fi) in idx {
                    let (fp, ft) = self.project(place, t, vi, fi);
                    self.test_pat(fields[pi], &fp, ft, fail);
                }
            }
            Pat::Struct(r) => {
                let vi = self.variant_of_pat(p);
                self.test_variant(p, place, t, fail);
                for fp in ast.list(ast.row(*r).fields()) {
                    let fname = { let tx = self.ident_text(fp.name); match crate::ast::tuple_index(tx).ok_or(()) { Ok(n) => n | 0x8000_0000, Err(_) => self.u.prog.syms.get(tx).unwrap_or(u32::MAX) } };
                    if let Some(fi) = self.field_index(t, vi, fname) {
                        let (pl, ft) = self.project(place, t, vi, fi);
                        self.test_pat(fp.pat, &pl, ft, fail);
                    }
                }
            }
            Pat::Ref(_, x) => {
                let inner = match self.kind(t) {
                    TyKind::Ref(_, i, _) => i,
                    _ => t,
                };
                let ptr = self.read_place(place, t);
                let ptr = self.to_leaves(ptr, t);
                if !ptr.is_empty() {
                    let pl = if self.unsized_ty(inner) { Place::Regs(ptr) } else { Place::Mem(ptr[0], 0) };
                    self.test_pat(*x, &pl, inner, fail);
                }
            }
            Pat::Or(alts) if self.or_force.contains_key(&p.0) => {
                let k = self.or_force[&p.0];
                let a = ast.list(*alts)[k];
                self.test_pat(a, place, t, fail);
            }
            Pat::Or(alts) => {
                let ok = self.f.block();
                // which alternative matched is only needed to bind its names
                let mut bound = Vec::new();
                self.pat_binding_locals(p, &mut bound);
                let sel = match self.or_sel.get(&p.0) {
                    Some(r) => Some(*r),
                    None if bound.is_empty() => None,
                    None => {
                        let r = self.f.vreg(Cls::I);
                        self.or_sel.insert(p.0, r);
                        Some(r)
                    }
                };
                for (i, a) in ast.list(*alts).iter().enumerate() {
                    let next = if i + 1 == alts.len() { fail } else { self.f.block() };
                    self.test_pat(*a, place, t, next);
                    if let Some(sel) = sel {
                        self.emit(Inst::Iconst(sel, i as i64));
                    }
                    self.goto(ok);
                    if i + 1 < alts.len() {
                        self.switch(next);
                    }
                }
                self.switch(ok);
            }
            Pat::Slice(v) => {
                let v = ast.list(*v).to_vec();
                let sp = match self.slice_pat(&v, place, t) {
                    Some(x) => x,
                    None => return,
                };
                if let Some(len) = sp.len {
                    // length test: exactly the patterns, or at least them with a rest
                    let k = self.iconst(sp.fixed as i64);
                    let c = self.icmp(if sp.rest.is_some() { Cond::Ge } else { Cond::Eq }, false, len, k);
                    let ok = self.f.block();
                    self.term(Term::Branch(c, ok, fail));
                    self.switch(ok);
                }
                for (i, x) in v.iter().enumerate() {
                    if Some(i) == sp.rest {
                        continue;
                    }
                    let pl = self.slice_pat_elem(&sp, v.len(), i);
                    self.test_pat(*x, &pl, sp.elem, fail);
                }
            }
            Pat::Mac(_) => {
                self.err(self.pos, "macro in pattern position is not supported".to_string());
            }
        }
    }

    pub(super) fn test_def_pat(&mut self, p: PatId, d: DefId, place: &Place, t: TyId, fail: u32) {
        let k = self.u.prog.def(d).kind;
        match k {
            DefKind::Variant => {
                let vi = self.u.prog.def(d).sub;
                self.test_tag(place, t, vi, fail);
            }
            DefKind::Const | DefKind::AssocConst => {
                // a constant pattern matches structurally, by its value (rustc const_to_pat):
                // variants, fields and pointees of the evaluated constant, read at compile time
                let args = self.b.res_args.get(&(p.0 | crate::typeck::PAT_KEY)).copied().unwrap_or_default();
                let args = self.mono_list(args);
                match self.u.const_addr_shared(d, args.clone()) {
                    Some(addr) => {
                        let cs = self.u.data_sym(addr);
                        self.test_const_value(place, t, addr, Some(cs), fail, 0)
                    }
                    None => {
                        let e = self.const_use_error(d, &args);
                        self.err(self.pos, e);
                    }
                }
            }
            _ => {}
        }
    }

    /// Jumps to `fail` unless the value at `place: t` equals the constant value at host address
    /// `c` (field by field; references compare their pointees, str/slices their contents).
    /// `cs` is the same address as a symbol (syms.rs) when known: integers, tags and lengths are
    /// read at compile time from `c`; a pointer value the test compares comes from `cs` (its
    /// symbol, or a load from the constant at run time), never as a bare number.
    pub(super) fn test_const_value(&mut self, place: &Place, t: TyId, c: u64, cs: Option<relax_backend::rir::Sym>, fail: u32, depth: u32) {
        if depth > 32 {
            return;
        }
        let k = self.kind(t);
        let branch = |s: &mut Self, cond: VReg| {
            let ok = s.f.block();
            s.term(Term::Branch(cond, ok, fail));
            s.switch(ok);
        };
        match k {
            TyKind::Int(_) | TyKind::Bool | TyKind::Char | TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::Float(_) => {
                let l = self.layout(t);
                let leaves = match &l.leaves {
                    Some(v) => v,
                    None => return self.err(self.pos, "a scalar constant pattern has no scalar layout".to_string()),
                };
                let mut constant = Vec::with_capacity(leaves.len());
                for &lf in leaves {
                    let cv = if matches!(k, TyKind::Ptr(..) | TyKind::FnPtr(..)) {
                        match self.const_ptr_val(cs, lf.off) {
                            Some(v) => v,
                            None => return self.err(self.pos, "a pointer in a constant pattern whose target Relax cannot name".to_string()),
                        }
                    } else {
                        let raw = unsafe { read_raw(c + lf.off as u64, lf.mem) };
                        self.const_leaf(raw, lf)
                    };
                    constant.push(cv);
                }
                let v = self.read_place(place, t);
                let r = self.eq_vals(v, Val::L(constant), t);
                branch(self, r);
            }
            TyKind::Ref(_, inner, _) => {
                let unsized_ = self.unsized_ty(inner);
                // pointer-sized words (a wasm32 word holds the window offset: syms::read_ptr)
                let pb = self.pb() as u64;
                let pm = self.pmem();
                let cp = crate::syms::read_ptr(self.u, c);
                let cps = cs.and_then(|s| match crate::syms::read_leaf(self.u, s, pm) {
                    relax_backend::passes::RoRead::Ptr(p) => Some(p),
                    _ => None,
                });
                match self.kind(inner) {
                    TyKind::Str => {
                        let cl = unsafe { read_raw(c + pb, pm) };
                        let v = self.read_place(place, t);
                        let a = match self.const_ptr_val(cs, 0) {
                            Some(a) => a,
                            None => return self.err(self.pos, "a string constant pattern whose bytes Relax cannot name".to_string()),
                        };
                        let l = self.iconst(cl as i64);
                        let r = self.eq_vals(v, Val::L(vec![a, l]), t);
                        branch(self, r);
                    }
                    TyKind::Slice(el) => {
                        let cl = unsafe { read_raw(c + pb, pm) };
                        let v = self.read_place(place, t);
                        let v = self.to_leaves(v, t);
                        let n = self.iconst(cl as i64);
                        let same = self.f.vreg(Cls::I);
                        self.emit(Inst::ICmp(Cond::Eq, false, same, v[1], n));
                        branch(self, same);
                        let es = {
                            let l = self.layout(el);
                            crate::layout::round_up(l.size, l.align)
                        };
                        for i in 0..cl.min(4096) {
                            let a = self.addr_add(v[0], (i as u32 * es) as i32);
                            self.test_const_value(&Place::Mem(a, 0), el, cp + i * es as u64, cps.map(|p| p.plus((i * es as u64) as i64)), fail, depth + 1);
                        }
                    }
                    _ if unsized_ => {}
                    _ => {
                        let v = self.read_place(place, t);
                        let v = self.to_leaves(v, t);
                        self.test_const_value(&Place::Mem(v[0], 0), inner, cp, cps, fail, depth + 1);
                    }
                }
            }
            TyKind::Tuple(v) => {
                let l = self.layout(t);
                for i in 0..self.u.tcx.tys.list(v).len() {
                    let (fp, ft) = self.project(place, t, 0, i as u32);
                    self.test_const_value(&fp, ft, c + l.fields[i] as u64, cs.map(|s| s.plus(l.fields[i] as i64)), fail, depth + 1);
                }
            }
            TyKind::Array(el, n) => {
                let n = n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length");
                let es = {
                    let l = self.layout(el);
                    crate::layout::round_up(l.size, l.align)
                };
                let base = self.place_addr(place, t);
                for i in 0..n.min(4096) {
                    let a = self.addr_add(base, (i as u32 * es) as i32);
                    self.test_const_value(&Place::Mem(a, 0), el, c + i * es as u64, cs.map(|s| s.plus((i * es as u64) as i64)), fail, depth + 1);
                }
            }
            TyKind::Adt(d, _, _) => {
                let adt = match self.u.tcx.adts.get(&d) {
                    Some(a) => a,
                    None => return,
                };
                let l = self.layout(t);
                let vi = if adt.is_enum {
                    let raw = match l.tag {
                        Some((toff, tmem)) => {
                            let raw = unsafe { read_raw(c + toff as u64, tmem) };
                            match tmem {
                                Mem::Int(1, true) => raw as u8 as i8 as i128,
                                Mem::Int(2, true) => raw as u16 as i16 as i128,
                                Mem::Int(4, true) => raw as u32 as i32 as i128,
                                Mem::Int(8, true) => raw as i64 as i128,
                                _ => raw as i128,
                            }
                        }
                        None => 0,
                    };
                    let Some(disc) = decode_tag_const(self.u, raw, &l, &adt) else { return; };
                    match adt.discriminants(&self.u.tcx, &self.u.prog).iter().position(|(_, v)| v.signed_value() == disc) {
                        Some(i) => i as u32,
                        None => return,
                    }
                } else {
                    0
                };
                if adt.is_union {
                    return;
                }
                self.test_tag(place, t, vi, fail);
                let nf = adt.variants[vi as usize].fields.len();
                for fi in 0..nf {
                    let off = if adt.is_enum { l.variant_fields[vi as usize][fi] } else { l.fields[fi] };
                    let (fp, ft) = self.project(place, t, vi, fi as u32);
                    self.test_const_value(&fp, ft, c + off as u64, cs.map(|s| s.plus(off as i64)), fail, depth + 1);
                }
            }
            _ => {}
        }
    }

    /// Resolved variant identity, as in rustc_ast_lowering/src/lib.rs:2895.
    pub(super) fn variant_index(&self, t: TyId, item: LangItem) -> u32 {
        if let TyKind::Adt(d, _, _) = self.kind(t) {
            if let Some(adt) = self.u.tcx.adts.get(&d) {
                for (i, v) in adt.variants.iter().enumerate() {
                    if self.u.tcx.lang_items.get(item) == Some(v.def) {
                        return i as u32;
                    }
                }
            }
        }
        0
    }
}
