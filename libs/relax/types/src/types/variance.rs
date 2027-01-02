//! Declaration variance (rustc_hir_analysis/src/variance/{terms,constraints,solve}.rs).
//! ADT/constructor inputs are collected types; function variance is inferred on demand
//! against the converged ADT graph. Written signatures cannot contain FnDef types.
//! Bounds do not constrain ADT variance.
use crate::types::AliasTy;
use crate::fxhash::{HashMap, HashSet};
use crate::lang_items::LangItem;
use crate::program::DefId;
use crate::tcx::{GenEnv, Tcx};
use super::{RegionId, RegionKind, TyId, TyKind, Types};
use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum V {
    Bi,
    Co,
    Contra,
    Inv,
}

/// One declaration's variances in full declaration order, as every query answers them: read as a
/// slice. Up to 14 (std's longest declaration has 5) are held in place, so a memo hit copies 16
/// bytes; a longer list is shared.
#[derive(Clone)]
pub struct Variances(Repr);
#[derive(Clone)]
enum Repr { Inline(u8, [V; INLINE]), Shared(std::sync::Arc<Box<[V]>>) }
const INLINE: usize = 14;
const _: () = assert!(std::mem::size_of::<Variances>() == 16);

impl Variances {
    pub const EMPTY: Self = Self(Repr::Inline(0, [V::Bi; INLINE]));
}
impl From<&[V]> for Variances {
    fn from(vs: &[V]) -> Self {
        if vs.len() > INLINE { return Self(Repr::Shared(std::sync::Arc::new(vs.into()))); }
        let mut inline = [V::Bi; INLINE];
        inline[..vs.len()].copy_from_slice(vs);
        Self(Repr::Inline(vs.len() as u8, inline))
    }
}
impl std::ops::Deref for Variances {
    type Target = [V];
    #[inline]
    fn deref(&self) -> &[V] {
        match &self.0 { Repr::Inline(n, vs) => &vs[..*n as usize], Repr::Shared(vs) => vs }
    }
}
impl AsRef<[V]> for Variances { fn as_ref(&self) -> &[V] { self } }
impl<T: AsRef<[V]> + ?Sized> PartialEq<T> for Variances { fn eq(&self, other: &T) -> bool { **self == *other.as_ref() } }
impl Eq for Variances {}
impl std::hash::Hash for Variances { fn hash<H: std::hash::Hasher>(&self, state: &mut H) { (**self).hash(state) } }
impl std::fmt::Debug for Variances { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { (**self).fmt(f) } }

/// The inferred variances of a program's ADTs and tuple constructors, all in one list. The spans
/// are a map, not an array by DefId: about one definition in fifty has one.
#[derive(Clone, Default)]
pub(crate) struct VarianceTable {
    /// start and length in `values`
    spans: HashMap<DefId, (u32, u32)>,
    values: Vec<V>,
}
impl VarianceTable {
    pub(crate) fn get(&self, def: DefId) -> Option<&[V]> {
        let &(start, len) = self.spans.get(&def)?;
        Some(&self.values[start as usize..][..len as usize])
    }
    fn get_mut(&mut self, def: DefId) -> Option<&mut [V]> {
        let &(start, len) = self.spans.get(&def)?;
        Some(&mut self.values[start as usize..][..len as usize])
    }
    /// A fresh span of `len` bivariant entries for `def`.
    fn insert(&mut self, def: DefId, len: usize) -> &mut [V] {
        let start = self.values.len();
        self.values.resize(start + len, V::Bi);
        let at = |n: usize| u32::try_from(n).expect("variance table size");
        at(self.values.len());
        self.spans.insert(def, (at(start), at(len)));
        &mut self.values[start..]
    }
}

/// rustc variance xform: the variance of a position inside a context.
pub fn xform(ctx: V, v: V) -> V {
    match ctx {
        V::Co => v,
        V::Contra => match v {
            V::Co => V::Contra,
            V::Contra => V::Co,
            x => x,
        },
        // rustc_type_ir/src/lib.rs:318: invariant context stays invariant,
        // including unused arguments of an opaque being generalized.
        V::Inv => V::Inv,
        V::Bi => V::Bi,
    }
}

/// glb in rustc's variance lattice (two uses with different variances).
pub fn join(a: V, b: V) -> V {
    match (a, b) {
        (V::Bi, x) | (x, V::Bi) => x,
        (V::Co, V::Co) => V::Co,
        (V::Contra, V::Contra) => V::Contra,
        _ => V::Inv,
    }
}

/// Maps each of Relax's two argument lists into the full declaration index
/// space. `ReEarlyParam` uses full indices; `Param` uses compact type/const
/// indices. Late-bound lifetimes are not generic arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct GenericIndices {
    pub lifetimes: Vec<u32>,
    pub types_consts: Vec<u32>,
    /// Full indices of const parameters, including inherited parameters.
    pub consts: Vec<u32>,
}

impl GenericIndices {
    pub const EMPTY: Self = Self { lifetimes: Vec::new(), types_consts: Vec::new(), consts: Vec::new() };

    pub fn is_empty(&self) -> bool {
        self.lifetimes.is_empty() && self.types_consts.is_empty() && self.consts.is_empty()
    }

    pub(crate) fn from_env(env: &GenEnv) -> Self {
        let mut lifetimes: Vec<_> = env.regions.names.iter().filter_map(|(_, r)| {
            if let RegionKind::ReEarlyParam(i) = r { Some(*i) } else { None }
        }).collect();
        lifetimes.extend(&env.regions.anonymous_params);
        lifetimes.sort_unstable();
        let mut types_consts = Vec::with_capacity(env.names.len());
        let mut full = 0;
        while types_consts.len() < env.names.len() {
            if !lifetimes.contains(&full) { types_consts.push(full); }
            full += 1;
        }
        let consts = env.consts.iter().map(|(i, _, _)| types_consts[*i as usize]).collect();
        Self { lifetimes, types_consts, consts }
    }

    fn len(&self) -> usize {
        self.lifetimes.iter().chain(&self.types_consts).max().map_or(0, |i| *i as usize + 1)
    }
}

impl Tcx {
    /// rustc_middle/src/ty/util.rs:954-974: capture variances exist only for
    /// opaques and return-position impl-trait-in-trait projections.
    pub(crate) fn opt_alias_variances(&self, prog: &crate::program::Program, kind: crate::types::AliasTyKind) -> Option<Variances> {
        let def = match kind {
            crate::types::AliasTyKind::Opaque { def_id } => def_id,
            crate::types::AliasTyKind::Projection { def_id } if prog.impl_trait_in_trait_data.contains_key(&def_id) => def_id,
            _ => return None,
        };
        Some(self.variances_of(prog, def))
    }
    /// opt_alias_variances with the alias's generic indices, so callers can map an
    /// alias's split type/region argument lists onto declaration-order variances.
    pub(crate) fn alias_declared_variances(&self, prog: &crate::program::Program, kind: crate::types::AliasTyKind) -> Option<(GenericIndices, Variances)> {
        let variances = self.opt_alias_variances(prog, kind)?;
        Some((self.rpitit_generic_indices(prog, kind.def_id())?, variances))
    }
    /// Variances in full declaration order, cached only after convergence.
    /// Collection publication invalidates the entire dependency graph, including
    /// unchanged declarations which refer to an edited ADT. Session-local only.
    pub fn variances_of(&self, prog: &crate::program::Program, def: DefId) -> Variances {
        crate::type_queries::Providers { tcx: self, prog }.variances_of(def).expect("variances_of query")
    }
    /// The variances of the arguments of a `FnDef` type. A tuple struct shares its DefId with its
    /// constructor, and `variances_of` answers for the ADT; the constructor item (rustc
    /// `DefKind::Ctor`) is a function whose variances come from its signature `fn(fields) -> S<..>`.
    pub fn fn_def_variances(&self, prog: &crate::program::Program, def: DefId) -> Variances {
        // (`adts` first: an array load, which answers for every fn that is no constructor)
        if !self.adts.contains_key(&def) { return self.variances_of(prog, def); }
        let Some(sig) = self.ctor_sigs.get(&def) else { return self.variances_of(prog, def) };
        let values = self.variances.get_or_init(|| infer(self));
        let mut walk = Walk { tcx: self, tys: &self.tys, values, indices: sig.generic_indices(),
            uses: vec![V::Bi; sig.generic_indices().len()], deps: HashSet::default() };
        for &p in sig.params(&self.tys) { walk.ty(p, V::Contra); }
        walk.ty(sig.ret, V::Co);
        for &i in &sig.generic_indices().consts { walk.uses[i as usize] = V::Inv; }
        for v in &mut walk.uses { if *v == V::Bi { *v = V::Inv; } }
        walk.uses.as_slice().into()
    }
    pub(crate) fn variances_of_uncached(&self, prog: &crate::program::Program, def: DefId) -> Variances {
        if let Some(relax_front::assoc::ImplTraitInTraitData::Trait { opaque_def_id, .. }) = prog.impl_trait_in_trait_data.get(&def) {
            return self.variances_of(prog, *opaque_def_id);
        }
        if prog.def(def).kind == crate::program::DefKind::OpaqueTy { return self.variance_of_opaque(prog, def).as_slice().into(); }
        let values = self.variances.get_or_init(|| infer(self));
        if let Some(v) = values.get(def) { return v.into(); }
        let Some(parts) = self.signature_parts(prog, def) else { return Variances::EMPTY; };
        crate::query::init_once(&parts.variances, || {
            let sig = self.fn_sig(prog, def).unwrap();
            let mut walk = Walk { tcx: self, tys: &self.tys, values, indices: sig.generic_indices(),
                uses: vec![V::Bi; sig.generic_indices().len()], deps: HashSet::default() };
            for &p in sig.params(&self.tys) { walk.ty(p, V::Contra); }
            walk.ty(sig.ret, V::Co);
            for &i in &sig.generic_indices().consts { walk.uses[i as usize] = V::Inv; }
            for v in &mut walk.uses { if *v == V::Bi { *v = V::Inv; } }
            walk.uses.as_slice().into()
        }, |_| {}).clone()
    }
}

struct Declaration<'a> {
    indices: &'a GenericIndices,
    types: Vec<(TyId, V)>,
    function: bool,
}

fn infer(tcx: &Tcx) -> VarianceTable {
    let mut values = VarianceTable::default();
    solve(tcx, &mut values, None);
    values.values.shrink_to_fit();
    values
}

/// The variances of declarations `added` to a program whose variances are inferred (`values`):
/// a loaded module is new and private, no existing declaration names its items, so the existing
/// values stand and only the added declarations iterate (against them) to their fixpoint. (A
/// whole-program `infer` per inspect `eval` / `static` kept a cold start from its present.)
pub(crate) fn infer_added(tcx: &Tcx, values: &mut VarianceTable, added: &[DefId]) {
    solve(tcx, values, Some(added));
}

/// Infers the declarations `only` names (None: every ADT and constructor) into `values`, which
/// holds the converged variances of every other declaration they can name.
fn solve(tcx: &Tcx, values: &mut VarianceTable, only: Option<&[DefId]>) {
    fn ctor_decl<'a>(tys: &Types, sig: &'a crate::tcx::FnSigT) -> Declaration<'a> {
        let mut types: Vec<_> = sig.params(tys).iter().map(|&t| (t, V::Contra)).collect();
        types.push((sig.ret, V::Co));
        Declaration { indices: sig.generic_indices(), types, function: true }
    }
    fn adt_decl(adt: &crate::tcx::AdtT) -> Declaration<'_> {
        let types = adt.variants.iter().flat_map(|v| v.fields.iter().map(|f| (f.ty, V::Co))).collect();
        Declaration { indices: adt.generic_indices(), types, function: false }
    }
    let mut decls = HashMap::default();
    match only {
        None => for (&d, sig) in tcx.ctor_sigs.iter() { decls.insert(d, ctor_decl(&tcx.tys, sig)); },
        Some(defs) => for &d in defs { if let Some(sig) = tcx.ctor_sigs.get(&d) { decls.insert(d, ctor_decl(&tcx.tys, sig)); } },
    }
    // A tuple struct shares its DefId with its constructor: ADT variance wins.
    match only {
        None => for (&d, adt) in &tcx.adts { decls.insert(d, adt_decl(adt)); },
        Some(defs) => for &d in defs { if let Some(adt) = tcx.adts.get(&d) { decls.insert(d, adt_decl(adt)); } },
    }
    values.spans.reserve(decls.len());
    for (&d, decl) in &decls {
        let vs = values.insert(d, decl.indices.len());
        if let Some(&i) = decl.indices.types_consts.first() {
            if Some(d) == tcx.lang_items.get(LangItem::PhantomData) { vs[i as usize] = V::Co; }
            if Some(d) == tcx.lang_items.get(LangItem::UnsafeCell) { vs[i as usize] = V::Inv; }
        }
    }
    // Dependencies are declaration identities, including edges inside nested
    // type arguments. Never expand an ADT's fields while walking a field type.
    let mut users: HashMap<DefId, Vec<DefId>> = HashMap::default();
    let mut ids: Vec<_> = decls.keys().copied().collect();
    ids.sort_unstable();
    for &d in &ids {
        let (_, deps) = evaluate(tcx, values, &decls[&d]);
        for dep in deps { users.entry(dep).or_default().push(d); }
    }
    let mut queue: VecDeque<_> = ids.iter().copied().collect();
    let mut queued: HashSet<_> = ids.into_iter().collect();
    while let Some(d) = queue.pop_front() {
        queued.remove(&d);
        let (uses, _) = evaluate(tcx, values, &decls[&d]);
        let vs = values.get_mut(d).unwrap();
        let mut changed = false;
        for (old, use_) in vs.iter_mut().zip(uses) {
            let new = join(*old, use_);
            changed |= new != *old;
            *old = new;
        }
        if changed {
            for &user in users.get(&d).into_iter().flatten() {
                if queued.insert(user) { queue.push_back(user); }
            }
        }
    }
    // Like rustc's create_map: consts are invariant, as are unused function
    // parameters. Unused ADT parameters retain genuine bivariance.
    for (&d, decl) in &decls {
        let vs = values.get_mut(d).unwrap();
        for &i in &decl.indices.consts { vs[i as usize] = V::Inv; }
        if decl.function {
            for v in vs { if *v == V::Bi { *v = V::Inv; } }
        }
    }
}

fn evaluate(tcx: &Tcx, values: &VarianceTable, decl: &Declaration<'_>) -> (Vec<V>, HashSet<DefId>) {
    let mut walk = Walk { tcx, tys: &tcx.tys, values, indices: decl.indices,
        uses: vec![V::Bi; decl.indices.len()], deps: HashSet::default() };
    for &(ty, variance) in &decl.types { walk.ty(ty, variance); }
    (walk.uses, walk.deps)
}

struct Walk<'a> {
    tys: &'a Types,
    tcx: &'a Tcx,
    values: &'a VarianceTable,
    indices: &'a GenericIndices,
    uses: Vec<V>,
    deps: HashSet<DefId>,
}

impl Walk<'_> {
    fn constrain(&mut self, full: u32, v: V) {
        self.uses[full as usize] = join(self.uses[full as usize], v);
    }

    fn region(&mut self, r: RegionId, v: V) {
        if let RegionKind::ReEarlyParam(i) = self.tys.region_kind(r) {
            self.constrain(i, v);
        }
        // ReBound belongs to a signature/predicate binder, not the declaration.
    }

    fn ct(&mut self, ct: crate::consts::Const, v: V) {
        use crate::consts::{ConstKind, GenericArg};
        match self.tys.const_kind(ct) {
            ConstKind::Alias(_, alias) => for arg in self.tys.list(alias.args) {
                match *arg {
                    GenericArg::Type(t) => self.ty(t, v),
                    GenericArg::Const(ct) => self.ct(ct, v),
                    GenericArg::Lifetime(r) => self.region(r, v),
                }
            },
            ConstKind::Value(value) => self.ty(value.ty, v),
            _ => {}
        }
    }

    fn ty(&mut self, t: TyId, v: V) {
        match self.tys.kind(t).clone() {
            // (a declaration whose generics failed to lower has no indices to constrain)
            TyKind::Param(i) => if let Some(&full) = self.indices.types_consts.get(i as usize) { self.constrain(full, v) },
            TyKind::Ref(m, t, r) => {
                self.region(r, v);
                self.ty(t, xform(v, if m { V::Inv } else { V::Co }));
            }
            TyKind::Ptr(m, t) => self.ty(t, xform(v, if m { V::Inv } else { V::Co })),
            TyKind::Slice(t) => self.ty(t, v),
            TyKind::Array(t, len) => {
                self.ty(t, v);
                self.ct(len, xform(v, V::Inv));
            }
            TyKind::Const(ct) => self.ct(ct, V::Inv),
            TyKind::Tuple(ts) => { for &t in self.tys.list(ts) { self.ty(t, v); } }
            TyKind::FnPtr(ps, ret, _, _) => {
                for &p in self.tys.list(ps) { self.ty(p, xform(v, V::Contra)); }
                self.ty(ret, v);
            }
            TyKind::Adt(d, ts, rs) | TyKind::FnDef(d, ts, rs) => {
                self.deps.insert(d);
                let target = self.tcx.adts.get(&d).map(|a| a.generic_indices())
                    .or_else(|| self.tcx.ctor_sigs.get(&d).map(|s| s.generic_indices()));
                for (i, &t) in self.tys.list(ts).iter().enumerate() {
                    let arg_v = target.and_then(|decl| decl.types_consts.get(i))
                        .map_or(V::Inv, |&full| self.values.get(d).expect("a declaration's variances")[full as usize]);
                    self.ty(t, xform(v, arg_v));
                }
                for (i, &r) in self.tys.region_args(rs).iter().enumerate() {
                    let arg_v = target.and_then(|decl| decl.lifetimes.get(i))
                        .map_or(V::Inv, |&full| self.values.get(d).expect("a declaration's variances")[full as usize]);
                    self.region(r, xform(v, arg_v));
                }
            }
            TyKind::Alias(_, AliasTy { args: ts, regions: rs, .. }) => {
                let inv = xform(v, V::Inv);
                for &t in self.tys.list(ts) { self.ty(t, inv); }
                for &r in self.tys.region_args(rs).iter() { self.region(r, inv); }
            }
            TyKind::Dyn(_, ts, bindings, rs, r, _, _) => {
                self.region(r, v);
                let inv = xform(v, V::Inv);
                for &t in self.tys.list(ts) { self.ty(t, inv); }
                for &r in self.tys.region_args(rs).iter() { self.region(r, inv); }
                for &(_, t, _) in self.tys.list(bindings) { self.ty(t, V::Inv); }
            }
            TyKind::Closure(_, _, crate::types::ClosureArgs { parent_args: owner, closure_kind_ty, closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: captures }) => {
                for t in [sig, captures, owner, closure_kind_ty] { self.ty(t, xform(v, V::Inv)); }
            }
            TyKind::Shape(_) | TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) |
            TyKind::Foreign(_) | TyKind::Float(_) | TyKind::Never | TyKind::Error |
            TyKind::Infer(_) | TyKind::IntVar(_) | TyKind::FloatVar(_) | TyKind::Bound(..) | TyKind::Placeholder(_) => {}
        }
    }
}

#[cfg(test)]
#[path = "variance/tests.rs"]
mod tests;
