//! Structural const qualification and its flow-sensitive propagation:
//! rustc_const_eval/src/check_consts/{qualifs,resolver}.rs (1.97.1).
//!
//! A "qualif"(-ication) is a way to look for something "bad" in the MIR that would disqualify some
//! code for promotion or prevent it from evaluating at compile time. Const checking and promotion
//! use a value-based analysis (not a type-based one): qualifications propagate structurally across
//! locals; a local (or a projection of a local) assigned a qualified value becomes qualified.
//!
//! Differences from rustc, all about Relax's std and what a query can answer:
//! - `NeedsNonConstDrop` equals `NeedsDrop` unless the crate enables `const_destruct` or
//!   `const_precise_live_drops` (Relax has no `const Drop`/`[const] Destruct` impls: no drop is const).
//! - The qualifs of another constant's value come from a `ConstQualifsProvider` (rustc: the
//!   `mir_const_qualif` query on that constant's MIR); a provider that cannot answer blocks the check.
//! - A body with unresolved types, error types or coroutine locals is `Blocked` up front, so the
//!   `in_*` functions are infallible.
use super::const_check::ConstCx;
use crate::mir::visit::Visitor;
use crate::mir::*;
use crate::program::{DefId, Program};
use crate::tcx::{Tcx, TypingEnv};
use crate::types::{TyId, TyKind, TypeFlags};

/// A question the pass cannot answer for this body: the body is unchecked, never accepted or rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked(pub &'static str);

/// rustc_middle `ConstQualifs`: the qualifs of a const body's return place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConstQualifs {
    pub has_mut_interior: bool,
    /// Whether the return value cannot be shared across threads, for rustc issue 49206.
    pub not_sync: bool,
    pub needs_drop: bool,
    pub needs_non_const_drop: bool,
    pub tainted_by_errors: bool,
}

/// `tcx.mir_const_qualif(def)` for the constants a body names (checked at S11 by building and
/// checking that constant's MIR, with cycle detection).
pub trait ConstQualifsProvider {
    fn mir_const_qualif(&self, def: DefId) -> Result<ConstQualifs, Blocked>;
}

/// The provider that knows nothing: referring to a constant's value blocks the check.
pub struct NoProvider;
impl ConstQualifsProvider for NoProvider {
    fn mir_const_qualif(&self, _def: DefId) -> Result<ConstQualifs, Blocked> {
        Err(Blocked("no constant qualification provider"))
    }
}

/// qualifs.rs:`in_any_value_of_ty`.
pub fn in_any_value_of_ty(cx: &ConstCx<'_>, ty: TyId, tainted_by_errors: bool) -> ConstQualifs {
    in_any_value_of_ty_in_env(cx.prog, cx.tcx, cx.env, ty, cx.features.const_drops, tainted_by_errors)
}

pub(crate) fn in_any_value_of_ty_in_env(prog: &Program, tcx: &Tcx, env: TypingEnv, ty: TyId, const_drops: bool, tainted_by_errors: bool) -> ConstQualifs {
    let needs_drop = tcx.needs_drop(prog, env, ty);
    ConstQualifs {
        has_mut_interior: has_mut_interior(prog, tcx, env, ty),
        not_sync: !is_sync(prog, tcx, env, ty),
        needs_drop,
        needs_non_const_drop: !const_drops && needs_drop,
        tainted_by_errors,
    }
}

/// Whether the types of `body` can be qualified at all: no error or inference types and no
/// (a coroutine is qualified conservatively: it needs drop and has interior mutability).
pub fn check_body_types(cx: &ConstCx<'_>) -> Result<(), Blocked> {
    for &ty in cx.body.local_decls.tys() {
        let flags = cx.tcx.tys.flags(ty);
        if flags.intersects(TypeFlags::HAS_ERROR) || flags.intersects(TypeFlags::HAS_NON_REGION_INFER) {
            return Err(Blocked("unresolved type in constant qualification"));
        }
    }
    Ok(())
}

/// qualifs.rs:`trait Qualif`.
pub trait Qualif {
    /// Whether this `Qualif` is cleared when a local is moved from.
    const IS_CLEARED_ON_MOVE: bool = false;

    /// Whether this `Qualif` might be evaluated after the promotion and can encounter a promoted.
    const ALLOW_PROMOTED: bool = false;

    /// Extracts the field of `ConstQualifs` that corresponds to this `Qualif`.
    fn in_qualifs(qualifs: &ConstQualifs) -> bool;

    /// Returns `true` if *any* value of the given type could possibly have this `Qualif`.
    ///
    /// This function determines `Qualif`s when we cannot do a value-based analysis. Since qualif
    /// propagation is context-insensitive, this includes function arguments and values returned
    /// from a call to another function.
    ///
    /// It also determines the `Qualif`s for primitive types.
    fn in_any_value_of_ty(cx: &ConstCx<'_>, ty: TyId) -> bool;

    /// Returns `true` if the `Qualif` is structural in an ADT's fields, i.e. if we may recurse into
    /// an operand *value* to determine whether it has this `Qualif`.
    ///
    /// If this returns false, `in_any_value_of_ty` will be invoked to determine the final qualif
    /// for this ADT.
    fn is_structural_in_adt_value(cx: &ConstCx<'_>, adt: DefId) -> bool;
}

fn has_mut_interior(prog: &Program, tcx: &Tcx, env: TypingEnv, ty: TyId) -> bool {
    // Avoid selecting for `UnsafeCell`.
    matches!(*tcx.tys.kind(ty), TyKind::Adt(d, ..) if tcx.adts.get(&d).is_some_and(|a| a.is_unsafe_cell()))
        || !tcx.is_freeze(prog, env, ty)
}

/// Constant containing interior mutability (`UnsafeCell<T>`). This must be ruled out to make sure
/// that evaluating the constant at compile-time and at *any point* during the run-time would
/// produce the same result. In particular, promotion of temporaries must not change program
/// behavior; if the promoted could be written to, that would be a problem.
pub struct HasMutInterior;

impl Qualif for HasMutInterior {
    fn in_qualifs(qualifs: &ConstQualifs) -> bool {
        qualifs.has_mut_interior
    }

    fn in_any_value_of_ty(cx: &ConstCx<'_>, ty: TyId) -> bool {
        has_mut_interior(cx.prog, cx.tcx, cx.env, ty)
    }

    fn is_structural_in_adt_value(cx: &ConstCx<'_>, adt: DefId) -> bool {
        // Exactly one type, `UnsafeCell`, has the `HasMutInterior` qualif inherently. It arises
        // structurally for all other types.
        !cx.tcx.adts.get(&adt).is_some_and(|a| a.is_unsafe_cell())
    }
}

/// A value that cannot be shared across threads: rustc issue 49206. Promotion in a function shares
/// one allocation, so it needs a static's `Sync` requirement (rustc_hir_analysis/src/check/wfcheck.rs:1249).
/// Like `HasMutInterior` (rustc_const_eval/src/check_consts/qualifs.rs:79), this follows values so
/// empty arrays and absent enum payloads remain promotable without `T: Sync`.
pub struct NotSync;

/// Propagates `NotSync` through values using the `HasMutInterior` defaults for moves and promoteds
/// (rustc_const_eval/src/check_consts/qualifs.rs:81).
impl Qualif for NotSync {
    /// Reads the constant's value qualification so uses of named constants preserve it.
    fn in_qualifs(qualifs: &ConstQualifs) -> bool {
        qualifs.not_sync
    }

    /// Requires definite `Sync` when only the type, rather than its value, is known.
    fn in_any_value_of_ty(cx: &ConstCx<'_>, ty: TyId) -> bool {
        !is_sync(cx.prog, cx.tcx, cx.env, ty)
    }

    /// Recurses only when `Sync` follows actual fields: `PhantomData` holds no parameter value,
    /// and either polarity of explicit impl overrides structural auto-trait reasoning
    /// (rustc_middle/src/ty/trait_def.rs:139 selects relevant impls).
    fn is_structural_in_adt_value(cx: &ConstCx<'_>, adt: DefId) -> bool {
        let Some(sync) = cx.tcx.lang_items.get(crate::lang_items::LangItem::Sync) else { return false };
        !cx.tcx.adts.get(&adt).is_some_and(|a| a.is_phantom_data())
            && !cx.tcx.trait_impls.get(&(crate::tcx::TyKey::Adt(adt), sync)).is_some_and(|impls| !impls.is_empty())
    }
}

/// Proves `Sync` modulo regions (rustc_ty_utils/src/common_traits.rs:47), accepting only a definite
/// solver answer. Primitive const items are common, so their known `Sync` needs no solver call.
fn is_sync(prog: &Program, tcx: &Tcx, env: TypingEnv, ty: TyId) -> bool {
    if matches!(tcx.tys.kind(ty), TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Str | TyKind::Never) {
        return true;
    }
    let Some(sync) = tcx.lang_items.get(crate::lang_items::LangItem::Sync) else { return false };
    tcx.type_implements_trait(prog, env, crate::next_solver::TraitRef { def_id: sync, args: tcx.tys.mk_list(&[crate::consts::GenericArg::Type(ty)]) }).must_apply_modulo_regions()
}

/// Constant containing an ADT that implements `Drop`. This must be ruled out because implicit
/// promotion would remove side-effects that occur as part of dropping that value. N.B., the
/// implicit promotion has to reject const Drop implementations because even if side-effects are
/// ruled out through other means, the execution of the drop could diverge.
pub struct NeedsDrop;

impl Qualif for NeedsDrop {
    const IS_CLEARED_ON_MOVE: bool = true;
    const ALLOW_PROMOTED: bool = true;

    fn in_qualifs(qualifs: &ConstQualifs) -> bool {
        qualifs.needs_drop
    }

    fn in_any_value_of_ty(cx: &ConstCx<'_>, ty: TyId) -> bool {
        cx.tcx.needs_drop(cx.prog, cx.env, ty)
    }

    fn is_structural_in_adt_value(cx: &ConstCx<'_>, adt: DefId) -> bool {
        cx.tcx.adt_destructor(adt).is_none()
    }
}

/// Constant containing an ADT that implements non-const `Drop`. This must be ruled out because we
/// cannot run `Drop` during compile-time.
pub struct NeedsNonConstDrop;

impl Qualif for NeedsNonConstDrop {
    const IS_CLEARED_ON_MOVE: bool = true;
    const ALLOW_PROMOTED: bool = true;

    fn in_qualifs(qualifs: &ConstQualifs) -> bool {
        qualifs.needs_non_const_drop
    }

    fn in_any_value_of_ty(cx: &ConstCx<'_>, ty: TyId) -> bool {
        // Relax has no const `Drop` impls: with `const_destruct` no drop is judged, without it every
        // drop is non-const.
        !cx.features.const_drops && NeedsDrop::in_any_value_of_ty(cx, ty)
    }

    fn is_structural_in_adt_value(cx: &ConstCx<'_>, adt: DefId) -> bool {
        // As soon as an ADT has a destructor, the drop becomes non-structural in its value: the
        // destructor may modify the operand being dropped.
        cx.tcx.adt_destructor(adt).is_none()
    }
}

/// The type of the value an `Operand` produces.
pub fn operand_ty(cx: &ConstCx<'_>, operand: &Operand) -> TyId {
    match operand {
        Operand::Copy(place) | Operand::Move(place) => place_ty(cx, place),
        Operand::Constant(c) => cx.body.arena[*c].const_.ty(&cx.tcx.tys),
        Operand::RuntimeChecks(_) => cx.tcx.tys.bool_,
    }
}

pub fn place_ty(cx: &ConstCx<'_>, place: &Place) -> TyId {
    place_prefix_ty(cx, place, cx.body.arena.projs.len(place.proj))
}

/// The type of `place` after its first `n` projection elements.
pub fn place_prefix_ty(cx: &ConstCx<'_>, place: &Place, n: usize) -> TyId {
    let mut ty = PlaceTy::from_ty(cx.body.local_decls.ty(place.local));
    for elem in &cx.body.arena.projs.elems(place.proj)[..n] {
        ty = ty.projection_ty(cx.tcx, elem).expect("ill-typed place in const checking");
    }
    ty.ty
}

/// A place with a `Deref` projection (O(1)).
pub fn is_indirect(projs: &ProjTable, place: &Place) -> bool {
    projs.is_indirect(place.proj)
}

// FIXME: Use `mir::visit::Visitor` for the `in_*` functions if/when it supports early return.

/// Returns `true` if this `Rvalue` contains qualif `Q`.
pub fn in_rvalue<Q: Qualif, F: FnMut(Local) -> bool>(cx: &ConstCx<'_>, in_local: &mut F, rvalue: &Rvalue) -> bool {
    match rvalue {
        // a thread-local pointer is a raw pointer/reference: neither drops nor has interior mutability
        Rvalue::ThreadLocalRef(_) => false,

        Rvalue::Discriminant(place) => in_place::<Q, _>(cx, in_local, place),

        Rvalue::CopyForDeref(place) => in_place::<Q, _>(cx, in_local, place),

        Rvalue::Use(operand) | Rvalue::Repeat(operand, _) | Rvalue::UnaryOp(_, operand) | Rvalue::Cast(_, operand, _) => in_operand::<Q, _>(cx, in_local, operand),

        Rvalue::BinaryOp(_, ops) => in_operand::<Q, _>(cx, in_local, &ops.0) || in_operand::<Q, _>(cx, in_local, &ops.1),

        Rvalue::Ref(_, _, place) | Rvalue::RawPtr(_, place) => {
            // Special-case reborrows to be more like a copy of the reference.
            if let Some((place_base, PlaceElem::Deref)) = last_projection(&cx.body.arena.projs, place) {
                let base_ty = place_ty(cx, &place_base);
                if matches!(cx.tcx.tys.kind(base_ty), TyKind::Ref(..)) {
                    return in_place::<Q, _>(cx, in_local, &place_base);
                }
            }

            in_place::<Q, _>(cx, in_local, place)
        }

        Rvalue::Aggregate(kind, operands) => {
            // Return early if we know that the struct or enum being constructed is always qualified.
            if let AggregateKind::Adt(adt, _variant, args, _, _) = cx.body.arena[*kind] {
                let is_union = cx.tcx.adts.get(&adt).is_some_and(|a| a.is_union());
                // Don't do any value-based reasoning for unions. Also, if the ADT is not structural
                // in its fields, then we cannot recurse on its fields. Instead, we fall back to
                // checking the qualif for *any* value of the ADT.
                if is_union || !Q::is_structural_in_adt_value(cx, adt) {
                    return Q::in_any_value_of_ty(cx, adt_ty(cx, adt, cx.tcx.tys.list(args)));
                }
            }

            // Otherwise, proceed structurally...
            cx.body.arena[*operands].iter().any(|o| in_operand::<Q, _>(cx, in_local, o))
        }
    }
}

/// The ADT type an `Adt` aggregate with `args` builds (type, const and lifetime arguments).
fn adt_ty(cx: &ConstCx<'_>, adt: DefId, args: &[crate::consts::GenericArg]) -> TyId {
    use crate::consts::GenericArg;
    let tys = &cx.tcx.tys;
    let mut type_args = Vec::new();
    let mut regions = Vec::new();
    for arg in args {
        match *arg {
            GenericArg::Type(ty) => type_args.push(ty),
            GenericArg::Const(ct) => type_args.push(tys.intern(TyKind::Const(ct))),
            GenericArg::Lifetime(region) => regions.push(region),
        }
    }
    tys.intern(TyKind::Adt(adt, tys.mk_list(&type_args), tys.intern_region_args(&regions)))
}

/// The place without its last projection element, and that element.
pub fn last_projection(projs: &ProjTable, place: &Place) -> Option<(Place, PlaceElem)> {
    let (rest, last) = projs.split_last(place.proj)?;
    Some((Place { local: place.local, proj: rest }, last))
}

/// Returns `true` if this `Place` contains qualif `Q`.
pub fn in_place<Q: Qualif, F: FnMut(Local) -> bool>(cx: &ConstCx<'_>, in_local: &mut F, place: &Place) -> bool {
    let elems = cx.body.arena.projs.elems(place.proj);
    let mut len = elems.len();
    while len > 0 {
        let elem = &elems[len - 1];
        if let PlaceElem::Index(index) = elem {
            if in_local(*index) {
                return true;
            }
        }

        let proj_ty = place_prefix_ty(cx, place, len);
        if !Q::in_any_value_of_ty(cx, proj_ty) {
            return false;
        }

        // `Deref` currently unconditionally "qualifies" if `in_any_value_of_ty` returns true, i.e.,
        // we treat all qualifs as non-structural for deref projections. Generally, we can say very
        // little about `*ptr` even if we know that `ptr` satisfies all sorts of properties.
        if matches!(elem, PlaceElem::Deref) {
            // We have to assume that this qualifies.
            return true;
        }

        len -= 1;
    }

    in_local(place.local)
}

/// Returns `true` if this `Operand` contains qualif `Q`.
pub fn in_operand<Q: Qualif, F: FnMut(Local) -> bool>(cx: &ConstCx<'_>, in_local: &mut F, operand: &Operand) -> bool {
    let constant = match operand {
        Operand::Copy(place) | Operand::Move(place) => return in_place::<Q, _>(cx, in_local, place),
        Operand::RuntimeChecks(_) => return Q::in_any_value_of_ty(cx, cx.tcx.tys.bool_),
        Operand::Constant(c) => &cx.body.arena[*c],
    };

    // Check the qualifs of the value of `const` items.
    if let Const::Unevaluated { def, promoted, .. } = &constant.const_ {
        // Use qualifs of the type for the promoted. Promoteds in MIR body should be possible only
        // for `NeedsNonConstDrop` with precise drop checking. This is the only const check
        // performed after the promotion. Verify that with an assertion.
        assert!(promoted.is_none() || Q::ALLOW_PROMOTED);

        // Don't peek inside trait associated constants.
        let in_trait = cx.prog.def(cx.prog.def(*def).parent).kind == crate::program::DefKind::Trait;
        if promoted.is_none() && !in_trait && matches!(cx.prog.def(*def).kind, crate::program::DefKind::Const | crate::program::DefKind::AssocConst | crate::program::DefKind::AnonConst) {
            match cx.provider.mir_const_qualif(*def) {
                Ok(qualifs) => {
                    if !Q::in_qualifs(&qualifs) {
                        return false;
                    }
                }
                // an unanswerable constant is recorded; assume the qualif (the caller reports the block)
                Err(blocked) => {
                    cx.note_blocked(blocked);
                    return true;
                }
            }
            // Just in case the type is more specific than the definition, e.g., impl associated
            // const with type parameters, take it into account.
        }
    }

    // Otherwise use the qualifs of the type.
    Q::in_any_value_of_ty(cx, constant.const_.ty(&cx.tcx.tys))
}

// ---------------------------------------------------------------------------------------------
// resolver.rs: propagating qualifs between locals

/// The state of the `FlowSensitiveAnalysis`: two sets of locals, packed in one bit set
/// (`qualif` in `0..n`, `borrow` in `n..2n`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    n: usize,
    bits: crate::mir::dataflow::BitSet,
}

impl State {
    /// Whether a local contains the qualif.
    pub fn contains(&self, local: Local) -> bool {
        self.bits.contains(local.0 as usize)
    }
    fn insert_qualif(&mut self, local: Local) {
        self.bits.insert(local.0 as usize);
    }
    fn remove_qualif(&mut self, local: Local) {
        self.bits.remove(local.0 as usize);
    }
    fn borrowed(&self, local: Local) -> bool {
        self.bits.contains(self.n + local.0 as usize)
    }
    fn insert_borrow(&mut self, local: Local) {
        self.bits.insert(self.n + local.0 as usize);
    }
    fn remove_borrow(&mut self, local: Local) {
        self.bits.remove(self.n + local.0 as usize);
    }
}

/// resolver.rs `impl JoinSemiLattice for State`: `self.qualif.join(&other.qualif) ||
/// self.borrow.join(&other.borrow)`. The `||` matters: a join that adds a qualif leaves the borrow
/// set as it was, so a block first entered with its qualifs (from bottom) has no borrows, and a move
/// there clears the qualif of a local borrowed before the block began. rustc accepts
/// `let r = &mut s; f(); s` in a `const fn` (the call ends the block) and rejects it without `f()`.
fn join_state(n: usize, state: &mut crate::mir::dataflow::BitRowMut<'_>, incoming: &crate::mir::dataflow::BitSet) -> bool {
    assert_eq!(state.domain_size(), 2 * n);
    assert_eq!(incoming.domain_size(), 2 * n);
    let dst = state.words_mut();
    let src = incoming.words();
    let q_full = n / 64;
    let q_rem = n % 64;
    let q_mask = (1u64 << q_rem) - 1;

    // Merge every qualif, including the low bits of a word shared with borrows.
    let mut q_changed = 0u64;
    for w in 0..q_full {
        let old = dst[w];
        dst[w] |= src[w];
        q_changed |= old ^ dst[w];
    }
    if q_rem != 0 {
        let old = dst[q_full];
        dst[q_full] |= src[q_full] & q_mask;
        q_changed |= old ^ dst[q_full];
    }
    if q_changed != 0 { return true; }

    // Borrow bits start above the mask. Both sets have zero padding past 2 * n.
    let mut b_changed = 0u64;
    if q_rem != 0 {
        let old = dst[q_full];
        dst[q_full] |= src[q_full] & !q_mask;
        b_changed |= old ^ dst[q_full];
    }
    for w in (q_full + usize::from(q_rem != 0))..dst.len() {
        let old = dst[w];
        dst[w] |= src[w];
        b_changed |= old ^ dst[w];
    }
    b_changed != 0
}

#[cfg(test)]
#[test]
fn qualifs_join_state_word_boundaries_match_reference() {
    use crate::mir::dataflow::{BitMatrix, BitSet};

    fn reference(n: usize, state: &mut BitSet, incoming: &BitSet) -> bool {
        let mut qualif = false;
        let mut borrows = Vec::new();
        for bit in incoming.iter() {
            if bit < n { qualif |= state.insert(bit); } else { borrows.push(bit); }
        }
        if qualif { return true; }
        let mut borrow = false;
        for bit in borrows { borrow |= state.insert(bit); }
        borrow
    }

    for n in [0, 1, 10, 63, 64, 65, 127, 128, 129] {
        let mut incoming = BitSet::new_empty(2 * n);
        let mut initial = BitSet::new_empty(2 * n);
        for i in 0..n {
            if i % 3 == 0 || i + 1 == n { incoming.insert(i); }
            if i % 3 == 1 { initial.insert(i); }
            if i % 4 == 0 || i + 1 == n { incoming.insert(n + i); }
            if i % 4 == 2 { initial.insert(n + i); }
        }
        // Also exercise a short-circuit caused solely by the last qualif bit.
        let mut last_missing = initial.clone();
        for i in 0..n.saturating_sub(1) { last_missing.insert(i); }
        if n > 0 { last_missing.remove(n - 1); }
        for mut expected in [initial, last_missing] {
            let mut matrix = BitMatrix::new_from_row(1, &expected);
            // First add qualifs, then borrows, then observe an unchanged row.
            for pass in 0..3 {
                let changed = reference(n, &mut expected, &incoming);
                assert_eq!(join_state(n, &mut matrix.row_mut(0), &incoming), changed, "change flag, n={n}, pass={pass}");
                assert_eq!(matrix.row(0), expected.as_row(), "merged bits, n={n}, pass={pass}");
            }
        }
    }
}

/// A `Visitor` that propagates qualifs between locals. This defines the transfer function of the
/// flow-sensitive analysis.
///
/// To account for indirect assignments, data flow conservatively assumes that local becomes
/// qualified immediately after it is borrowed or its address escapes. The borrow must allow for
/// mutation, which includes shared borrows of places with interior mutability. The type of borrowed
/// place must contain the qualif.
struct TransferFunction<'a, Q> {
    ccx: &'a ConstCx<'a>,
    state: &'a mut State,
    _qualif: std::marker::PhantomData<Q>,
}

impl<'a, Q: Qualif> TransferFunction<'a, Q> {
    fn new(ccx: &'a ConstCx<'a>, state: &'a mut State) -> Self {
        TransferFunction { ccx, state, _qualif: std::marker::PhantomData }
    }

    fn initialize_state(&mut self) {
        self.state.bits.clear();
        for i in 1..=self.ccx.body.arg_count {
            let arg_ty = self.ccx.body.local_decls.ty_at(i as usize);
            if Q::in_any_value_of_ty(self.ccx, arg_ty) {
                self.state.insert_qualif(Local(i));
            }
        }
    }

    fn assign_qualif_direct(&mut self, place: &Place, mut value: bool) {
        debug_assert!(!is_indirect(&self.ccx.body.arena.projs, place));

        if !value {
            for n in 0..self.ccx.body.arena.projs.len(place.proj) {
                let base_ty = place_prefix_ty(self.ccx, place, n);
                let is_union = matches!(*self.ccx.tcx.tys.kind(base_ty), TyKind::Adt(d, ..) if self.ccx.tcx.adts.get(&d).is_some_and(|a| a.is_union()));
                if is_union && Q::in_any_value_of_ty(self.ccx, base_ty) {
                    value = true;
                    break;
                }
            }
        }

        match (value, place.proj.is_empty()) {
            (true, _) => self.state.insert_qualif(place.local),

            // For now, we do not clear the qualif if a local is overwritten in full by an
            // unqualified rvalue (e.g. `y = 5`). This is to be consistent with aggregates where we
            // overwrite all fields with assignments, which would not get this feature.
            (false, true) => {}

            _ => {}
        }
    }

    fn apply_call_return_effect(&mut self, place: &Place) {
        // We cannot reason about another function's internals, so use conservative type-based
        // qualification for the result of a function call.
        let return_ty = place_ty(self.ccx, place);
        let qualif = Q::in_any_value_of_ty(self.ccx, return_ty);

        if !is_indirect(&self.ccx.body.arena.projs, place) {
            self.assign_qualif_direct(place, qualif);
        }
    }

    fn address_of_allows_mutation(&self) -> bool {
        // Exact set of permissions granted by RawPtr is undecided. Conservatively assume that it
        // might allow mutation until resolution of #56604.
        true
    }

    fn ref_allows_mutation(&self, kind: BorrowKind, place: &Place) -> bool {
        match kind {
            BorrowKind::Mut { .. } => true,
            BorrowKind::Shared | BorrowKind::Fake(_) => self.shared_borrow_allows_mutation(place),
        }
    }

    /// `&` only allow mutation if the borrowed place is `!Freeze`.
    ///
    /// This assumes that it is UB to take the address of a struct field whose type is `Freeze`, then
    /// use pointer arithmetic to derive a pointer to a *different* field of that same struct whose
    /// type is `!Freeze`. If we decide that this is not UB, we will have to check the type of the
    /// borrowed **local** instead of the borrowed **place** below. See
    /// [rust-lang/unsafe-code-guidelines#134].
    ///
    /// [rust-lang/unsafe-code-guidelines#134]: https://github.com/rust-lang/unsafe-code-guidelines/issues/134
    fn shared_borrow_allows_mutation(&self, place: &Place) -> bool {
        !self.ccx.tcx.is_freeze(self.ccx.prog, self.ccx.env, place_ty(self.ccx, place))
    }
}

impl<Q: Qualif> Visitor for TransferFunction<'_, Q> {
    fn visit_operand(&mut self, arena: &MirArena, operand: &Operand, location: Location) {
        self.super_operand(arena, operand, location);

        if !Q::IS_CLEARED_ON_MOVE {
            return;
        }

        // If a local with no projections is moved from (e.g. `x` in `y = x`), record that it no
        // longer needs to be dropped.
        if let Operand::Move(place) = operand {
            if place.proj.is_empty() {
                // For backward compatibility with the MaybeMutBorrowedLocals used in an earlier
                // implementation we retain qualif if a local had been borrowed before. This might
                // not be strictly necessary since the local is no longer initialized.
                if !self.state.borrowed(place.local) {
                    self.state.remove_qualif(place.local);
                }
            }
        }
    }

    fn visit_rvalue(&mut self, arena: &MirArena, rvalue: &Rvalue, location: Location) {
        self.super_rvalue(arena, rvalue, location);

        match rvalue {
            Rvalue::RawPtr(_mt, borrowed_place) => {
                if !is_indirect(&self.ccx.body.arena.projs, borrowed_place) && self.address_of_allows_mutation() {
                    let place_ty = place_ty(self.ccx, borrowed_place);
                    if Q::in_any_value_of_ty(self.ccx, place_ty) {
                        self.state.insert_qualif(borrowed_place.local);
                        self.state.insert_borrow(borrowed_place.local);
                    }
                }
            }

            Rvalue::Ref(_, kind, borrowed_place) => {
                if !is_indirect(&self.ccx.body.arena.projs, borrowed_place) && self.ref_allows_mutation(*kind, borrowed_place) {
                    let place_ty = place_ty(self.ccx, borrowed_place);
                    if Q::in_any_value_of_ty(self.ccx, place_ty) {
                        self.state.insert_qualif(borrowed_place.local);
                        self.state.insert_borrow(borrowed_place.local);
                    }
                }
            }

            Rvalue::Cast(..)
            | Rvalue::Use(..)
            | Rvalue::CopyForDeref(..)
            | Rvalue::ThreadLocalRef(..)
            | Rvalue::Repeat(..)
            | Rvalue::BinaryOp(..)
            | Rvalue::UnaryOp(..)
            | Rvalue::Discriminant(..)
            | Rvalue::Aggregate(..) => {}
        }
    }

    fn visit_statement(&mut self, arena: &MirArena, statement: &Statement, location: Location) {
        match &statement.kind {
            StatementKind::StorageDead(local) => {
                self.state.remove_qualif(*local);
                self.state.remove_borrow(*local);
            }
            StatementKind::Assign(place, rvalue) => {
                let state = &*self.state;
                let qualif = in_rvalue::<Q, _>(self.ccx, &mut |l| state.contains(l), &arena[*rvalue]);
                if !is_indirect(&self.ccx.body.arena.projs, place) {
                    self.assign_qualif_direct(place, qualif);
                }

                // We need to assign qualifs to the left-hand side before visiting `rvalue` since
                // qualifs can be cleared on move.
                self.visit_rvalue(arena, &arena[*rvalue], location);
            }
            _ => self.super_statement(arena, statement, location),
        }
    }

    fn visit_terminator(&mut self, arena: &MirArena, terminator: &Terminator, location: Location) {
        // The effect of assignment to the return place in `TerminatorKind::Call` is not applied
        // here; that occurs in `apply_call_return_effect`.

        // We ignore borrow on drop because custom drop impls are not allowed in consts.
        self.super_terminator(arena, terminator, location);
    }
}

/// resolver.rs `FlowSensitiveAnalysis`: the transfer function of `Q` as a forward analysis of the
/// dataflow engine over the packed `State` bits, joined by `join_state`.
struct FlowSensitiveAnalysis<'a, Q> {
    ccx: &'a ConstCx<'a>,
    n: usize,
    _qualif: std::marker::PhantomData<Q>,
}

impl<Q: Qualif> FlowSensitiveAnalysis<'_, Q> {
    fn transfer(&self, bits: &mut crate::mir::dataflow::BitSet, apply: impl FnOnce(&mut TransferFunction<'_, Q>)) {
        let mut state = State { n: self.n, bits: std::mem::replace(bits, crate::mir::dataflow::BitSet::new_empty(0)) };
        apply(&mut TransferFunction::new(self.ccx, &mut state));
        *bits = state.bits;
    }
}

impl<Q: Qualif> crate::mir::dataflow::Analysis for FlowSensitiveAnalysis<'_, Q> {
    fn bottom_value(&self, _body: &Body) -> crate::mir::dataflow::BitSet {
        crate::mir::dataflow::BitSet::new_empty(2 * self.n)
    }
    fn initialize_start_block(&self, _body: &Body, state: &mut crate::mir::dataflow::BitSet) {
        self.transfer(state, |t| t.initialize_state());
    }
    fn join(&self, state: &mut crate::mir::dataflow::BitRowMut<'_>, incoming: &crate::mir::dataflow::BitSet) -> bool {
        join_state(self.n, state, incoming)
    }
    fn apply_primary_statement_effect(&self, state: &mut crate::mir::dataflow::BitSet, stmt: &Statement, at: Location) {
        self.transfer(state, |t| t.visit_statement(&self.ccx.body.arena, stmt, at));
    }
    fn apply_primary_terminator_effect(&self, state: &mut crate::mir::dataflow::BitSet, arena: &MirArena, term: &Terminator, at: Location) -> crate::mir::dataflow::TerminatorEdges {
        self.transfer(state, |t| t.visit_terminator(arena, term, at));
        crate::mir::dataflow::TerminatorEdges::for_terminator(arena, term)
    }
    fn apply_call_return_effect(&self, state: &mut crate::mir::dataflow::BitSet, _block: BasicBlock, place: crate::mir::dataflow::CallReturnPlaces) {
        let (crate::mir::dataflow::CallReturnPlaces::Call(place) | crate::mir::dataflow::CallReturnPlaces::Yield(place)) = place;
        self.transfer(state, |t| t.apply_call_return_effect(&place));
    }
}

/// The dataflow results of one qualif over a body: the state at the entry of every reachable block.
pub struct QualifResults<Q> {
    entry: Vec<Option<State>>,
    /// The cursor: the block, the number of its statements already applied, and the state there.
    cursor: std::cell::RefCell<Option<(usize, usize, State)>>,
    _qualif: std::marker::PhantomData<Q>,
}

impl<Q: Qualif> QualifResults<Q> {
    /// Iterates the flow-sensitive analysis of `Q` to its fixpoint with the dataflow engine
    /// (rustc's `FlowSensitiveAnalysis` through `iterate_to_fixpoint`): every block starts at
    /// bottom and is visited in reverse postorder, which `join_state` depends on since it is not a
    /// union. A call's return effect applies on its return edge only.
    pub fn compute(ccx: &ConstCx<'_>) -> Self {
        let body = ccx.body;
        let analysis = FlowSensitiveAnalysis::<Q> { ccx, n: body.local_decls.len(), _qualif: std::marker::PhantomData };
        let results = crate::mir::dataflow::iterate_to_fixpoint(body, &analysis);
        let entry = (0..body.basic_blocks.len() as u32).map(BasicBlock)
            .map(|b| results.is_reachable(b).then(|| State { n: analysis.n, bits: results.entry_state(b).to_bitset() }))
            .collect();
        QualifResults { entry, cursor: std::cell::RefCell::new(None), _qualif: std::marker::PhantomData }
    }

    /// Whether `local` has the qualif just before the primary effect at `location`
    /// (`seek_before_primary_effect`). Unreachable blocks have no qualifs. The cursor resumes from
    /// where the last query stopped when it is in the same block, at or before this statement.
    pub fn contains_before(&self, ccx: &ConstCx<'_>, local: Local, location: Location) -> bool {
        let block_index = location.block.0 as usize;
        let Some(entry) = &self.entry[block_index] else { return false };
        let mut cursor = self.cursor.borrow_mut();
        let (mut next, mut state) = match cursor.take() {
            Some((block, next, state)) if block == block_index && next <= location.statement_index => (next, state),
            _ => (0, entry.clone()),
        };
        let block = &ccx.body.basic_blocks[block_index];
        while next < location.statement_index {
            TransferFunction::<Q>::new(ccx, &mut state).visit_statement(&ccx.body.arena, &block.statements[next], Location { block: location.block, statement_index: next });
            next += 1;
        }
        let contains = state.contains(local);
        *cursor = Some((block_index, next, state));
        contains
    }
}
