// ported from N:rustc_borrowck/src/implied_bounds.rs @8d1a764
use crate::program::Program;
use crate::types::{AliasTy, AliasTyKind};
use crate::tcx::{outlives::OutlivesPredicate, Tcx};
use crate::types::{RegionId, RegionKind, TyId, TyKind};

#[derive(Clone, Debug, Default)]
pub struct ImpliedBounds {
    pub outlives: Vec<(RegionId, RegionId)>,
    /// How many leading `outlives` are the param-env's region-outlives clauses (rustc inserts those
    /// into the universal region relations before the regions themselves, the implied ones after).
    pub explicit_outlives: usize,
    /// Generic and alias subjects are retained as types, not flattened slots.
    pub type_outlives: Vec<(TyId, RegionId)>,
    pub obligations: Vec<OutlivesPredicate>,
    /// `inferred_outlives_of` per ADT, in terms of its identity parameters (computed on demand).
    inferred: crate::fxhash::HashMap<crate::program::DefId, Vec<OutlivesPredicate>>,
    /// `inferred_outlives_of` of the component being solved: its members' current sets
    provisional: crate::fxhash::HashMap<crate::program::DefId, Vec<OutlivesPredicate>>,
}

impl ImpliedBounds {
    pub fn create(
        tcx: &Tcx, prog: &Program,
        predicates: &[OutlivesPredicate],
        raw: &[TyId],
        normalized: &[TyId],
        obligations: Vec<OutlivesPredicate>,
    ) -> Self {
        let mut result = Self {
            obligations,
            ..Self::default()
        };
        for p in predicates.iter().filter(|p| matches!(p, OutlivesPredicate::Region(..))) {
            result.assume(tcx, *p);
        }
        result.explicit_outlives = result.outlives.len();
        for p in predicates.iter().filter(|p| matches!(p, OutlivesPredicate::Type(..))) {
            result.assume(tcx, *p);
        }
        for i in 0..raw.len().max(normalized.len()) {
            let work = raw.get(i).into_iter().chain(normalized.get(i)).copied().collect();
            result.implied_wf_args(tcx,prog,work);
        }
        // Relation insertion order determines nightly's SCC representatives.
        let mut seen = crate::fxhash::HashSet::default();
        let explicit = result.explicit_outlives;
        let mut index = 0;
        let mut kept_explicit = 0;
        result.outlives.retain(|p| { let keep = seen.insert(*p); if keep && index < explicit { kept_explicit += 1; } index += 1; keep });
        result.explicit_outlives = kept_explicit;
        let mut seen = crate::fxhash::HashSet::default();
        result.type_outlives.retain(|p| seen.insert(*p));
        result
    }

    pub fn assume(&mut self, tcx: &Tcx, predicate: OutlivesPredicate) {
        match predicate {
            OutlivesPredicate::Region(a, b) => {
                if free(tcx, a) && free(tcx, b) {
                    self.outlives.push((a, b));
                }
            }
            OutlivesPredicate::Type(t, r) => {
                if free(tcx, r) {
                    self.components(tcx, t, r);
                }
            }
        }
    }

    fn components(&mut self, tcx: &Tcx, t: TyId, r: RegionId) {
        match tcx.tys.kind(t) {
            TyKind::Param(_) => self.type_outlives.push((t,r)),
            TyKind::Alias(..) => {
                // EscapingAlias components imply no bounds (nightly #25860).
                if !tcx.tys.has_vars_bound_at_or_above(t,0) { self.type_outlives.push((t,r)); }
            }
            TyKind::Ref(_, t, a) => {
                self.assume(tcx, OutlivesPredicate::Region(*a, r));
                self.components(tcx, *t, r);
            }
            TyKind::Adt(_, ts, rs) => {
                for a in tcx.tys.region_args(*rs).iter() {
                    self.assume(tcx, OutlivesPredicate::Region(*a, r));
                }
                for t in tcx.tys.list(*ts) {
                    self.components(tcx, *t, r);
                }
            }
            TyKind::FnDef(_, ts, _) => {
                // #70917: shallow lifetime arguments of function items do not count.
                for t in tcx.tys.list(*ts) { self.components(tcx,*t,r); }
            }
            TyKind::FnPtr(ts,out,_,_) => {
                for t in tcx.tys.list(*ts).iter().chain([out]) { self.components(tcx,*t,r); }
            }
            TyKind::Tuple(ts) => {
                for t in tcx.tys.list(*ts) {
                    self.components(tcx, *t, r);
                }
            }
            TyKind::Array(t, _) | TyKind::Slice(t) | TyKind::Ptr(_, t) => {
                self.components(tcx, *t, r)
            }
            TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty: upvars, .. }) => self.components(tcx, *upvars, r),
            TyKind::Dyn(_, ts, bindings, rs, a, _, _) => {
                for t in tcx.tys.list(*ts) { self.components(tcx,*t,r); }
                for (_,t,_) in tcx.tys.list(*bindings) { self.components(tcx,*t,r); }
                for a in tcx.tys.region_args(*rs).iter().chain([a]) {
                    self.assume(tcx,OutlivesPredicate::Region(*a,r));
                }
            }
            _ => {}
        }
    }

    /// `inferred_outlives_of`: the outlives requirements the fields of `def` put on its own parameters.
    pub fn inferred_outlives(tcx: &Tcx, prog: &Program, def: crate::program::DefId) -> Vec<OutlivesPredicate> {
        Self::default().inferred_outlives_of(tcx, prog, def, &mut vec![])
    }
    fn implied(&mut self, tcx: &Tcx, prog: &Program, t: TyId) {
        self.implied_wf_args(tcx,prog,vec![t]);
    }
    fn implied_wf_args(&mut self, tcx: &Tcx, prog: &Program, mut wf_args: Vec<TyId>) {
        let mut checked_wf_args = crate::fxhash::HashSet::default();
        while let Some(t) = wf_args.pop() {
            if !checked_wf_args.insert(t) { continue; }
            self.implied_wf_arg(tcx,prog,t,&mut wf_args);
        }
    }
    // Concrete WF obligations from Relax's collected RegionContract. Trait
    // selection and normalization-generated obligations are supplied by C2.
    fn implied_wf_arg(&mut self, tcx: &Tcx, prog: &Program, t: TyId, wf_args: &mut Vec<TyId>) {
        match tcx.tys.kind(t) {
            TyKind::Ref(_, t, r) => {
                if !tcx.tys.has_vars_bound_at_or_above(*t,0) {
                    self.assume(tcx, OutlivesPredicate::Type(*t, *r));
                }
                wf_args.push(*t);
            }
            TyKind::Adt(d, args, rs) => {
                if let Some(adt) = tcx.adts.get(d) {
                    self.nominal(tcx,adt.region_contract(),tcx.tys.list(*args),&tcx.tys.region_args(adt.region_params),*rs);
                    // The ADT is only well-formed where its fields' types are (RFC 2093): `struct S<'a, T>(&'a T)`
                    // implies `T: 'a` wherever an `S<'a, T>` is.
                    let inferred = self.inferred_outlives_of(tcx,prog,*d,&mut vec![]);
                    for p in inferred {
                        let p = instantiate(tcx,p,tcx.tys.list(*args),&tcx.tys.region_args(adt.region_params),&tcx.tys.region_args(*rs));
                        if matches!(p,OutlivesPredicate::Type(t,_) if tcx.tys.has_vars_bound_at_or_above(t,0)) { continue; }
                        self.assume(tcx,p);
                    }
                }
                for t in tcx.tys.list(*args) {
                    wf_args.push(*t);
                }
            }
            TyKind::Tuple(ts) => {
                for t in tcx.tys.list(*ts) {
                    wf_args.push(*t);
                }
            }
            TyKind::Array(t, _) | TyKind::Slice(t) | TyKind::Ptr(_, t) => wf_args.push(*t),
            TyKind::FnPtr(ts,out,_,_) => wf_args.extend(tcx.tys.list(*ts).iter().chain([out]).copied()),
            TyKind::FnDef(d,args,rs) => {
                if let Some(sig) = tcx.fn_item_sig(prog, *d) {
                    let params: Vec<_> = sig.generic_indices().lifetimes.iter()
                        .map(|&i| tcx.tys.intern_region(RegionKind::ReEarlyParam(i))).collect();
                    self.nominal(tcx,sig.region_contract(),tcx.tys.list(*args),&params,*rs);
                    let OutlivesPredicate::Type(output,_) = instantiate(tcx,OutlivesPredicate::Type(sig.ret,RegionId::ERASED),tcx.tys.list(*args),&params,&tcx.tys.region_args(*rs)) else { unreachable!() };
                    wf_args.push(output);
                }
                wf_args.extend(tcx.tys.list(*args));
            }
            // An alias here stayed rigid (the walk gets normalized types): its arguments and where-clauses count.
            TyKind::Alias(_, AliasTy { kind: AliasTyKind::Projection { def_id: d }, args, regions: rs }) => {
                if let Some(contract) = tcx.nominal_region_contracts.get(d) {
                    let params: Vec<_> = contract.regions.iter().map(|p| p.1).collect();
                    self.nominal(tcx,contract,tcx.tys.list(*args),&params,*rs);
                }
                wf_args.extend(tcx.tys.list(*args));
            }
            TyKind::Alias(_, AliasTy { kind: AliasTyKind::Opaque { def_id: d }, args, regions: rs }) => {
                if let Some(decl) = tcx.opaques.get(d) {
                    // The alias's region arguments are the opaque's lifetime parameters by index (the
                    // parent's, then the captured ones); the contract also lists late-bound ones.
                    let params: Vec<_> = if (d.0 as usize) < prog.defs.len() { tcx.generic_indices_of(prog, *d).lifetimes.iter().map(|&i| tcx.tys.intern_region(RegionKind::ReEarlyParam(i))).collect() }
                        else { decl.region_contract.regions.iter().map(|p| p.1).collect() }; // (a fixture's opaque is no program item)
                    self.nominal(tcx,&decl.region_contract,tcx.tys.list(*args),&params,*rs);
                }
                wf_args.extend(tcx.tys.list(*args));
            }
            TyKind::Closure(_, _, crate::types::ClosureArgs { parent_args: owner, tupled_upvars_ty: upvars, .. }) => {
                if let TyKind::FnDef(d,args,rs) = tcx.tys.kind(*owner) {
                    if let Some(sig) = tcx.fn_item_sig(prog, *d) {
                        let params: Vec<_> = sig.generic_indices().lifetimes.iter()
                            .map(|&i| tcx.tys.intern_region(RegionKind::ReEarlyParam(i))).collect();
                        self.nominal(tcx,sig.region_contract(),tcx.tys.list(*args),&params,*rs);
                    }
                }
                wf_args.push(*upvars);
            }
            TyKind::Dyn(d,args,_,rs,r,_,_) => {
                // The projection bounds (the object's own and its supertraits') are well-formed terms:
                // `dyn Foo<'a, T>` with `Foo: Bar<Assoc = &'a T>` implies `T: 'a`.
                if !tcx.tys.has_vars_bound_at_or_above(t,0) && (d.0 as usize) < prog.defs.len() && tcx.tys.list(*args).len() + 1 == tcx.generic_indices_of(prog, *d).types_consts.len() {
                    use crate::next_solver::{ClauseKind, PredicateKind, Term};
                    let mut clauses = tcx.object_predicates(prog, t);
                    if let Some(principal) = clauses.first().cloned() { clauses.extend(tcx.supertraits(prog, principal)); }
                    for p in clauses {
                        if let PredicateKind::Clause(ClauseKind::Projection(pc)) = p.kind {
                            if let Term::Ty(term) = pc.term { if !tcx.tys.has_vars_bound_at_or_above(term,0) { wf_args.push(term); } }
                        }
                    }
                }
                // Object WF: the explicit bound implies each elaborated Self
                // bound. Generic argument WF is deliberately NOT required.
                if !tcx.tys.has_vars_bound_at_or_above(t,0) {
                    if let Some(contract) = tcx.nominal_region_contracts.get(d) {
                        let params: Vec<_> = contract.regions.iter().map(|p| p.1).collect();
                        let mut types = vec![t]; types.extend(tcx.tys.list(*args));
                        for &p in &contract.predicates {
                            if let OutlivesPredicate::Type(subject,_) = p {
                                if tcx.tys.kind(subject) != &TyKind::Param(0) { continue; }
                                if let OutlivesPredicate::Type(_,bound) = instantiate(tcx,p,&types,&params,&tcx.tys.region_args(*rs)) {
                                    self.assume(tcx,OutlivesPredicate::Region(*r,bound));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    /// rustc_hir_analysis/src/outlives/implicit_infer.rs: the outlives predicates the field types of `def`
    /// require, with those of the ADTs they name (`insert_required_predicates_to_be_wf`). rustc iterates every
    /// item of the crate until no item's set grows (`infer_predicates`); here the ADTs `def`'s fields reach are
    /// solved one strongly connected component at a time, dependencies first: a component's sets start empty and
    /// are recomputed together until none grows, then all of them are final (cached in `tcx.inferred_outlives`).
    /// (A depth-first search that cached only cycle heads recomputed every member of a large mutually recursive
    /// type graph -- syn's AST -- once per path to it: seconds per proc-macro compile.) A component whose sets
    /// still grow after the recursion limit's count of rounds is rustc's "overflow computing implied lifetime
    /// bounds" (recorded in `tcx.inferred_outlives_overflow` for the members that grew).
    fn inferred_outlives_of(&mut self, tcx: &Tcx, prog: &Program, def: crate::program::DefId, _visiting: &mut Vec<crate::program::DefId>) -> Vec<OutlivesPredicate> {
        if let Some(done) = self.inferred.get(&def) { return done.clone(); }
        if let Some(done) = tcx.inferred_outlives.get(&def) { return (*done).clone(); }
        if tcx.adts.get(&def).is_none() { return vec![]; }
        self.solve_components(tcx, prog, def);
        self.inferred.get(&def).cloned().unwrap_or_default()
    }

    /// The ADTs (with definitions, not yet solved) that `required_to_be_wf` of `ty` asks for.
    fn adt_refs(&self, tcx: &Tcx, ty: TyId, out: &mut Vec<crate::program::DefId>) {
        let tys = &tcx.tys;
        match tys.kind(ty).clone() {
            TyKind::Adt(d, args, _) => {
                if tcx.adts.get(&d).is_some() && !self.inferred.contains_key(&d) && tcx.inferred_outlives.get(&d).is_none() && !out.contains(&d) { out.push(d); }
                for t in tys.list(args).to_vec() { self.adt_refs(tcx, t, out); }
            }
            TyKind::Alias(_, alias) => {
                for &t in tys.list(alias.args) { self.adt_refs(tcx, t, out); }
            }
            TyKind::Ref(_, inner, r) => {
                if matches!(tys.region_kind(r), RegionKind::ReBound(..)) || tys.has_vars_bound_at_or_above(inner, 0) { return; }
                self.adt_refs(tcx, inner, out);
            }
            TyKind::Tuple(ts) => { for t in tys.list(ts).to_vec() { self.adt_refs(tcx, t, out); } }
            TyKind::Array(t, _) | TyKind::Slice(t) | TyKind::Ptr(_, t) => self.adt_refs(tcx, t, out),
            _ => {}
        }
    }

    /// Tarjan's components of the unsolved ADTs reachable from `root` through field types, each solved as
    /// soon as it is complete (its dependencies are solved by then).
    fn solve_components(&mut self, tcx: &Tcx, prog: &Program, root: crate::program::DefId) {
        use crate::program::DefId;
        let succs = |this: &Self, d: DefId| -> Vec<DefId> {
            let mut out = Vec::new();
            if let Some(adt) = tcx.adts.get(&d) {
                for variant in &adt.variants { for field in &variant.fields { this.adt_refs(tcx, field.ty, &mut out); } }
            }
            out
        };
        let mut index: crate::fxhash::HashMap<DefId, (usize, usize)> = Default::default(); // (index, lowlink)
        let mut on_stack: crate::fxhash::HashSet<DefId> = Default::default();
        let mut stack: Vec<DefId> = Vec::new();
        // (node, its successors, next successor)
        let mut work: Vec<(DefId, Vec<DefId>, usize)> = Vec::new();
        let mut next = 0usize;
        index.insert(root, (next, next)); next += 1; stack.push(root); on_stack.insert(root);
        work.push((root, succs(self, root), 0));
        while let Some((v, vs, i)) = work.last_mut() {
            let v = *v;
            if *i < vs.len() {
                let w = vs[*i];
                *i += 1;
                if let Some(&(wi, _)) = index.get(&w) {
                    if on_stack.contains(&w) {
                        let e = index.get_mut(&v).unwrap();
                        e.1 = e.1.min(wi);
                    }
                } else {
                    index.insert(w, (next, next)); next += 1; stack.push(w); on_stack.insert(w);
                    let ws = succs(self, w);
                    work.push((w, ws, 0));
                }
                continue;
            }
            let (vi, vl) = index[&v];
            work.pop();
            if let Some((u, _, _)) = work.last() {
                let ul = index.get_mut(u).unwrap();
                ul.1 = ul.1.min(vl);
            }
            if vl == vi {
                let mut comp = Vec::new();
                loop {
                    let w = stack.pop().unwrap();
                    on_stack.remove(&w);
                    comp.push(w);
                    if w == v { break; }
                }
                comp.reverse();
                let cyclic = comp.len() > 1 || succs(self, v).contains(&v);
                self.solve_component(tcx, prog, &comp, cyclic);
            }
        }
    }

    fn solve_component(&mut self, tcx: &Tcx, prog: &Program, comp: &[crate::program::DefId], cyclic: bool) {
        for &m in comp { self.provisional.insert(m, Vec::new()); }
        let mut round = 0usize;
        loop {
            let mut grew = Vec::new();
            for &m in comp {
                let required = self.required_of(tcx, prog, m);
                if required.len() > self.provisional.get(&m).map_or(0, |p| p.len()) { grew.push(m); }
                self.provisional.insert(m, required);
            }
            if !cyclic || grew.is_empty() { break; }
            round += 1;
            let over: Vec<_> = grew.iter().copied().filter(|&m| round > crate::tcx::RecursionLimit::for_item(prog, m).0).collect();
            if !over.is_empty() {
                for m in over { tcx.inferred_outlives_overflow.insert(m, ()); }
                break;
            }
        }
        for &m in comp {
            let required = self.provisional.remove(&m).unwrap_or_default();
            tcx.inferred_outlives.insert(m, std::sync::Arc::new(required.clone()));
            self.inferred.insert(m, required);
        }
    }

    /// One round of `def`'s set: what its fields require, the ADTs they name giving their solved (or, in
    /// `def`'s component, current) sets; only `def`'s own early-bound parameters kept.
    fn required_of(&mut self, tcx: &Tcx, prog: &Program, def: crate::program::DefId) -> Vec<OutlivesPredicate> {
        let Some(adt) = tcx.adts.get(&def) else { return vec![] };
        let mut required: Vec<OutlivesPredicate> = vec![];
        for variant in &adt.variants {
            for field in &variant.fields { self.required_to_be_wf(tcx, prog, field.ty, &mut Vec::new(), &mut required); }
        }
        required.retain(|p| match *p {
            OutlivesPredicate::Region(a, b) => [a, b].iter().all(|&r| matches!(tcx.tys.region_kind(r), RegionKind::ReEarlyParam(_))),
            OutlivesPredicate::Type(t, r) => matches!(tcx.tys.kind(t), TyKind::Param(_) | TyKind::Alias(..)) && matches!(tcx.tys.region_kind(r), RegionKind::ReEarlyParam(_)),
        });
        required
    }

    fn required_to_be_wf(&mut self, tcx: &Tcx, prog: &Program, ty: TyId, visiting: &mut Vec<crate::program::DefId>, out: &mut Vec<OutlivesPredicate>) {
        let tys = &tcx.tys;
        let push = |p: OutlivesPredicate, out: &mut Vec<OutlivesPredicate>| if !out.contains(&p) { out.push(p) };
        match tys.kind(ty).clone() {
            TyKind::Adt(d, args, rs) => {
                if let Some(adt) = tcx.adts.get(&d) {
                    let params = tys.region_args(adt.region_params);
                    let explicit = adt.region_contract().predicates.clone();
                    // a member of the component being solved: its current set
                    let inferred = match self.provisional.get(&d) { Some(p) => p.clone(), None => self.inferred_outlives_of(tcx, prog, d, visiting) };
                    for p in explicit.into_iter().chain(inferred) {
                        let p = instantiate(tcx, p, tys.list(args), &params, &tys.region_args(rs));
                        match p {
                            OutlivesPredicate::Type(t, _) if tys.has_vars_bound_at_or_above(t, 0) => {}
                            // `Iter<'a, Option<T>>` asks `Option<T>: 'a`: that is `T: 'a`, its components
                            // (rustc_hir_analysis outlives/utils.rs insert_outlives_predicate).
                            OutlivesPredicate::Type(t, r) => {
                                let mut components = ImpliedBounds::default();
                                components.components(tcx, t, r);
                                for (a, b) in components.outlives { push(OutlivesPredicate::Region(a, b), out); }
                                for (t, r) in components.type_outlives { push(OutlivesPredicate::Type(t, r), out); }
                            }
                            p => push(p, out),
                        }
                    }
                }
                for t in tys.list(args).to_vec() { self.required_to_be_wf(tcx, prog, t, visiting, out); }
            }
            // rustc's implicit_infer.rs walks alias arguments and checks the parent trait's explicit predicates for projections.
            TyKind::Alias(_, alias) => {
                use crate::next_solver::{ClauseKind, PredicateKind};
                if let AliasTyKind::Projection { def_id } = alias.kind {
                    let trait_def = prog.def(def_id).parent;
                    let args = tcx.complete_args(prog, def_id, tys.list(alias.args), alias.regions);
                    for p in tcx.own_clauses_of(prog, trait_def) {
                        if !p.bound_vars.is_empty() || !matches!(p.kind, PredicateKind::Clause(ClauseKind::TypeOutlives(..) | ClauseKind::RegionOutlives(..))) { continue; }
                        match tcx.instantiate_predicate(prog, def_id, &args, p).kind {
                            PredicateKind::Clause(ClauseKind::TypeOutlives(t, r)) => {
                                if tys.has_vars_bound_at_or_above(t, 0) { continue; }
                                let mut components = ImpliedBounds::default();
                                components.components(tcx, t, r);
                                for (a, b) in components.outlives { push(OutlivesPredicate::Region(a, b), out); }
                                for (t, r) in components.type_outlives { push(OutlivesPredicate::Type(t, r), out); }
                            }
                            PredicateKind::Clause(ClauseKind::RegionOutlives(a, b)) => push(OutlivesPredicate::Region(a, b), out),
                            _ => unreachable!(),
                        }
                    }
                }
                for &t in tys.list(alias.args) { self.required_to_be_wf(tcx, prog, t, visiting, out); }
            }
            TyKind::Ref(_, inner, r) => {
                // `&'r T` requires `T: 'r`: the components of T each outlive 'r.
                if matches!(tys.region_kind(r), RegionKind::ReBound(..)) || tys.has_vars_bound_at_or_above(inner, 0) { return; }
                let mut components = ImpliedBounds::default();
                components.components(tcx, inner, r);
                for (a, b) in components.outlives { push(OutlivesPredicate::Region(a, b), out); }
                for (t, r) in components.type_outlives { push(OutlivesPredicate::Type(t, r), out); }
                self.required_to_be_wf(tcx, prog, inner, visiting, out);
            }
            TyKind::Tuple(ts) => { for t in tys.list(ts).to_vec() { self.required_to_be_wf(tcx, prog, t, visiting, out); } }
            TyKind::Array(t, _) | TyKind::Slice(t) | TyKind::Ptr(_, t) => self.required_to_be_wf(tcx, prog, t, visiting, out),
            _ => {}
        }
    }
    fn nominal(&mut self, tcx: &Tcx, contract: &crate::tcx::outlives::RegionContract,
        args: &[TyId], params: &[RegionId], rs: crate::types::RegionArgsId) {
        for &p in &contract.predicates {
            let p = instantiate(tcx,p,args,params,&tcx.tys.region_args(rs));
            if matches!(p,OutlivesPredicate::Type(t,_) if tcx.tys.has_vars_bound_at_or_above(t,0)) { continue; }
            self.assume(tcx,p);
        }
    }

    /// The BIR adapter substitutes external query variables into its own SR
    /// arena. Keep only those explicitly bound by that adapter; all remaining
    /// region/type placeholders are residual, including ROOT placeholders.
    pub fn retain_instantiated_query_bounds(&mut self, tcx: &Tcx, external: &[RegionId]) {
        let residual = |r| matches!(tcx.tys.region_kind(r),RegionKind::RePlaceholder { .. }) && !external.contains(&r);
        self.outlives.retain(|&(a,b)| !residual(a) && !residual(b));
        self.type_outlives.retain(|&(t,r)| {
            let found = std::cell::Cell::new(residual(r));
            tcx.tys.map_regions(t,&|r,_| { found.set(found.get() || residual(r)); r },0);
            !found.get() && !contains_type_placeholder(tcx,t)
        });
    }

    /// Apply external query substitutions first, then discard residual placeholders.
    pub fn instantiate_query_bounds(&mut self, tcx: &Tcx, replacements: &[(RegionId,RegionId)]) {
        let region = |r| replacements.iter().find(|p| p.0 == r).map_or(r,|p| p.1);
        let placeholder = |r| matches!(tcx.tys.region_kind(r),RegionKind::RePlaceholder { .. });
        let explicit = self.explicit_outlives;
        let mut kept_explicit = 0;
        let mapped: Vec<(RegionId, RegionId)> = self.outlives.iter().enumerate().map(|(i, &(a,b))| (i, (region(a),region(b))))
            .filter(|&(_, (a,b))| !placeholder(a) && !placeholder(b))
            .map(|(i, p)| { if i < explicit { kept_explicit += 1; } p }).collect();
        self.outlives = mapped;
        self.explicit_outlives = kept_explicit;
        self.type_outlives = self.type_outlives.iter().filter_map(|&(t,r)| {
            let r = region(r);
            let has_placeholder = std::cell::Cell::new(placeholder(r));
            let t = tcx.tys.map_regions(t,&|r,_| { let r = region(r); has_placeholder.set(has_placeholder.get() || placeholder(r)); r },0);
            if has_placeholder.get() || contains_type_placeholder(tcx,t) { None } else { Some((t,r)) }
        }).collect();
    }
}
fn contains_type_placeholder(tcx: &Tcx, t: TyId) -> bool {
    tcx.tys.flags(t).intersects(crate::types::TypeFlags::HAS_TY_PLACEHOLDER)
}

fn free(tcx: &Tcx, r: RegionId) -> bool {
    !matches!(
        tcx.tys.region_kind(r),
        RegionKind::ReBound(..) | RegionKind::ReErased | RegionKind::ReError
    )
}

pub fn instantiate(
    tcx: &Tcx,
    p: OutlivesPredicate,
    args: &[TyId],
    params: &[RegionId],
    regions: &[RegionId],
) -> OutlivesPredicate {
    let region = |r| match params.iter().position(|p| *p == r) {
        Some(i) => regions.get(i).copied().unwrap_or(RegionId::ERASED),
        None => r,
    };
    match p {
        OutlivesPredicate::Region(a, b) => OutlivesPredicate::Region(region(a), region(b)),
        OutlivesPredicate::Type(t, r) => OutlivesPredicate::Type(
            tcx.tys
                .subst(tcx.tys.map_regions(t, &|r, _| region(r), 0), args),
            region(r),
        ),
    }
}

/// Implied bounds are computed outside a defining root's opaque scope; nested
/// bodies retain the parent's environment. The normalized signature is returned
/// together with the assumptions, as required for subsequent I/O equality.
/// Normalization is the query's own (rustc_borrowck/src/implied_bounds.rs:27-118:
/// `ocx.deeply_normalize` in a separate inference context); its region constraints are
/// produced again by the body's renormalization through fully_perform_op (nll.rs). A
/// region variable left in a result is erased, since this context's variables cannot
/// leave it. A type that fails to normalize fails the whole query (implied_bounds.rs:59,95
/// `.map_err(|_| NoSolution)?`); the caller then keeps only `predicates` and the
/// unnormalized signature (free_region_relations.rs:523-529, see `query_failed`).
/// A type `in_signature_binder` cannot place under the signature's binder stays
/// unnormalized without failing (that is not a normalization result).
#[allow(clippy::too_many_arguments)]
pub fn mir_borrowck_implied_outlives_bounds(
    tcx: &Tcx, prog: &crate::program::Program, owner: crate::program::DefId, body_typing_mode: crate::tcx::TypingMode, param_env: &crate::next_solver::ParamEnvId,
    nested: bool, predicates: &[OutlivesPredicate], inputs_and_output: &[TyId], assumed_wf: &[TyId],
) -> Result<(ImpliedBounds, Vec<TyId>), crate::next_solver::NoSolution> {
    // A signature without an alias, an opaque type or an inference variable is its own normalization:
    // no inference context and no fulfillment are made for it, and of its types only those that can
    // imply a bound are walked (`implies_nothing`).
    let to_normalize = crate::types::TypeFlags::HAS_ALIAS | crate::types::TypeFlags::HAS_TY_OPAQUE | crate::types::TypeFlags::HAS_NON_REGION_INFER;
    if !inputs_and_output.iter().chain(assumed_wf).any(|&ty| tcx.tys.flags(ty).intersects(to_normalize)) {
        let mut bounds = if predicates.is_empty() { ImpliedBounds::default() } else { ImpliedBounds::create(tcx,prog,predicates,&[],&[],vec![]) };
        for &ty in inputs_and_output.iter().chain(assumed_wf) {
            if !implies_nothing(tcx, ty, 0) { bounds.implied_wf_args(tcx,prog,vec![ty]); }
        }
        return Ok((bounds, inputs_and_output.to_vec()));
    }
    let typing_mode = if nested { body_typing_mode } else { crate::tcx::TypingMode::non_body_analysis() };
    let infcx = crate::infer::InferCtxt::for_item(tcx, prog, typing_mode, owner);

    let mut ocx = crate::next_solver::fulfill::ObligationCtxt::new(&infcx, prog);
    let mut bounds = ImpliedBounds::create(tcx,prog,predicates,&[],&[],vec![]);
    let mut normalized_inputs_and_output = vec![];
    let failed = std::cell::Cell::new(false);
    for &ty in inputs_and_output {
        let normalized_ty = crate::type_queries::place_types::with_foreign_region_vars(&infcx, ty, |ty| crate::type_queries::place_types::in_signature_binder(&tcx.tys, ty, |ty| ocx.deeply_normalize_ty(param_env, ty).map_err(|_| failed.set(true)).ok())).unwrap_or(ty);
        if failed.get() { return Err(crate::next_solver::NoSolution); }
        bounds.implied_wf_args(tcx,prog,vec![normalized_ty]);
        normalized_inputs_and_output.push(normalized_ty);
    }
    for &ty in assumed_wf {
        let normalized_ty = crate::type_queries::place_types::with_foreign_region_vars(&infcx, ty, |ty| crate::type_queries::place_types::in_signature_binder(&tcx.tys, ty, |ty| ocx.deeply_normalize_ty(param_env, ty).map_err(|_| failed.set(true)).ok())).unwrap_or(ty);
        if failed.get() { return Err(crate::next_solver::NoSolution); }
        bounds.implied(tcx,prog,normalized_ty);
    }
    Ok((bounds,normalized_inputs_and_output))
}

/// Types whose well-formedness implies no outlives bound: no region, parameter or placeholder to bound, and
/// no declaration (a fn item's or closure's signature, a generic ADT's contract) that `implied_wf_arg` reads.
/// Primitives, an ADT without generic arguments or declared outlives predicates, and tuples, arrays, slices
/// and raw pointers of those.
fn implies_nothing(tcx: &Tcx, ty: TyId, depth: u32) -> bool {
    use crate::types::TypeFlags as F;
    let tys = &tcx.tys;
    if depth > 8 || tys.flags(ty).intersects(F::HAS_REGIONS | F::HAS_PARAM | F::HAS_PLACEHOLDER) { return false; }
    match tys.kind(ty) {
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Str | TyKind::Never => true,
        TyKind::Tuple(ts) => tys.list(*ts).iter().all(|&t| implies_nothing(tcx, t, depth + 1)),
        TyKind::Array(t, _) | TyKind::Slice(t) | TyKind::Ptr(_, t) => implies_nothing(tcx, *t, depth + 1),
        TyKind::Adt(d, args, rs) => tys.list(*args).is_empty() && tys.region_args(*rs).is_empty()
            && tcx.adts.get(d).is_some_and(|adt| adt.region_contract().predicates.is_empty()),
        _ => false,
    }
}

/// free_region_relations.rs:523-529: the query failed -- a delayed bug (an error must
/// have been reported for the signature), no implied bounds, the unnormalized signature.
/// The declared outlives predicates are the ParamEnv's (added before the query there).
pub fn query_failed(tcx: &Tcx, prog: &Program, body: crate::program::DefId,
    predicates: &[OutlivesPredicate], inputs_and_output: &[TyId]) -> (ImpliedBounds, Vec<TyId>) {
    tcx.dcx.delayed_bug(crate::next_solver::fulfill::ObligationCause { span: 0, body_id: body },
        format!("error computing implied bounds {}", prog.def_path(body)));
    (ImpliedBounds::create(tcx,prog,predicates,&[],&[],vec![]), inputs_and_output.to_vec())
}
pub fn implied_bounds_query_var_values(tcx: &Tcx, inputs_and_output: &[TyId], is_external_region: impl Fn(RegionId) -> bool) -> Vec<RegionId> {
    let values = std::cell::RefCell::new(vec![]);
    for &ty in inputs_and_output {
        tcx.tys.map_regions(ty,&|r,_| {
            if !matches!(tcx.tys.region_kind(r),RegionKind::ReBound(..)) && is_external_region(r) { values.borrow_mut().push(r); } r
        },0);
    }
    values.into_inner()
}
/// The placeholders are numbered from `base`: a nested body's are numbered after those it inherits from its creator,
/// so that its own external regions stay different from the creator's.
pub fn replace_erased_regions_with_placeholders(tcx: &Tcx, inputs_and_output: &[TyId], base: u32) -> Vec<TyId> {
    use crate::types::fold::TypeFolder;
    struct Replacer { next: u32 }
    impl TypeFolder for Replacer {
        fn fold_region(&mut self, tys: &crate::types::Types, r: RegionId, _: u32) -> RegionId {
            if tys.region_kind(r) == RegionKind::ReErased {
                let var = crate::types::BoundVar(self.next); self.next += 1;
                tys.intern_region(RegionKind::RePlaceholder { universe:crate::types::UniverseIndex::ROOT,var })
            } else { r }
        }
    }
    let mut replacer = Replacer { next:base };
    inputs_and_output.iter().map(|&ty| replacer.fold_ty(&tcx.tys,ty,0)).collect()
}
