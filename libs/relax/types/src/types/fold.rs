// ported from N:rustc_type_ir/src/fold.rs @8d1a764
// ported from N:rustc_type_ir/src/binder.rs @8d1a764
//! Binder-aware type folding, shifting, and instantiation. FnPtr and each dyn
//! predicate introduce a binder even when their bound-region count is zero.
use crate::types::{AliasTy};
use super::*;
use crate::consts::{Const, ConstKind, GenericArg, Value, ValTree};

/// rustc_type_ir/src/binder.rs:345-349,650-668: declaration values lose
/// context-local rigidness before substitution into a consumer environment.
pub struct EarlyBinder { value: TyId }
impl EarlyBinder {
    pub fn bind(tys: &Types, value: TyId) -> Self {
        Self { value: tys.set_aliases_to_non_rigid(value) }
    }
    pub fn instantiate(self, tys: &Types, indices: &crate::types::variance::GenericIndices, args: &[GenericArg]) -> TyId {
        if args.is_empty() { assert!(!tys.flags(self.value).contains(TypeFlags::HAS_TY_PARAM)); return self.value; }
        crate::infer::fresh_args::ArgFolder { indices, args }.fold_ty(tys, self.value, 0)
    }
}

/// A structural folder. `depth` counts binders entered since the root value.
/// Overridden type callbacks can recurse with `super_fold_ty`.
pub trait TypeFolder {
    /// Flags this folder needs to visit; None means it must visit every environment.
    fn fold_flags(&self) -> Option<TypeFlags> { None }

    fn fold_const(&mut self, tys: &Types, ct: crate::consts::Const, depth: DebruijnIndex) -> crate::consts::Const {
        super_fold_const(tys, ct, self, depth)
    }
    fn fold_ty(&mut self, tys: &Types, t: TyId, depth: DebruijnIndex) -> TyId {
        super_fold_ty(tys, t, self, depth)
    }
    /// Consts share TyId storage; callers identify them by argument position.
    /// rustc_type_ir/src/fold.rs:144 (TypeFolder::fold_const).
    fn fold_const_arg(&mut self, tys: &Types, t: TyId, depth: DebruijnIndex) -> TyId {
        self.fold_ty(tys, t, depth)
    }
    fn fold_region(&mut self, _tys: &Types, r: RegionId, _depth: DebruijnIndex) -> RegionId { r }
}

/// Visit exactly once in order. Only a change needs storage, and most
/// substitutions fit on the stack until the interner takes their slice.
pub(crate) fn fold_elems<T: Copy + PartialEq, R>(old: &[T], mut each: impl FnMut(T) -> T, intern: impl FnOnce(&[T]) -> R) -> Option<R> {
    for (i, &e) in old.iter().enumerate() {
        let n = each(e);
        if n == e { continue; }
        let mut inline = [n; 8];
        let mut heap;
        let new = if old.len() <= inline.len() {
            &mut inline[..old.len()]
        } else {
            heap = vec![n; old.len()];
            &mut heap[..]
        };
        new[..i].copy_from_slice(&old[..i]);
        for (slot, &t) in new[i + 1..].iter_mut().zip(&old[i + 1..]) { *slot = each(t); }
        return Some(intern(new));
    }
    None
}

fn fold_ty_list<F: TypeFolder + ?Sized>(tys: &Types, v: TyList, f: &mut F, depth: DebruijnIndex) -> TyList {
    fold_elems(tys.list(v), |t| f.fold_ty(tys, t, depth), |n| tys.mk_list(n)).unwrap_or(v)
}

/// rustc_type_ir/src/fold.rs `super_fold_with`, with rustc's flags short-circuit (`if
/// !ty.has_type_flags(folder.needs_flags) { return ty }`) for a folder that declares its flags:
/// a type without them holds nothing the folder rewrites. A rebuilt type equal to `t` is `t`
/// (interned): it is not interned again.
pub fn super_fold_ty<F: TypeFolder + ?Sized>(tys: &Types, t: TyId, f: &mut F, depth: DebruijnIndex) -> TyId {
    let entry = tys.entry(t);
    if let Some(needs) = f.fold_flags() {
        if entry.meta & META_FLAGS & needs.bits() == 0 { return t; }
    }
    // a type nested 1000 deep folds 1000 levels down (rustc: ensure_sufficient_stack in the
    // folders that recurse structurally, e.g. the canonicalizer's super_fold_with)
    crate::stack::ensure_sufficient_stack(|| super_fold_ty_kind(tys, t, &entry.kind, f, depth))
}

fn super_fold_ty_kind<F: TypeFolder + ?Sized>(tys: &Types, t: TyId, old: &TyKind, f: &mut F, depth: DebruijnIndex) -> TyId {
    let k = match old {
        TyKind::Tuple(v) => TyKind::Tuple(fold_ty_list(tys, *v, f, depth)),
        TyKind::Const(ct) => TyKind::Const(f.fold_const(tys, *ct, depth)),
        TyKind::Array(t, n) => TyKind::Array(f.fold_ty(tys, *t, depth), f.fold_const(tys, *n, depth)),
        TyKind::Slice(t) => TyKind::Slice(f.fold_ty(tys, *t, depth)),
        TyKind::Ptr(m, t) => TyKind::Ptr(*m, f.fold_ty(tys, *t, depth)),
        TyKind::Ref(m, t, r) => TyKind::Ref(*m, f.fold_ty(tys, *t, depth), f.fold_region(tys, *r, depth)),
        TyKind::Adt(d, v, rs) => TyKind::Adt(*d, fold_ty_list(tys, *v, f, depth), fold_regions(tys, *rs, f, depth)),
        TyKind::FnDef(d, v, rs) => TyKind::FnDef(*d, fold_ty_list(tys, *v, f, depth), fold_regions(tys, *rs, f, depth)),
        TyKind::Alias(rigid, alias) => TyKind::Alias(*rigid, AliasTy { kind: alias.kind,
            args: fold_ty_list(tys, alias.args, f, depth), regions: fold_regions(tys, alias.regions, f, depth) }),
        TyKind::FnPtr(ps, r, c, n) => TyKind::FnPtr(fold_ty_list(tys, *ps, f, depth + 1), f.fold_ty(tys, *r, depth + 1), *c, *n),
        TyKind::Dyn(d, v, bs, rs, r, n, autos) => {
            let v = fold_ty_list(tys, *v, f, depth + 1);
            let bs = fold_elems(tys.list(*bs), |(d, t, n)| (d, f.fold_ty(tys, t, depth + 1), n), |v| tys.mk_list(v)).unwrap_or(*bs);
            TyKind::Dyn(*d, v, bs, fold_regions(tys, *rs, f, depth + 1), f.fold_region(tys, *r, depth), *n, *autos)
        }
        TyKind::Closure(fi, e, crate::types::ClosureArgs { parent_args: o, closure_kind_ty, closure_sig_as_fn_ptr_ty: s, tupled_upvars_ty: u }) => TyKind::Closure(*fi, *e, crate::types::ClosureArgs { parent_args: f.fold_ty(tys, *o, depth), closure_kind_ty: f.fold_ty(tys, *closure_kind_ty, depth), closure_sig_as_fn_ptr_ty: f.fold_ty(tys, *s, depth), tupled_upvars_ty: f.fold_ty(tys, *u, depth) }),
        TyKind::Shape(_) | TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_) |
        TyKind::Never | TyKind::Param(_) | TyKind::Infer(_) | TyKind::IntVar(_) | TyKind::FloatVar(_) |
        TyKind::Foreign(_) | TyKind::Error | TyKind::Bound(..) | TyKind::Placeholder(_) => return t,
    };
    if k == *old { return t; }
    tys.intern(k)
}

fn fold_regions<F: TypeFolder + ?Sized>(tys: &Types, rs: RegionArgsId, f: &mut F, depth: DebruijnIndex) -> RegionArgsId {
    if rs == RegionArgsId::EMPTY { return rs; }
    fold_elems(tys.region_args(rs), |r| f.fold_region(tys, r, depth), |n| tys.intern_region_args(n)).unwrap_or(rs)
}

pub(crate) struct Shifter {
    pub(crate) amount: u32,
    pub(crate) out: bool,
}

impl Shifter {
    fn index(&self, d: DebruijnIndex, depth: DebruijnIndex) -> DebruijnIndex {
        if self.out {
            d.checked_sub(self.amount).filter(|d| *d >= depth)
                .expect("cannot shift a bound variable out through its binder")
        } else {
            d.checked_add(self.amount).expect("bound variable index overflow")
        }
    }
}

impl TypeFolder for Shifter {
    fn fold_const(&mut self, tys: &Types, ct: Const, depth: u32) -> Const {
        match tys.const_kind(ct) {
            ConstKind::Bound(d, b) if d >= depth => tys.intern_const(ConstKind::Bound(self.index(d, depth), b)),
            _ => super_fold_const(tys, ct, self, depth),
        }
    }
    fn fold_ty(&mut self, tys: &Types, t: TyId, depth: DebruijnIndex) -> TyId {
        if !tys.has_vars_bound_at_or_above(t, depth) { return t; }
        match tys.kind(t) {
            TyKind::Bound(d, b) if *d >= depth => tys.intern(TyKind::Bound(self.index(*d, depth), *b)),
            _ => super_fold_ty(tys, t, self, depth),
        }
    }
    fn fold_region(&mut self, tys: &Types, r: RegionId, depth: DebruijnIndex) -> RegionId {
        match tys.region_kind(r) {
            RegionKind::ReBound(d, v) if d >= depth => tys.intern_region(RegionKind::ReBound(self.index(d, depth), v)),
            _ => r,
        }
    }
}

/// A map of a few small keys (a binder's variables, the types of one signature): the first
/// `INLINE` entries sit in place and are found by a scan, the rest go to a hash map.
pub(crate) struct SmallMap<K, V> {
    inline: [Option<(K, V)>; INLINE],
    spill: crate::fxhash::HashMap<K, V>,
}
const INLINE: usize = 4;

impl<K: Copy + Eq + std::hash::Hash, V: Copy> SmallMap<K, V> {
    pub(crate) fn new() -> Self { Self { inline: [None; INLINE], spill: Default::default() } }
    pub(crate) fn get(&self, k: K) -> Option<V> {
        for e in &self.inline {
            match e { Some((key, v)) if *key == k => return Some(*v), Some(_) => {} None => return None }
        }
        self.spill.get(&k).copied()
    }
    /// Adds an entry; false: the key has one already, which stays.
    pub(crate) fn insert(&mut self, k: K, v: V) -> bool {
        for e in &mut self.inline {
            match e {
                Some((key, _)) if *key == k => return false,
                Some(_) => {}
                None => { *e = Some((k, v)); return true; }
            }
        }
        match self.spill.entry(k) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(e) => { e.insert(v); true }
        }
    }
    pub(crate) fn get_or_insert_with(&mut self, k: K, make: impl FnOnce() -> V) -> V {
        if let Some(v) = self.get(k) { return v; }
        let v = make();
        self.insert(k, v);
        v
    }
}

/// Replaces the variables of one removed binder. Callbacks return values in the
/// scope *outside* that binder; escaping variables in them are shifted under any
/// nested binders. Each distinct variable is passed to its callback once.
pub struct BoundVarReplacer<R, T> {
    regions: R,
    types: T,
    region_cache: SmallMap<BoundVar, RegionId>,
    type_cache: SmallMap<BoundTy, TyId>,
    folded: SmallMap<(DebruijnIndex, TyId), TyId>,
}

impl<R, T> BoundVarReplacer<R, T>
where R: FnMut(BoundVar) -> RegionId, T: FnMut(BoundTy) -> TyId {
    pub fn new(regions: R, types: T) -> Self {
        Self { regions, types, region_cache: SmallMap::new(), type_cache: SmallMap::new(), folded: SmallMap::new() }
    }

    /// `value` is the binder's payload (the binder itself has been skipped).
    /// For FnPtr, pass its inputs/output individually using this same replacer,
    /// or pack them in a tuple. Passing a FnPtr visits its binder as a nested one.
    /// A replacer belongs to one binder and one Types interner.
    pub fn instantiate(&mut self, tys: &Types, value: TyId) -> TyId {
        self.fold_ty(tys, value, 0)
    }
}

impl<R, T> TypeFolder for BoundVarReplacer<R, T>
where R: FnMut(BoundVar) -> RegionId, T: FnMut(BoundTy) -> TyId {
    fn fold_ty(&mut self, tys: &Types, t: TyId, depth: DebruijnIndex) -> TyId {
        if !tys.has_vars_bound_at_or_above(t, depth) { return t; }
        match tys.kind(t) {
            TyKind::Bound(d, b) if *d == depth => {
                let replacement = self.type_cache.get_or_insert_with(*b, || (self.types)(*b));
                tys.shift_in(replacement, depth)
            }
            TyKind::Bound(d, b) if *d > depth => tys.intern(TyKind::Bound(d - 1, *b)),
            _ => {
                if let Some(t) = self.folded.get((depth, t)) { return t; }
                let result = super_fold_ty(tys, t, self, depth);
                self.folded.insert((depth, t), result);
                result
            }
        }
    }
    fn fold_region(&mut self, tys: &Types, r: RegionId, depth: DebruijnIndex) -> RegionId {
        match tys.region_kind(r) {
            RegionKind::ReBound(d, v) if d == depth => {
                let replacement = self.region_cache.get_or_insert_with(v, || (self.regions)(v));
                match tys.region_kind(replacement) {
                    RegionKind::ReBound(d, v) => tys.intern_region(RegionKind::ReBound(
                        d.checked_add(depth).expect("bound region index overflow"), v)),
                    _ => replacement,
                }
            }
            RegionKind::ReBound(d, v) if d > depth => tys.intern_region(RegionKind::ReBound(d - 1, v)),
            _ => r,
        }
    }
}

impl Types {
    pub fn fold_with(&self, t: TyId, folder: &mut impl TypeFolder) -> TyId { folder.fold_ty(self, t, 0) }

    /// Introduce binders outside `t`, shifting only its escaping type/region vars.
    pub fn shift_in(&self, t: TyId, amount: u32) -> TyId {
        if amount == 0 { t } else { self.fold_with(t, &mut Shifter { amount, out: false }) }
    }

    /// rustc's `shift_vars` operation.
    pub fn shift_vars(&self, t: TyId, amount: u32) -> TyId { self.shift_in(t, amount) }

    /// Remove empty binder levels outside `t`. Panics if a variable refers to
    /// a removed level; use instantiation when those levels bind variables.
    pub fn shift_out(&self, t: TyId, amount: u32) -> TyId {
        if amount == 0 { t } else { self.fold_with(t, &mut Shifter { amount, out: true }) }
    }

    /// Instantiate one skipped binder's payload; nested binders remain intact.
    pub fn instantiate_bound_vars(&self, value: TyId, regions: impl FnMut(BoundVar) -> RegionId,
        types: impl FnMut(BoundTy) -> TyId) -> TyId {
        BoundVarReplacer::new(regions, types).instantiate(self, value)
    }

    /// Region-only instantiation, like rustc's instantiate_bound_regions.
    /// Panics if the removed binder also binds a type variable.
    pub fn instantiate_bound_regions(&self, value: TyId, regions: impl FnMut(BoundVar) -> RegionId) -> TyId {
        self.instantiate_bound_vars(value, regions, |b| panic!("unexpected bound type in region-only instantiation: {b:?}"))
    }

    /// Instantiate one skipped binder with universally quantified type and
    /// region placeholders. The caller allocates/passes the fresh universe.
    pub fn instantiate_binder_with_placeholders(&self, value: TyId, universe: UniverseIndex) -> TyId {
        self.instantiate_bound_vars(value,
            |var| self.intern_region(RegionKind::RePlaceholder { universe, var }),
            |b| self.intern(TyKind::Placeholder(PlaceholderType { universe, bound: b.var })))
    }
}

pub fn super_fold_const<F: TypeFolder + ?Sized>(tys: &Types, ct: Const, f: &mut F, depth: DebruijnIndex) -> Const {
    let kind = match tys.const_kind(ct) {
        ConstKind::Alias(rigid, mut alias) => {
            let fold = |f: &mut F, arg: GenericArg| match arg {
                GenericArg::Type(ty) => GenericArg::Type(f.fold_ty(tys, ty, depth)),
                GenericArg::Lifetime(region) => GenericArg::Lifetime(f.fold_region(tys, region, depth)),
                GenericArg::Const(ct) => GenericArg::Const(f.fold_const(tys, ct, depth)),
            };
            // (an unchanged list is kept, not interned again)
            match fold_elems(tys.list(alias.args), |a| fold(f, a), |n| tys.mk_list(n)) {
                Some(args) => alias.args = args,
                None => return ct,
            }
            ConstKind::Alias(rigid, alias)
        }
        ConstKind::Value(value) => {
            let ty = f.fold_ty(tys, value.ty, depth);
            let valtree = value.valtree.try_to_branch(tys)
                .and_then(|b| fold_elems(b, |ct| f.fold_const(tys, ct, depth), |n| ValTree::from_branches(tys, n)))
                .unwrap_or(value.valtree);
            if ty == value.ty && valtree == value.valtree { return ct; }
            ConstKind::Value(Value { ty, valtree })
        }
        _ => return ct,
    };
    tys.intern_const(kind)
}

// ported from N:rustc_type_ir/src/fold.rs:594-722 @8d1a764
impl Types {
    pub fn set_aliases_to_non_rigid(&self, ty: TyId) -> TyId {
        struct RigidnessFolder;
        impl TypeFolder for RigidnessFolder {
            fn fold_ty(&mut self, tys: &Types, ty: TyId, depth: u32) -> TyId {
                // fold.rs:643-656 RigidnessFoldMode::needs_change: nothing to change in a type
                // without aliases (nightly's has_rigid_aliases; HAS_ALIAS records any alias, a
                // superset, so the answer is the same)
                if !tys.flags(ty).intersects(crate::types::TypeFlags::HAS_ALIAS) { return ty; }
                let ty = super_fold_ty(tys, ty, self, depth);
                match tys.kind(ty) { TyKind::Alias(_, alias) => tys.intern(TyKind::Alias(crate::consts::IsRigid::No, alias.clone())), _ => ty }
            }
            fn fold_const(&mut self, tys: &Types, ct: crate::consts::Const, depth: u32) -> crate::consts::Const {
                let ct = super_fold_const(tys, ct, self, depth);
                match tys.const_kind(ct) { crate::consts::ConstKind::Alias(_, alias) => tys.intern_const(crate::consts::ConstKind::Alias(crate::consts::IsRigid::No, alias)), _ => ct }
            }
        }
        RigidnessFolder.fold_ty(self, ty, 0)
    }
}

#[test]
fn instance_fold_visits_each_element_once_and_only_interns_changes() {
    for n in [0, 1, 8, 9, 64] {
        let old: Vec<_> = (0..n).collect();
        for change in 0..=n {
            let mut next = 0;
            let folded = fold_elems(&old, |v| {
                assert_eq!(v, next);
                next += 1;
                if v >= change { v + 1 } else { v }
            }, |v| v.to_vec());
            assert_eq!(next, n);
            let expected = (change < n).then(|| (0..=n).filter(|&v| v != change).collect::<Vec<_>>());
            assert_eq!(folded, expected);
        }
    }
}

#[test]
fn bound_var_replacer_asks_once_per_variable_inline_and_spilled() {
    let tys = Types::new();
    let bound = |var: u32| tys.intern(TyKind::Bound(0, BoundTy { var: BoundVar(var), kind: BoundTyKind::Anon }));
    let region = |var: u32| tys.intern(TyKind::Ref(false, tys.u32_, tys.intern_region(RegionKind::ReBound(0, BoundVar(var)))));
    let param = |var: u32| tys.intern(TyKind::Param(var));
    let early = |var: u32| tys.intern_region(RegionKind::ReEarlyParam(var));
    for n in [1, 4, 5, 40] {
        // every variable twice, each time in a type of its own
        let wrap = |t: TyId, outer: bool| if outer { tys.intern(TyKind::Slice(t)) } else { t };
        let each = |ty: &dyn Fn(u32) -> TyId, reg: &dyn Fn(u32) -> TyId| {
            let list: Vec<TyId> = [false, true].iter().flat_map(|&o| (0..n).flat_map(move |v| [(v, o, true), (v, o, false)]))
                .map(|(v, o, t)| wrap(if t { ty(v) } else { reg(v) }, o)).collect();
            tys.intern(TyKind::Tuple(tys.mk_list(&list)))
        };
        let (mut regions, mut types) = (Vec::new(), Vec::new());
        let mut replacer = BoundVarReplacer::new(|v: BoundVar| { regions.push(v.0); early(v.0) }, |b: BoundTy| { types.push(b.var.0); param(b.var.0) });
        let out = replacer.instantiate(&tys, each(&bound, &region));
        assert_eq!(replacer.type_cache.spill.is_empty() && replacer.region_cache.spill.is_empty(), n <= 4);
        assert_eq!(out, each(&param, &|v| tys.intern(TyKind::Ref(false, tys.u32_, early(v)))));
        assert_eq!((regions, types), ((0..n).collect::<Vec<_>>(), (0..n).collect::<Vec<_>>()));
    }
}

#[test]
fn small_map_keeps_the_first_value_of_a_key() {
    let mut m = SmallMap::new();
    for k in 0..12u32 {
        assert_eq!(m.get(k), None);
        assert!(m.insert(k, k * 2));
        assert_eq!(m.spill.capacity() == 0, k < 4, "the first four entries take no heap");
    }
    for k in 0..12 { assert!(!m.insert(k, 99)); assert_eq!(m.get(k), Some(k * 2)); }
}
