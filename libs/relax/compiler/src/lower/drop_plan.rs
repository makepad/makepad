//! Canonical drop plans (W2.2a): the drop glue of a sized type described by what it does -- which
//! destructor it calls, which fields it drops at which offsets, how an enum's tag picks the
//! variant -- and not by the type. Two types whose drops do the same share one plan, and so one
//! slot: `FnKey::Glue(GLUE_DROP_PLAN_BASE | plan, ())` (jit/model.rs). `mono_fold`'s
//! `canonicalize_fn_key` rewrites a drop glue key here (`canonicalize_drop_glue`), so every
//! caller of the same plan reaches the same code.
//!
//! A plan names its callees by canonical keys (a child plan by its index, any other drop by its
//! folded `FnKey`), so equal plans are equal values whatever order a run met their types in; the
//! disk cache writes a plan's structure, never its index (cache.rs `KeyKind::DropPlan`).
//!
//! Only a type whose drop cannot change under a key is planned (`mono_fold::is_fold_safe_ty`:
//! never a type a live session can edit, a provided crate's type, an open or erroneous type).
//! A type a live session watches keeps its own glue key, but its glue runs the code of the slot
//! its plan folds to (`live_glue_key`, W2.2c: jit/install.rs `spcs_alias` makes it an alias of
//! that slot); an edit of the type detaches it (reload/transaction/invalidate.rs).
//! Unsized types (their glue takes the pointer's metadata), coroutines and closures keep their
//! own glue. `RELAX_NO_DROP_PLAN` turns plans off (mono_fold's wrapper unwrap stays);
//! `RELAX_SHAPE_VERIFY=1` checks each plan a type folds to against the type's own drop
//! (`verify_ty`) and panics on a mismatch.

use super::*;
use super::mono_fold::is_fold_safe_ty;
use std::fmt::Write as _;
use crate::jit::{drop_plan_glue, drop_plan_id, is_drop_plan_glue, DropPlanId, GLUE_DROP, GLUE_DROP_PLAN_BASE};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// How many struct/tuple levels a field is flattened through.
const FLATTEN_MAX_DEPTH: u32 = 8;
/// A field is flattened into its parent's steps only when it drops in at most this many.
const FLATTEN_MAX_STEPS: usize = 2;
/// Arrays up to this length are planned, their drop ladder unrolled; the glue of a longer one
/// is a loop (glue.rs).
pub(super) const ARRAY_MAX: u64 = 32;
/// How deep plans nest while one is built (types nest no deeper in practice).
const BUILD_MAX_DEPTH: u32 = 64;

/// Types whose drop glue folded to a plan (memo misses).
static FOLDED: AtomicU64 = AtomicU64::new(0);
/// Plans `RELAX_SHAPE_VERIFY` checked, and how many disagreed with their type's drop.
static VERIFIED: AtomicU64 = AtomicU64::new(0);
static MISMATCHES: AtomicU64 = AtomicU64::new(0);

/// What this module holds of a run, as a fresh process has it (jit::reset_statics).
pub(crate) fn reset_statics() {
    FOLDED.store(0, Ordering::Relaxed);
    VERIFIED.store(0, Ordering::Relaxed);
    MISMATCHES.store(0, Ordering::Relaxed);
}

/// Whether drop glue folds to plans (RELAX_NO_DROP_PLAN turns it off, for a comparison run).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_NO_DROP_PLAN").is_none())
}

/// RELAX_SHAPE_VERIFY=1, or this crate's tests: each type that folds to a plan is checked against
/// its own drop.
pub(crate) fn verify_on() -> bool {
    cfg!(test) || verify_asked()
}

/// RELAX_SHAPE_VERIFY=1 itself.
pub(crate) fn verify_asked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_SHAPE_VERIFY").is_some_and(|v| v == "1"))
}

/// (types folded to plans, plans verified, verification mismatches) since the run began.
pub(crate) fn stats() -> (u64, u64, u64) {
    (FOLDED.load(Ordering::Relaxed), VERIFIED.load(Ordering::Relaxed), MISMATCHES.load(Ordering::Relaxed))
}

/// Canonical callee target inside a DropPlan.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum DropCallee {
    /// Another interned canonical DropPlan (by index in `Unit::drop_plans`).
    Plan(DropPlanId),
    /// A concrete key: a drop glue that is not planned (`FnKey::Glue(GLUE_DROP, t)`). Never
    /// `FnKey::Glue(GLUE_DROP, ())` (a step that drops nothing is left out).
    Key(Box<FnKey>),
}

/// One field/element drop action inside a `DropPlan`.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DropStep {
    /// Byte offset from `p: *mut Self`.
    pub off: u32,
    pub callee: DropCallee,
    /// `options.unwind && u.drop_may_unwind(ft)`.
    pub may_unwind: bool,
    /// `Some((size, align))` for a packed struct's field, moved to an aligned temporary and
    /// dropped there (glue.rs drop_glue_body, rustc add_moves_for_packed_drops).
    pub packed_copy: Option<(u32, u32)>,
    /// `1` for a single field; `> 1` for `[E; N]`, element `i` at `off + i * stride`.
    pub count: u32,
    pub stride: u32,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct UserDrop {
    /// Canonical `FnKey::Inst(dtor.did, iargs)` for `<Self as Drop>::drop`.
    pub key: Box<FnKey>,
    pub may_unwind: bool,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum EnumDropKind {
    /// `TagEnc::Direct`: the variants with a step, sorted by their tag value.
    Direct {
        tag_off: u32,
        /// `(bytes, signed)` from `l.tag`: `bytes ∈ {1, 2, 4, 8}`.
        tag_bytes: u8,
        tag_signed: bool,
        /// `(variant_key(..).signed_value() as u128, steps)`, ascending.
        variants: Vec<(u128, Vec<DropStep>)>,
    },
    /// `TagEnc::Niche` where only the untagged variant drops anything (`Option<String>`,
    /// `Option<Box<T>>`): it is active iff `((raw - start) & mask) > span`.
    NicheUntaggedOnly {
        tag_off: u32,
        tag_bytes: u8,
        tag_signed: bool,
        start: u128,
        /// `hi - lo` from `TagEnc::Niche`.
        span: u128,
        steps: Vec<DropStep>,
    },
    /// `TagEnc::Niche` where niche-tagged variants drop something too.
    NicheGeneral {
        tag_off: u32,
        tag_bytes: u8,
        tag_signed: bool,
        start: u128,
        span: u128,
        untagged_steps: Vec<DropStep>,
        /// `(vi - lo, steps)`, ascending.
        niche_variants: Vec<(u32, Vec<DropStep>)>,
    },
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum DropPlan {
    /// A struct, tuple, union with `Drop`, single-variant enum (`TagEnc::Single`) or array.
    Flat { user_drop: Option<UserDrop>, steps: Vec<DropStep> },
    /// A multi-variant enum (`TagEnc::Direct` or `TagEnc::Niche`).
    Enum { user_drop: Option<UserDrop>, kind: EnumDropKind },
}

/// Every planned type is laid out first, and `Layouts` holds 2^24 entries.
const MAX_PLANS: usize = 1 << 24;
const _: () = assert!(MAX_PLANS <= GLUE_DROP_PLAN_BASE as usize);
/// log2 of `by_ty`'s buckets.
const BY_TY_BITS: u32 = 14;

/// The unit's plans (`Unit::drop_plans`): an interner, and each planned type's canonical key.
/// Every read is lock-free; only interning takes a lock. Grown in the slot arena (unit-lifetime
/// state; a settle rebuild keeps it with the slots), and freed by this table's Drop.
pub struct DropPlanTable {
    plans: crate::conc::AppendVec<PlanEntry>,
    /// a fold-safe type's canonical drop glue key (canonicalize_drop_glue)
    by_ty: crate::conc::MemoMap<TyId, FnKey>,
    /// Held over `plans.push` too: equal plans get one id, and an id found here is published.
    by_plan: relax_session::sync::Mutex<crate::fxhash::HashMap<Arc<DropPlan>, DropPlanId>>,
}

struct PlanEntry {
    /// Shared with `by_plan`'s key; its count changes only when the plan is interned.
    plan: Arc<DropPlan>,
    text: std::sync::OnceLock<PlanText>,
}

impl Default for DropPlanTable {
    fn default() -> Self {
        let _s = crate::zone_alloc::slots();
        DropPlanTable {
            plans: crate::conc::AppendVec::new_slots(MAX_PLANS),
            by_ty: crate::conc::MemoMap::with_bits(BY_TY_BITS),
            by_plan: Default::default(),
        }
    }
}

impl DropPlanTable {
    /// `plan`'s index: the one an equal plan has, else a new one.
    pub fn intern(&self, plan: DropPlan) -> DropPlanId {
        let mut by_plan = self.by_plan.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = by_plan.get(&plan) {
            return id;
        }
        // Re-allocate the retained plan and its nested vectors inside `slots()` so callers in
        // compiler/burst phase never pin temporary arena blocks for the unit's lifetime.
        let _s = crate::zone_alloc::slots();
        let plan = Arc::new(plan.clone());
        let id = DropPlanId(self.plans.push(PlanEntry { plan: plan.clone(), text: Default::default() }) as u32);
        by_plan.insert(plan, id);
        id
    }

    /// A copy of plan `id`; a reader takes `get_ref`.
    pub fn get(&self, id: DropPlanId) -> DropPlan {
        self.get_ref(id).clone()
    }

    /// Plan `id` in place: an interned plan never moves or changes.
    #[inline]
    pub fn get_ref(&self, id: DropPlanId) -> &DropPlan {
        &self.plans[id.0 as usize].plan
    }

    #[inline]
    fn text(&self, id: DropPlanId) -> &std::sync::OnceLock<PlanText> {
        &self.plans[id.0 as usize].text
    }

    pub fn len(&self) -> usize {
        self.plans.len()
    }

    fn memo(&self, t: TyId) -> Option<FnKey> {
        self.by_ty.get(&t)
    }

    fn remember(&self, t: TyId, key: &FnKey) {
        // (the map's nodes are allocated in the caller's phase)
        let _s = crate::zone_alloc::slots();
        self.by_ty.insert_if_absent_hashed(crate::conc::MemoMap::<TyId, FnKey>::hash_key(&t), t, key.clone());
    }
}

fn is_unsized(u: &Unit, t: TyId) -> bool {
    u.lay.is_unsized(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t)
}

fn unit_glue(u: &Unit) -> FnKey {
    FnKey::Glue(GLUE_DROP, u.tcx.tys.unit)
}

/// The key a drop plan's slot has.
pub(crate) fn plan_key(u: &Unit, id: DropPlanId) -> FnKey {
    FnKey::Glue(drop_plan_glue(id), u.tcx.tys.unit)
}

/// The slot key of `ty`'s drop glue: `()`'s when `ty` needs no drop, the one callee a plan of a
/// single field at offset 0 is (a wrapper drops as what it wraps), a plan's key, else `ty`'s own.
/// Folding the answer again gives it back.
pub(crate) fn canonicalize_drop_glue(u: &Unit, ty: TyId) -> FnKey {
    canonicalize_d(u, u.tcx.tys.erase_regions(ty), 0)
}

fn canonicalize_d(u: &Unit, ty: TyId, depth: u32) -> FnKey {
    if let &TyKind::Shape(id) = u.tcx.tys.kind(ty) {
        use crate::types::shape::ShapeDrop;
        return match id.drop {
            ShapeDrop::Plan(plan, _) => plan_key(u, plan),
            ShapeDrop::Glue(t) => FnKey::Glue(GLUE_DROP, t),
            ShapeDrop::None => {
                assert!(!u.needs_drop_glue(ty), "drop of layout-only parameter");
                unit_glue(u)
            }
        };
    }
    if !is_fold_safe_ty(u, ty) || is_unsized(u, ty) {
        return FnKey::Glue(GLUE_DROP, ty);
    }
    if !u.needs_drop_glue(ty) {
        return unit_glue(u);
    }
    if let Some(k) = u.drop_plans.memo(ty) {
        return k;
    }
    if depth > BUILD_MAX_DEPTH {
        return FnKey::Glue(GLUE_DROP, ty);
    }
    let key = key_of_plan(u, ty, build_d(u, ty, depth));
    // (remembered first: the check below folds `ty` again)
    u.drop_plans.remember(ty, &key);
    if key != FnKey::Glue(GLUE_DROP, ty) {
        FOLDED.fetch_add(1, Ordering::Relaxed);
        if verify_on() {
            if let Err(e) = verify_ty(u, ty) {
                let (folded, verified, mismatches) = stats();
                // (an opt-in check: a mismatch stops the run, so no test passes over one)
                panic!("relax: RELAX_SHAPE_VERIFY drop plan mismatch ({mismatches} of {verified} verified, {folded} folded): {e}");
            }
        }
    }
    key
}

/// The slot key `ty`'s drop glue takes for its plan `plan`: its own without one, `()`'s for a
/// plan that does nothing, the callee of a plan that is one step at offset 0 (a wrapper drops as
/// what it wraps), else the plan's.
fn key_of_plan(u: &Unit, ty: TyId, plan: Option<DropPlan>) -> FnKey {
    match plan {
        None => FnKey::Glue(GLUE_DROP, ty),
        Some(DropPlan::Flat { user_drop: None, steps }) if steps.is_empty() => unit_glue(u),
        Some(DropPlan::Flat { user_drop: None, steps }) if steps.len() == 1 && steps[0].off == 0 && steps[0].packed_copy.is_none() && steps[0].count == 1 => {
            callee_key(u, &steps[0].callee)
        }
        Some(plan) => plan_key(u, u.drop_plans.intern(plan)),
    }
}

fn callee_key(u: &Unit, c: &DropCallee) -> FnKey {
    match c {
        DropCallee::Plan(id) => plan_key(u, *id),
        DropCallee::Key(k) => (**k).clone(),
    }
}

/// The callee that drops a `ft` (None: dropping one does nothing).
fn drop_callee(u: &Unit, ft: TyId, depth: u32) -> Option<DropCallee> {
    let k = canonicalize_d(u, u.tcx.tys.erase_regions(ft), depth + 1);
    match k {
        FnKey::Glue(g, _) if is_drop_plan_glue(g) => Some(DropCallee::Plan(drop_plan_id(g))),
        FnKey::Glue(GLUE_DROP, t) if t == u.tcx.tys.unit => None,
        k => Some(DropCallee::Key(Box::new(k))),
    }
}

/// `<ty as Drop>::drop` (glue.rs drop_glue_body's selection): Ok(None) without a destructor,
/// Ok(Some((drop, shared))) with one (`shared`: mono_fold keys it by its type argument's layout,
/// so other types share it, whether or not this one's key changed),
/// Err when the selection fails (no plan).
fn user_drop_of(u: &Unit, d: DefId, ty: TyId, unwind: bool) -> Result<Option<(UserDrop, bool)>, ()> {
    let (Some(dtor), Some(td)) = (u.tcx.adt_destructor(d), u.tcx.lang_items.get(LangItem::Drop)) else { return Ok(None) };
    let trait_ref = TraitRef::new(&u.tcx.tys, td, &[GenericArg::Type(ty)]);
    let selected = u.tcx.codegen_select_candidate(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), trait_ref).map_err(|_| ())?;
    let relax_types::next_solver::select::ImplSource::UserDefined { args, .. } = selected else { return Err(()) };
    let mut iargs = Vec::new();
    for &arg in u.tcx.tys.list(args) {
        match arg {
            GenericArg::Type(t) => iargs.push(u.tcx.tys.erase_regions(t)),
            GenericArg::Const(c) => iargs.push(u.tcx.tys.intern(TyKind::Const(c))),
            GenericArg::Lifetime(_) => {}
        }
    }
    let shared = super::mono_fold::enabled() && super::mono_fold::fold_inst_args(u, dtor.did, &iargs).is_some();
    let canonical = super::mono_fold::canonicalize_fn_key(u, FnKey::Inst(dtor.did, iargs));
    Ok(Some((UserDrop { key: Box::new(canonical), may_unwind: unwind && u.drop_may_unwind(ty) }, shared)))
}

/// The droppable fields of a plain struct or tuple a parent's steps may take in (offset, type):
/// sized, not packed, no `Drop` impl, no enum, union, Box or ManuallyDrop.
fn flatten_fields(u: &Unit, ft: TyId) -> Option<Vec<(u32, TyId)>> {
    if !is_fold_safe_ty(u, ft) || is_unsized(u, ft) || u.size_overflows(ft) || u.is_too_big(ft) {
        return None;
    }
    let tys = &u.tcx.tys;
    let fields: Vec<TyId> = match tys.kind(ft).clone() {
        TyKind::Adt(d, args, _) => {
            let adt = u.tcx.adts.get(&d)?;
            if adt.is_enum || adt.is_union || adt.repr_packed != 0 || adt.is_manually_drop() || adt.is_box() || adt.variants.len() != 1 || u.tcx.adt_destructor(d).is_some() {
                return None;
            }
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            (0..adt.variants[0].fields.len()).map(|fi| u.tcx.field_ty(&u.prog, env, d, 0, fi as u32, tys.list(args))).collect()
        }
        TyKind::Tuple(v) => tys.list(v).to_vec(),
        _ => return None,
    };
    let l = u.layout_of(ft);
    let mut out = Vec::new();
    for (fi, t) in fields.into_iter().enumerate() {
        if u.needs_drop_glue(t) {
            out.push((*l.fields.get(fi)?, t));
        }
    }
    Some(out)
}

/// The steps that drop a field `ft` at `off`: its plan's own steps in place when it is a plain
/// struct or tuple that drops in at most FLATTEN_MAX_STEPS, else one step calling its drop.
fn field_steps(u: &Unit, unwind: bool, off: u32, ft: TyId, flat_depth: u32, depth: u32, out: &mut Vec<DropStep>) -> Option<()> {
    let ft = u.tcx.tys.erase_regions(ft);
    if !u.needs_drop_glue(ft) {
        return Some(());
    }
    if flat_depth < FLATTEN_MAX_DEPTH {
        // A shape has its type's plan, whose fields stand in place here as the type's would.
        if let &TyKind::Shape(id) = u.tcx.tys.kind(ft) {
            if let crate::types::shape::ShapeDrop::Plan(plan, _) = id.drop {
                if let DropPlan::Flat { user_drop: None, steps } = u.drop_plans.get_ref(plan) {
                    let moved: Option<Vec<_>> = steps.iter().map(|st| Some(DropStep { off: off.checked_add(st.off)?, ..st.clone() })).collect();
                    if let Some(sub) = moved.filter(|sub| sub.len() <= FLATTEN_MAX_STEPS && sub.iter().all(|st| st.packed_copy.is_none() && st.count == 1)) {
                        out.extend(sub);
                        return Some(());
                    }
                }
            }
        }
        if let Some(inner) = flatten_fields(u, ft) {
            let mut sub = Vec::new();
            let all = inner.iter().all(|&(o, t)| off.checked_add(o).and_then(|a| field_steps(u, unwind, a, t, flat_depth + 1, depth + 1, &mut sub)).is_some());
            if all && sub.len() <= FLATTEN_MAX_STEPS {
                out.extend(sub);
                return Some(());
            }
        }
    }
    if let Some(callee) = drop_callee(u, ft, depth) {
        out.push(DropStep { off, callee, may_unwind: unwind && u.drop_may_unwind(ft), packed_copy: None, count: 1, stride: 0 });
    }
    Some(())
}

/// The plan of `ty`'s drop glue, or None when `ty` keeps `FnKey::Glue(GLUE_DROP, ty)`: a type
/// that is not fold-safe, unsized, a coroutine or closure, an array longer than ARRAY_MAX, an
/// enum with a 16-byte or pinned tag, or one whose plan would be its destructor alone with a key
/// no other type has (no 1-of-1 bloat: `drop_in_place<Rc<RefCell<..>>>` stays its own).
pub(crate) fn build_drop_plan(u: &Unit, ty: TyId) -> Option<DropPlan> {
    let ty = u.tcx.tys.erase_regions(ty);
    if !is_fold_safe_ty(u, ty) || is_unsized(u, ty) || !u.needs_drop_glue(ty) {
        return None;
    }
    build_d(u, ty, 0)
}

/// `build_drop_plan` for a type a live session may watch (W2.2c): its plan as it is laid out
/// now. Still none for a provided crate's type, an unsized type or a coroutine (shape.rs
/// `shape_safe_ty`); its fields that are watched are dropped by their own glue keys.
pub(crate) fn build_drop_plan_live(u: &Unit, ty: TyId) -> Option<DropPlan> {
    let ty = u.tcx.tys.erase_regions(ty);
    if !super::shape::shape_safe_ty(u, ty) || is_unsized(u, ty) || !u.needs_drop_glue(ty) {
        return None;
    }
    build_d(u, ty, 0)
}

/// The slot whose code the drop glue of `ty`, a type that keeps its own glue key only because a
/// live session watches it (W2.2c), runs: its plan's, `()`'s when it needs no drop, or the one
/// callee a wrapper drops as. None: its own code (not a watched type, no plan, plans off, or the
/// folded key is another watched type's own glue, whose code an edit replaces). Memoized for no
/// type: the answer moves with the type's text.
pub(crate) fn live_glue_key(u: &Unit, ty: TyId) -> Option<FnKey> {
    let ty = u.tcx.tys.erase_regions(ty);
    if !enabled() || !super::shape::enabled() || is_fold_safe_ty(u, ty) || !super::shape::shape_safe_ty(u, ty) || is_unsized(u, ty) {
        return None;
    }
    if !u.needs_drop_glue(ty) {
        return Some(unit_glue(u));
    }
    match key_of_plan(u, ty, build_drop_plan_live(u, ty)) {
        FnKey::Glue(GLUE_DROP, t) if !is_fold_safe_ty(u, t) => None,
        k => Some(k),
    }
}

fn build_d(u: &Unit, ty: TyId, depth: u32) -> Option<DropPlan> {
    // Only plan candidates need a layout. Laying out a closure can type-check its body.
    let fits = || !u.size_overflows(ty) && !u.is_too_big(ty);
    let unwind = u.prog.session.options.unwind;
    let tys = &u.tcx.tys;
    match tys.kind(ty).clone() {
        TyKind::Adt(d, args, _) => {
            let adt = u.tcx.adts.get(&d)?;
            if adt.tag_pin().is_some() {
                return None;
            }
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            let field = |vi: u32, fi: usize| tys.erase_regions(u.tcx.field_ty(&u.prog, env, d, vi, fi as u32, tys.list(args)));
            // A lone unshared destructor keeps its own glue. Even a field that later folds
            // to unit glue needs the ordinary walk for its child plans and memo entries.
            if u.tcx.lang_items.get(LangItem::Drop).is_some()
                && u.tcx.adt_destructor(d).is_some_and(|dt| !super::mono_fold::may_fold_destructor(u, dt.did))
                && (adt.is_union || !adt.variants.iter().enumerate().any(|(vi, v)| {
                    (0..v.fields.len()).any(|fi| u.needs_drop_glue(field(vi as u32, fi)))
                }))
            {
                return None;
            }
            if !fits() { return None; }
            let (user_drop, folded) = match user_drop_of(u, d, ty, unwind).ok()? {
                Some((ud, folded)) => (Some(ud), folded),
                None => (None, false),
            };
            // no 1-of-1 bloat: a destructor alone, under a key no other type shares
            let finish = |plan: DropPlan| match &plan {
                DropPlan::Flat { user_drop: Some(_), steps } if steps.is_empty() && !folded => None,
                _ => Some(plan),
            };
            if adt.is_union {
                return finish(DropPlan::Flat { user_drop, steps: Vec::new() });
            }
            let l = u.layout_of(ty);
            if !adt.is_enum {
                let mut steps = Vec::new();
                for fi in 0..adt.variants[0].fields.len() {
                    let ft = field(0, fi);
                    if !u.needs_drop_glue(ft) {
                        continue;
                    }
                    let off = *l.fields.get(fi)?;
                    if adt.repr_packed != 0 {
                        let fl = u.layout_of(ft);
                        if let Some(callee) = drop_callee(u, ft, depth) {
                            steps.push(DropStep { off, callee, may_unwind: unwind && u.drop_may_unwind(ft), packed_copy: Some((fl.size, fl.align)), count: 1, stride: 0 });
                        }
                    } else {
                        field_steps(u, unwind, off, ft, 0, depth, &mut steps)?;
                    }
                }
                return finish(DropPlan::Flat { user_drop, steps });
            }
            // an enum (glue.rs glue_drop_enum): no tag to read, no variant to drop
            if l.uninhabited || l.tag.is_none() && !matches!(l.enc, crate::layout::TagEnc::Single(_)) {
                return finish(DropPlan::Flat { user_drop, steps: Vec::new() });
            }
            let variant_steps = |vi: u32| -> Option<Vec<DropStep>> {
                let mut steps = Vec::new();
                let offs = l.variant_fields.get(vi as usize)?;
                for fi in 0..adt.variants.get(vi as usize)?.fields.len() {
                    field_steps(u, unwind, *offs.get(fi)?, field(vi, fi), 0, depth, &mut steps)?;
                }
                Some(steps)
            };
            let tag = |l: &Layout| match l.tag {
                Some((off, Mem::Int(bytes, signed))) if matches!(bytes, 1 | 2 | 4 | 8) => Some((off, bytes, signed)),
                _ => None,
            };
            match l.enc {
                crate::layout::TagEnc::Single(v) => finish(DropPlan::Flat { user_drop, steps: variant_steps(v)? }),
                crate::layout::TagEnc::Direct => {
                    let (tag_off, tag_bytes, tag_signed) = tag(l)?;
                    let mut variants = Vec::new();
                    for vi in 0..adt.variants.len() as u32 {
                        let steps = variant_steps(vi)?;
                        if !steps.is_empty() {
                            variants.push((variant_key(u, l, adt, vi)?.signed_value() as u128, steps));
                        }
                    }
                    variants.sort_by_key(|v| v.0);
                    if variants.is_empty() {
                        return finish(DropPlan::Flat { user_drop, steps: Vec::new() });
                    }
                    Some(DropPlan::Enum { user_drop, kind: EnumDropKind::Direct { tag_off, tag_bytes, tag_signed, variants } })
                }
                crate::layout::TagEnc::Niche { untagged, lo, hi, start } => {
                    let (tag_off, tag_bytes, tag_signed) = tag(l)?;
                    let untagged_steps = variant_steps(untagged)?;
                    let mut niche_variants = Vec::new();
                    for v in lo..=hi {
                        if v != untagged && (v as usize) < adt.variants.len() {
                            let steps = variant_steps(v)?;
                            if !steps.is_empty() {
                                niche_variants.push((v - lo, steps));
                            }
                        }
                    }
                    let span = (hi - lo) as u128;
                    if niche_variants.is_empty() {
                        if untagged_steps.is_empty() {
                            return finish(DropPlan::Flat { user_drop, steps: Vec::new() });
                        }
                        return Some(DropPlan::Enum { user_drop, kind: EnumDropKind::NicheUntaggedOnly { tag_off, tag_bytes, tag_signed, start, span, steps: untagged_steps } });
                    }
                    Some(DropPlan::Enum { user_drop, kind: EnumDropKind::NicheGeneral { tag_off, tag_bytes, tag_signed, start, span, untagged_steps, niche_variants } })
                }
            }
        }
        TyKind::Tuple(v) if fits() => {
            let l = u.layout_of(ty);
            let mut steps = Vec::new();
            for (i, ft) in tys.list(v).iter().enumerate() {
                field_steps(u, unwind, *l.fields.get(i)?, *ft, 0, depth, &mut steps)?;
            }
            Some(DropPlan::Flat { user_drop: None, steps })
        }
        TyKind::Array(e, n) if fits() => {
            let n = n.try_to_target_usize(tys)?;
            let e = tys.erase_regions(e);
            if n == 0 || !u.needs_drop_glue(e) {
                return Some(DropPlan::Flat { user_drop: None, steps: Vec::new() });
            }
            if n > ARRAY_MAX {
                return None;
            }
            let Some(callee) = drop_callee(u, e, depth) else { return Some(DropPlan::Flat { user_drop: None, steps: Vec::new() }) };
            let el = u.layout_of(e);
            let stride = crate::layout::round_up(el.size, el.align);
            Some(DropPlan::Flat { user_drop: None, steps: vec![DropStep { off: 0, callee, may_unwind: unwind && u.drop_may_unwind(e), packed_copy: None, count: n as u32, stride }] })
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- lowering

/// The body of plan glue slot `kind`: `fn(p: *mut Self)`.
pub(crate) fn plan_func(u: &mut Unit, kind: u32) -> Func {
    let name = fn_name(u, &FnKey::Glue(kind, u.tcx.tys.unit));
    let mut f = Func::new(name, 0);
    let entry = f.block();
    let p = f.vreg(Cls::I);
    f.params.push(p.into());
    f.set_param_int(p, u.ptr_bytes() as u8, false);
    let mut cur = entry;
    lower_drop_plan(u, &mut f, &mut cur, p, drop_plan_id(kind));
    f.blocks[cur as usize].term = Term::Ret0;
    f
}

fn callee_of(u: &Unit, c: &DropCallee) -> Callee {
    Callee::Fn(u.fn_id(callee_key(u, c)))
}

/// The ladder items of `steps` (glue.rs glue_drop_seq): their addresses (packed fields moved to
/// an aligned temporary first) made in block `b`. `unwind` off: no call gets an unwind edge.
fn step_items(u: &Unit, f: &mut Func, b: u32, p: VReg, steps: &[DropStep], unwind: bool, items: &mut Vec<(Callee, VReg, bool)>) {
    for s in steps {
        let c = callee_of(u, &s.callee);
        for i in 0..s.count.max(1) {
            let mut a = super::glue::addr_off(f, b, p, s.off + i * s.stride);
            if let Some((size, align)) = s.packed_copy {
                let slot = f.slot(size, align);
                let tmp = f.vreg(Cls::I);
                super::glue::push(f, b, Inst::SlotAddr(tmp, slot));
                super::glue::push(f, b, Inst::Copy(tmp, a, size));
                a = tmp;
            }
            items.push((c.clone(), a, unwind && s.may_unwind));
        }
    }
}

/// Steps `steps` as one drop ladder from block `*cur`.
fn lower_steps(u: &Unit, f: &mut Func, cur: &mut u32, p: VReg, steps: &[DropStep], unwind: bool) {
    let mut items = Vec::new();
    step_items(u, f, *cur, p, steps, unwind, &mut items);
    super::glue::glue_drop_seq(f, cur, &items);
}

/// Lowers plan `id` at `p` from block `*cur`, as glue.rs drop_glue_body lowers the type's drop:
/// the destructor first, then the fields' ladder (an enum's destructor that may unwind gets a
/// pad dropping the active variant's fields).
pub(crate) fn lower_drop_plan(u: &mut Unit, f: &mut Func, cur: &mut u32, p: VReg, id: DropPlanId) {
    let u = &*u;
    match u.drop_plans.get_ref(id) {
        DropPlan::Flat { user_drop, steps } => {
            let mut items = Vec::new();
            if let Some(ud) = user_drop {
                items.push((Callee::Fn(u.fn_id((*ud.key).clone())), p, ud.may_unwind));
            }
            step_items(u, f, *cur, p, steps, true, &mut items);
            super::glue::glue_drop_seq(f, cur, &items);
        }
        DropPlan::Enum { user_drop, kind } => {
            if let Some(ud) = user_drop {
                let c = Callee::Fn(u.fn_id((*ud.key).clone()));
                super::glue::push_call(f, *cur, c, &[p]);
                if ud.may_unwind {
                    let next = f.block();
                    let mut pad = f.block();
                    f.blocks[*cur as usize].term = Term::Invoke(next, pad);
                    lower_enum(u, f, &mut pad, p, kind, false);
                    f.blocks[pad as usize].term = Term::Resume;
                    *cur = next;
                }
            }
            lower_enum(u, f, cur, p, kind, true);
        }
    }
}

/// The tag at `p + off` as `bytes` (`signed`): sign- or zero-extended by its load.
fn load_tag(f: &mut Func, b: u32, p: VReg, off: u32, bytes: u8, signed: bool) -> VReg {
    let r = f.vreg(Cls::I);
    super::glue::push(f, b, Inst::Load(Mem::Int(bytes, signed), r, p, off as i32));
    r
}

fn lower_enum(u: &Unit, f: &mut Func, cur: &mut u32, p: VReg, kind: &EnumDropKind, unwind: bool) {
    use super::glue::push;
    let join = f.block();
    match kind {
        EnumDropKind::Direct { tag_off, tag_bytes, tag_signed, variants } => {
            // glue.rs emit_decode_tag (Direct, remap off): the tag scalar int-cast
            let raw = load_tag(f, *cur, p, *tag_off, *tag_bytes, *tag_signed);
            let tag = if *tag_bytes < 8 {
                let d = f.vreg(Cls::I);
                push(f, *cur, Inst::Conv(Conv::IntToInt(IntTy { bits: tag_bytes * 8, signed: *tag_signed }), d, raw));
                d
            } else {
                raw
            };
            for (raw_tag, steps) in variants {
                let c = f.vreg(Cls::I);
                push(f, *cur, Inst::ICmpI(Cond::Eq, false, c, tag, *raw_tag as i64));
                let mut yes = f.block();
                let no = f.block();
                f.blocks[*cur as usize].term = Term::Branch(c, yes, no);
                lower_steps(u, f, &mut yes, p, steps, unwind);
                f.blocks[yes as usize].term = Term::Jump(join);
                *cur = no;
            }
        }
        EnumDropKind::NicheUntaggedOnly { tag_off, tag_bytes, tag_signed, start, span, steps } => {
            let inr = niche_in_range(f, *cur, p, *tag_off, *tag_bytes, *tag_signed, *start, *span).0;
            let mut yes = f.block();
            let no = f.block();
            f.blocks[*cur as usize].term = Term::Branch(inr, no, yes);
            lower_steps(u, f, &mut yes, p, steps, unwind);
            f.blocks[yes as usize].term = Term::Jump(join);
            *cur = no;
        }
        EnumDropKind::NicheGeneral { tag_off, tag_bytes, tag_signed, start, span, untagged_steps, niche_variants } => {
            let (inr, rel) = niche_in_range(f, *cur, p, *tag_off, *tag_bytes, *tag_signed, *start, *span);
            let mut untagged = f.block();
            let niche = f.block();
            f.blocks[*cur as usize].term = Term::Branch(inr, niche, untagged);
            lower_steps(u, f, &mut untagged, p, untagged_steps, unwind);
            f.blocks[untagged as usize].term = Term::Jump(join);
            *cur = niche;
            for (r, steps) in niche_variants {
                let c = f.vreg(Cls::I);
                push(f, *cur, Inst::ICmpI(Cond::Eq, false, c, rel, *r as i64));
                let mut yes = f.block();
                let no = f.block();
                f.blocks[*cur as usize].term = Term::Branch(c, yes, no);
                lower_steps(u, f, &mut yes, p, steps, unwind);
                f.blocks[yes as usize].term = Term::Jump(join);
                *cur = no;
            }
        }
    }
    f.blocks[*cur as usize].term = Term::Jump(join);
    *cur = join;
}

/// glue.rs emit_decode_tag (Niche): `rel = (raw - start) & mask`; (in the niche variants' range:
/// `rel <= span`, rel). Tags are at most 8 bytes here.
fn niche_in_range(f: &mut Func, b: u32, p: VReg, off: u32, bytes: u8, signed: bool, start: u128, span: u128) -> (VReg, VReg) {
    use super::glue::push;
    let raw = load_tag(f, b, p, off, bytes, signed);
    let ks = f.vreg(Cls::I);
    push(f, b, Inst::Iconst(ks, start as u64 as i64));
    let rel = f.vreg(Cls::I);
    push(f, b, Inst::IBin(IOp::Sub, U64, rel, raw, ks));
    let rel = if bytes < 8 {
        let m = f.vreg(Cls::I);
        push(f, b, Inst::IBinI(IOp::And, U64, m, rel, ((1u64 << (bytes as u32 * 8)) - 1) as i64));
        m
    } else {
        rel
    };
    let inr = f.vreg(Cls::I);
    push(f, b, Inst::ICmpI(Cond::Le, false, inr, rel, span as i64));
    (inr, rel)
}

// ---------------------------------------------------------------- names, types, digests

/// Shared subplans print the same types many times. Keep the exact digest input
/// with the front that owns the type IDs, and bypass it after a source edit.
fn type_text(u: &Unit, t: TyId, out: &mut String) {
    if u.staging || u.prog.has_edit_versions() {
        out.push_str(&crate::syms::stable_ty(u, t));
        return;
    }
    let names = u.front.drop_type_names.get_or_init(|| crate::conc::MemoMap::with_bits(12));
    if names.with(&t, |name| out.push_str(name)).is_none() {
        let name = crate::syms::stable_ty(u, t);
        out.push_str(&name);
        names.insert_first(t, Arc::from(name));
    }
}

const TEXT_MAX_DEPTH: u32 = 64;

struct PlanText {
    text: Arc<str>,
    digest: u64,
    height: u32,
}

/// A wire tree numbers its children in decode order. Only the owner assigns unit IDs.
#[derive(Clone, Copy)]
enum PlanSource<'a> {
    Wire(&'a [DropPlan]),
    Cached(&'a std::cell::Cell<u32>),
    Uncached,
}

fn child_text(u: &Unit, source: PlanSource<'_>, id: DropPlanId, out: &mut String, depth: u32) {
    match source {
        PlanSource::Wire(plans) => return plan_text(u, source, &plans[id.0 as usize], out, depth),
        PlanSource::Cached(deepest) => {
            // A cached subtree is interchangeable only if it cannot move the ellipsis.
            if let Some(saved) = u.drop_plans.text(id).get() {
                if depth + saved.height <= TEXT_MAX_DEPTH {
                    deepest.set(deepest.get().max(depth + saved.height));
                    out.push_str(&saved.text);
                    return;
                }
            }
            deepest.set(deepest.get().max(depth));
        }
        PlanSource::Uncached => {}
    }
    plan_text(u, source, u.drop_plans.get_ref(id), out, depth);
}

/// A key as text that is the same in every run (syms.rs stable_fn_name's parts).
fn key_text(u: &Unit, source: PlanSource<'_>, k: &FnKey, out: &mut String, depth: u32) {
    match k {
        FnKey::Inst(d, args) => {
            out.push_str(&u.prog.def_path(*d));
            for t in args {
                out.push(',');
                type_text(u, *t, out);
            }
        }
        FnKey::Glue(g, _) if is_drop_plan_glue(*g) => {
            out.push_str("plan{");
            child_text(u, source, drop_plan_id(*g), out, depth + 1);
            out.push('}');
        }
        FnKey::Glue(g, t) => {
            write!(out, "glue{g}:").unwrap();
            type_text(u, *t, out);
        }
        k => write!(out, "{k:?}").unwrap(),
    }
}

fn steps_text(u: &Unit, source: PlanSource<'_>, steps: &[DropStep], out: &mut String, depth: u32) {
    for s in steps {
        write!(out, "[{}+{}x{} m{} p{:?} ", s.off, s.stride, s.count, s.may_unwind as u8, s.packed_copy).unwrap();
        match &s.callee {
            DropCallee::Plan(id) => {
                out.push_str("plan{");
                child_text(u, source, *id, out, depth + 1);
                out.push('}');
            }
            DropCallee::Key(k) => key_text(u, source, k, out, depth),
        }
        out.push(']');
    }
}

fn plan_text(u: &Unit, source: PlanSource<'_>, plan: &DropPlan, out: &mut String, depth: u32) {
    if depth > TEXT_MAX_DEPTH {
        out.push('…');
        return;
    }
    let user = |ud: &Option<UserDrop>, out: &mut String| {
        if let Some(ud) = ud {
            write!(out, "user m{} ", ud.may_unwind as u8).unwrap();
            key_text(u, source, &ud.key, out, depth);
            out.push(';');
        }
    };
    match plan {
        DropPlan::Flat { user_drop, steps } => {
            out.push_str("flat ");
            user(user_drop, out);
            steps_text(u, source, steps, out, depth);
        }
        DropPlan::Enum { user_drop, kind } => {
            out.push_str("enum ");
            user(user_drop, out);
            match kind {
                EnumDropKind::Direct { tag_off, tag_bytes, tag_signed, variants } => {
                    write!(out, "direct {tag_off}:{tag_bytes}{} ", if *tag_signed { "i" } else { "u" }).unwrap();
                    for (t, steps) in variants {
                        write!(out, "({t:#x} ").unwrap();
                        steps_text(u, source, steps, out, depth);
                        out.push(')');
                    }
                }
                EnumDropKind::NicheUntaggedOnly { tag_off, tag_bytes, tag_signed, start, span, steps } => {
                    write!(out, "niche1 {tag_off}:{tag_bytes}{} {start:#x}+{span} ", if *tag_signed { "i" } else { "u" }).unwrap();
                    steps_text(u, source, steps, out, depth);
                }
                EnumDropKind::NicheGeneral { tag_off, tag_bytes, tag_signed, start, span, untagged_steps, niche_variants } => {
                    write!(out, "niche {tag_off}:{tag_bytes}{} {start:#x}+{span} (u ", if *tag_signed { "i" } else { "u" }).unwrap();
                    steps_text(u, source, untagged_steps, out, depth);
                    out.push(')');
                    for (r, steps) in niche_variants {
                        write!(out, "({r} ").unwrap();
                        steps_text(u, source, steps, out, depth);
                        out.push(')');
                    }
                }
            }
        }
    }
}

/// FNV-1a: a hash that is the same in every process.
fn fnv64(b: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &x in b {
        h ^= x as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Plan `id`'s structure as a hash that is the same in every process (never its index).
pub(crate) fn plan_digest(u: &Unit, id: DropPlanId) -> u64 {
    let cache = !u.staging && !u.prog.has_edit_versions();
    if cache {
        if let Some(saved) = u.drop_plans.text(id).get() { return saved.digest; }
    }
    let mut s = String::new();
    let deepest = std::cell::Cell::new(0);
    let source = if cache { PlanSource::Cached(&deepest) } else { PlanSource::Uncached };
    plan_text(u, source, u.drop_plans.get_ref(id), &mut s, 0);
    let digest = fnv64(s.as_bytes());
    if cache {
        let _slots = crate::zone_alloc::slots();
        // (racing renderings are equal: the first one stays)
        let _ = u.drop_plans.text(id).set(PlanText { text: Arc::from(s.as_str()), digest, height: deepest.get() });
    }
    digest
}

/// The name of plan `id`'s slot.
pub(crate) fn plan_name(u: &Unit, id: DropPlanId) -> String {
    format_plan_name(u.drop_plans.get_ref(id), plan_digest(u, id))
}

pub(crate) fn wire_plan_name(u: &Unit, plans: &[DropPlan]) -> String {
    let root = plans.last().expect("decoded root drop plan");
    let mut s = String::new();
    plan_text(u, PlanSource::Wire(plans), root, &mut s, 0);
    format_plan_name(root, fnv64(s.as_bytes()))
}

fn format_plan_name(plan: &DropPlan, digest: u64) -> String {
    let what = match plan {
        DropPlan::Flat { user_drop, steps } => format!("{}{} steps", if user_drop.is_some() { "drop + " } else { "" }, steps.len()),
        DropPlan::Enum { user_drop, kind } => format!("{}{}", if user_drop.is_some() { "drop + " } else { "" }, match kind {
            EnumDropKind::Direct { variants, .. } => format!("{} variants", variants.len()),
            EnumDropKind::NicheUntaggedOnly { .. } => "niche".to_string(),
            EnumDropKind::NicheGeneral { niche_variants, .. } => format!("niche + {}", niche_variants.len()),
        }),
    };
    format!("drop_plan<{what}>#{digest:016x}")
}

/// The keys plan `id` calls (its destructor and its steps' callees, child plans' too), each once.
pub(crate) fn plan_keys(u: &Unit, id: DropPlanId) -> Vec<FnKey> {
    let mut out = Vec::new();
    let mut seen = vec![id];
    let mut work = vec![id];
    while let Some(id) = work.pop() {
        let mut steps_of = |steps: &[DropStep], out: &mut Vec<FnKey>| {
            for s in steps {
                match &s.callee {
                    DropCallee::Plan(c) if !seen.contains(c) => {
                        seen.push(*c);
                        work.push(*c);
                    }
                    DropCallee::Plan(_) => {}
                    DropCallee::Key(k) => out.push((**k).clone()),
                }
            }
        };
        let (user, kind) = match u.drop_plans.get_ref(id) {
            DropPlan::Flat { user_drop, steps } => {
                steps_of(steps, &mut out);
                (user_drop, None)
            }
            DropPlan::Enum { user_drop, kind } => (user_drop, Some(kind)),
        };
        if let Some(ud) = user {
            out.push((*ud.key).clone());
        }
        match kind {
            Some(EnumDropKind::Direct { variants, .. }) => variants.iter().for_each(|v| steps_of(&v.1, &mut out)),
            Some(EnumDropKind::NicheUntaggedOnly { steps, .. }) => steps_of(steps, &mut out),
            Some(EnumDropKind::NicheGeneral { untagged_steps, niche_variants, .. }) => {
                steps_of(untagged_steps, &mut out);
                niche_variants.iter().for_each(|v| steps_of(&v.1, &mut out));
            }
            None => {}
        }
    }
    out.dedup();
    out
}

/// The types plan `id`'s drop reaches (the types its callees take): what a real-time walk gets
/// from a drop glue slot's key (jit/realtime.rs).
pub(crate) fn plan_types(u: &Unit, id: DropPlanId) -> Vec<TyId> {
    let mut out = Vec::new();
    for k in plan_keys(u, id) {
        match k {
            FnKey::Glue(GLUE_DROP, t) => out.push(t),
            FnKey::Inst(d, args) => {
                if let Some(p) = u.tcx.fn_sig(&u.prog, d).and_then(|s| s.params(&u.tcx.tys).first().copied()) {
                    out.push(u.tcx.tys.subst_erasing_regions(p, &args));
                }
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------- RELAX_SHAPE_VERIFY

/// What a drop does, every plan expanded in place: the calls it makes (at which offset, of
/// which canonical key, with or without an unwind edge, moved out of a packed struct or not) and
/// the enum switches that pick among them.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Norm {
    User { off: u32, key: FnKey, may: bool },
    Call { off: u32, key: FnKey, may: bool, packed: Option<(u32, u32)> },
    Switch { off: u32, tag: (u32, u8, bool), niche: Option<(u128, u128)>, arms: Vec<(Arm, Vec<Norm>)> },
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Arm {
    Tag(u128),
    Untagged,
    Rel(u32),
}

/// A plan, its child plans expanded at their offsets.
fn expand_plan(u: &Unit, plan: &DropPlan, base: u32, out: &mut Vec<Norm>, depth: u32) -> Option<()> {
    if depth > BUILD_MAX_DEPTH {
        return None;
    }
    let user = |ud: &Option<UserDrop>, out: &mut Vec<Norm>| {
        if let Some(ud) = ud {
            out.push(Norm::User { off: base, key: (*ud.key).clone(), may: ud.may_unwind });
        }
    };
    let steps = |steps: &[DropStep], out: &mut Vec<Norm>| -> Option<()> {
        for s in steps {
            for i in 0..s.count.max(1) {
                let off = base + s.off + i * s.stride;
                match (&s.callee, s.packed_copy) {
                    (DropCallee::Plan(id), None) => expand_plan(u, u.drop_plans.get_ref(*id), off, out, depth + 1)?,
                    (c, packed) => out.push(Norm::Call { off, key: callee_key(u, c), may: s.may_unwind, packed }),
                }
            }
        }
        Some(())
    };
    let arms = |list: Vec<(Arm, &[DropStep])>| -> Option<Vec<(Arm, Vec<Norm>)>> {
        let mut arms = Vec::new();
        for (a, s) in list {
            let mut v = Vec::new();
            steps(s, &mut v)?;
            if !v.is_empty() {
                arms.push((a, v));
            }
        }
        arms.sort_by_key(|a| a.0);
        Some(arms)
    };
    match plan {
        DropPlan::Flat { user_drop, steps: s } => {
            user(user_drop, out);
            steps(s, out)?;
        }
        DropPlan::Enum { user_drop, kind } => {
            user(user_drop, out);
            let (tag, niche, list) = match kind {
                EnumDropKind::Direct { tag_off, tag_bytes, tag_signed, variants } => {
                    ((*tag_off, *tag_bytes, *tag_signed), None, variants.iter().map(|(t, s)| (Arm::Tag(*t), &s[..])).collect())
                }
                EnumDropKind::NicheUntaggedOnly { tag_off, tag_bytes, tag_signed, start, span, steps } => {
                    ((*tag_off, *tag_bytes, *tag_signed), Some((*start, *span)), vec![(Arm::Untagged, &steps[..])])
                }
                EnumDropKind::NicheGeneral { tag_off, tag_bytes, tag_signed, start, span, untagged_steps, niche_variants } => {
                    let mut list = vec![(Arm::Untagged, &untagged_steps[..])];
                    list.extend(niche_variants.iter().map(|(r, s)| (Arm::Rel(*r), &s[..])));
                    ((*tag_off, *tag_bytes, *tag_signed), Some((*start, *span)), list)
                }
            };
            let arms = arms(list)?;
            if !arms.is_empty() {
                out.push(Norm::Switch { off: base, tag, niche, arms });
            }
        }
    }
    Some(())
}

/// What dropping a `ft` at `off` does, from its canonical key: a planned type's own drop walked
/// again (reference_of), any other key one call.
fn reference_field(u: &Unit, unwind: bool, ft: TyId, off: u32, out: &mut Vec<Norm>, depth: u32) -> Option<()> {
    let ft = u.tcx.tys.erase_regions(ft);
    if !u.needs_drop_glue(ft) {
        return Some(());
    }
    match canonicalize_drop_glue(u, ft) {
        FnKey::Glue(g, t) if g == GLUE_DROP && t == u.tcx.tys.unit => Some(()),
        FnKey::Glue(g, _) if is_drop_plan_glue(g) => reference_of(u, unwind, ft, off, out, depth + 1),
        key => {
            out.push(Norm::Call { off, key, may: unwind && u.drop_may_unwind(ft), packed: None });
            Some(())
        }
    }
}

/// What glue.rs drop_glue_body does to a `ty` at `off`, from the type alone: no plan, no
/// flattening, no collapsed or stripped variants (they are dropped from the result only where
/// they make no call).
fn reference_of(u: &Unit, unwind: bool, ty: TyId, off: u32, out: &mut Vec<Norm>, depth: u32) -> Option<()> {
    if depth > BUILD_MAX_DEPTH {
        return None;
    }
    let tys = &u.tcx.tys;
    match tys.kind(ty).clone() {
        TyKind::Shape(id) => match id.drop {
            crate::types::shape::ShapeDrop::Plan(plan, _) => expand_plan(u, u.drop_plans.get_ref(plan), off, out, depth + 1),
            _ => reference_field(u, unwind, ty, off, out, depth),
        },
        TyKind::Adt(d, args, _) => {
            let adt = u.tcx.adts.get(&d)?.clone();
            if let Some((ud, _)) = user_drop_of(u, d, ty, unwind).ok()? {
                out.push(Norm::User { off, key: *ud.key, may: ud.may_unwind });
            }
            if adt.is_union {
                return Some(());
            }
            let l = u.layout_of(ty);
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            let field = |vi: u32, fi: usize| tys.erase_regions(u.tcx.field_ty(&u.prog, env, d, vi, fi as u32, tys.list(args)));
            if !adt.is_enum {
                for fi in 0..adt.variants[0].fields.len() {
                    let ft = field(0, fi);
                    if !u.needs_drop_glue(ft) {
                        continue;
                    }
                    let foff = off + *l.fields.get(fi)?;
                    if adt.repr_packed != 0 {
                        let key = canonicalize_drop_glue(u, ft);
                        if key != unit_glue(u) {
                            let fl = u.layout_of(ft);
                            out.push(Norm::Call { off: foff, key, may: unwind && u.drop_may_unwind(ft), packed: Some((fl.size, fl.align)) });
                        }
                    } else {
                        reference_field(u, unwind, ft, foff, out, depth)?;
                    }
                }
                return Some(());
            }
            if l.uninhabited || l.tag.is_none() && !matches!(l.enc, crate::layout::TagEnc::Single(_)) {
                return Some(());
            }
            let variant = |vi: u32, out: &mut Vec<Norm>| -> Option<()> {
                let offs = l.variant_fields.get(vi as usize)?;
                for fi in 0..adt.variants.get(vi as usize)?.fields.len() {
                    reference_field(u, unwind, field(vi, fi), off + *offs.get(fi)?, out, depth)?;
                }
                Some(())
            };
            let (toff, bytes, signed) = match l.tag {
                Some((o, Mem::Int(b, s))) => (o, b, s),
                _ => (0, 0, false),
            };
            let mut arms = Vec::new();
            let niche = match l.enc {
                crate::layout::TagEnc::Single(v) => return variant(v, out),
                crate::layout::TagEnc::Direct => {
                    for vi in 0..adt.variants.len() as u32 {
                        let mut v = Vec::new();
                        variant(vi, &mut v)?;
                        if !v.is_empty() {
                            arms.push((Arm::Tag(variant_key(u, l, &adt, vi)?.signed_value() as u128), v));
                        }
                    }
                    None
                }
                crate::layout::TagEnc::Niche { untagged, lo, hi, start } => {
                    for vi in 0..adt.variants.len() as u32 {
                        let arm = if vi == untagged { Arm::Untagged } else if (lo..=hi).contains(&vi) { Arm::Rel(vi - lo) } else { continue };
                        let mut v = Vec::new();
                        variant(vi, &mut v)?;
                        if !v.is_empty() {
                            arms.push((arm, v));
                        }
                    }
                    Some((start, (hi - lo) as u128))
                }
            };
            arms.sort_by_key(|a| a.0);
            if !arms.is_empty() {
                out.push(Norm::Switch { off, tag: (toff, bytes, signed), niche, arms });
            }
            Some(())
        }
        TyKind::Tuple(v) => {
            let l = u.layout_of(ty);
            for (i, ft) in tys.list(v).iter().enumerate() {
                reference_field(u, unwind, *ft, off + *l.fields.get(i)?, out, depth)?;
            }
            Some(())
        }
        TyKind::Array(e, n) => {
            let n = n.try_to_target_usize(tys)?;
            let el = u.layout_of(e);
            let stride = crate::layout::round_up(el.size, el.align);
            for i in 0..n as u32 {
                reference_field(u, unwind, e, off + i * stride, out, depth)?;
            }
            Some(())
        }
        _ => None,
    }
}

/// RELAX_SHAPE_VERIFY: `ty`'s canonical drop glue, its plans expanded, does what `ty`'s own drop
/// glue does (Ok when `ty` keeps its own glue). Err: the type and the two drops.
pub(crate) fn verify_ty(u: &Unit, ty: TyId) -> Result<(), String> {
    let ty = u.tcx.tys.erase_regions(ty);
    let key = canonicalize_drop_glue(u, ty);
    verify_key(u, ty, key, build_drop_plan)
}

/// RELAX_SHAPE_VERIFY for a watched type's glue (W2.2c): the code it runs (`live_glue_key`)
/// does what its own drop glue does.
pub(crate) fn verify_live_ty(u: &Unit, ty: TyId) -> Result<(), String> {
    let ty = u.tcx.tys.erase_regions(ty);
    let Some(key) = live_glue_key(u, ty) else { return Ok(()) };
    verify_key(u, ty, key, build_drop_plan_live)
}

/// `ty`'s drop glue folded to `key` (`build`: how its plan is made) does what its own does.
fn verify_key(u: &Unit, ty: TyId, key: FnKey, build: fn(&Unit, TyId) -> Option<DropPlan>) -> Result<(), String> {
    if key == FnKey::Glue(GLUE_DROP, ty) {
        return Ok(());
    }
    VERIFIED.fetch_add(1, Ordering::Relaxed);
    let unwind = u.prog.session.options.unwind;
    let mut got = Vec::new();
    let expanded = match &key {
        FnKey::Glue(g, _) if is_drop_plan_glue(*g) => expand_plan(u, u.drop_plans.get_ref(drop_plan_id(*g)), 0, &mut got, 0),
        k if *k == unit_glue(u) => Some(()),
        k => {
            got.push(Norm::Call { off: 0, key: k.clone(), may: unwind && u.drop_may_unwind(ty), packed: None });
            Some(())
        }
    };
    let mut want = Vec::new();
    let walked = reference_of(u, unwind, ty, 0, &mut want, 0);
    // a plan built again is the same plan (the same index): what a run folds to does not
    // depend on which type, thread or order built it first
    let rebuilt = if matches!(u.tcx.tys.kind(ty), TyKind::Shape(_)) {
        canonicalize_drop_glue(u, ty) == key
    } else {
        (!u.needs_drop_glue(ty) && key == unit_glue(u)) || key_of_plan(u, ty, build(u, ty)) == key
    };
    if expanded.is_some() && walked.is_some() && got == want && rebuilt {
        return Ok(());
    }
    MISMATCHES.fetch_add(1, Ordering::Relaxed);
    Err(format!("{}: {:?}{}\n  plan:   {:?}\n  type:   {:?}", crate::syms::stable_ty(u, ty), key, if rebuilt { "" } else { " (built again: another plan)" }, got, want))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::program::Prim;

    pub(crate) const SRC: &str = r#"
use std::sync::atomic::{AtomicUsize, Ordering};
use std::convert::Infallible;
pub static LOG: AtomicUsize = AtomicUsize::new(0);
fn note(d: usize) { LOG.store(LOG.load(Ordering::SeqCst) * 10 + d, Ordering::SeqCst); }
fn take() -> usize { LOG.swap(0, Ordering::SeqCst) }
pub struct DropLog(pub u8);
impl Drop for DropLog { fn drop(&mut self) { note(self.0 as usize); if self.0 == 9 { panic!("drop 9"); } } }
static NEXT: AtomicUsize = AtomicUsize::new(0);
pub struct Nth(pub usize, pub usize);
impl Drop for Nth {
    fn drop(&mut self) {
        NEXT.store(if NEXT.load(Ordering::SeqCst) == self.0 { self.0 + 1 } else { 1000 }, Ordering::SeqCst);
        if self.0 == self.1 { panic!("drop {}", self.0); }
    }
}
fn forty(bad: usize) -> [Nth; 40] { std::array::from_fn(|i| Nth(i, bad)) }
pub fn capture(v: DropLog) { let _f = move || drop(v); }
pub struct AlignedLog(pub u64, pub u8);
impl Drop for AlignedLog {
    fn drop(&mut self) {
        let aligned = (&self.0 as *const u64 as usize) % 8 == 0;
        note(if aligned { self.1 as usize } else { 0 });
        if self.1 == 9 { panic!("aligned 9"); }
    }
}
pub struct PodA { pub a: u64, pub b: u64 }
pub struct PodB { pub a: [u32; 2], pub b: f64 }
pub struct S1 { pub a: u64, pub s: String, pub b: u32, pub v: Vec<u8> }
pub struct S2 { pub x: f64, pub s: String, pub y: i32, pub v: Vec<u8> }
pub struct L1 { pub a: u64, pub x: DropLog, pub b: u32, pub y: DropLog }
pub struct L2 { pub a: f64, pub x: DropLog, pub b: i32, pub y: DropLog }
pub struct Wrap(pub String);
#[repr(C)] pub struct Outer1 { pub pad: u64, pub w: Wrap }
#[repr(C)] pub struct Outer2 { pub pad: [u8; 8], pub v: Vec<u8> }
pub enum E3 { A(u64), B(DropLog), C(u32) }
pub enum E4 { X(i64), Y(DropLog), Z(i32) }
pub enum Impossible { Never(Infallible, DropLog) }
pub struct EmptyDrop(pub Impossible);
impl Drop for EmptyDrop { fn drop(&mut self) {} }
pub enum OuterDrop { Empty, Value(E3) }
impl Drop for OuterDrop { fn drop(&mut self) {} }
#[repr(packed)] pub struct Packed { pub tag: u8, pub a: AlignedLog, pub b: DropLog }
pub union Un { pub a: u64, pub b: f64 }
impl Drop for Un { fn drop(&mut self) { note(7); } }
pub struct Tail { pub n: u32, pub rest: [String] }
pub type Infal = Result<String, Infallible>;
fn drop_it<T>(v: T) { let mut m = std::mem::ManuallyDrop::new(v); unsafe { std::ptr::drop_in_place(&mut *m as *mut T) } }
pub fn go(out: &mut [usize; 12]) {
    take();
    drop_it(L1 { a: 1, x: DropLog(1), b: 2, y: DropLog(2) });
    out[0] = take();
    drop_it(L2 { a: 1.0, x: DropLog(3), b: 2, y: DropLog(4) });
    out[1] = take();
    drop_it(None::<Box<DropLog>>);
    drop_it(Some(Box::new(DropLog(5))));
    out[2] = take();
    drop_it(E3::A(1)); drop_it(E3::B(DropLog(6))); drop_it(E3::C(3));
    out[3] = take();
    drop_it(Un { a: 1 });
    out[4] = take();
    drop_it(Packed { tag: 1, a: AlignedLog(0, 3), b: DropLog(2) });
    out[5] = take();
    let r = std::panic::catch_unwind(|| drop_it(Packed { tag: 1, a: AlignedLog(0, 9), b: DropLog(2) }));
    out[6] = take();
    out[7] = r.is_err() as usize;
    drop_it([Box::new(1u64), Box::new(2), Box::new(3), Box::new(4)]);
    drop_it((String::from("a"), Some(String::from("b")), Ok::<Vec<u8>, i64>(vec![1, 2]), Err::<String, u64>(3)));
    drop_it(Outer1 { pad: 1, w: Wrap(String::from("w")) });
    drop_it(S1 { a: 1, s: String::from("s"), b: 2, v: vec![1] });
    drop_it(Ok::<String, Infallible>(String::from("i")));
    out[8] = take();
    let r = std::panic::catch_unwind(|| drop_it(E4::Y(DropLog(9))));
    out[9] = take() * 10 + r.is_err() as usize;
    drop_it(forty(40));
    out[10] = NEXT.swap(0, Ordering::SeqCst);
    let r = std::panic::catch_unwind(|| drop_it(forty(7)));
    out[11] = NEXT.swap(0, Ordering::SeqCst) * 10 + r.is_err() as usize;
}
"#;

    pub(crate) struct Fixture {
        pub(crate) u: Box<Unit>,
        krate: u32,
    }

    impl Fixture {
        pub(crate) fn new(name: &str) -> Fixture {
            crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
            let dir = std::env::temp_dir().join(format!("relax-drop-plan-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("lib.rs");
            std::fs::write(&path, SRC).unwrap();
            let session = crate::Session::default();
            let (prog, core, krate) = crate::load_with_std(&Arc::new(session), path.to_str().unwrap(), "drop_plan", false).unwrap();
            std::fs::remove_file(path).unwrap();
            std::fs::remove_dir(dir).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            Fixture { u: Unit::new(prog, tcx, core), krate }
        }

        pub(crate) fn def(&self, name: &str) -> DefId {
            let u = &self.u;
            (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| u.prog.def(d).krate == self.krate && u.prog.name(d) == name).unwrap_or_else(|| panic!("no {name}"))
        }

        pub(crate) fn adt(&self, d: DefId, args: &[TyId]) -> TyId {
            let tys = &self.u.tcx.tys;
            tys.intern(TyKind::Adt(d, tys.mk_list(args), crate::types::RegionArgsId::EMPTY))
        }

        pub(crate) fn ty(&self, name: &str) -> TyId {
            self.adt(self.def(name), &[])
        }

        fn lang(&self, item: LangItem) -> DefId {
            self.u.tcx.lang_items.get(item).unwrap()
        }

        pub(crate) fn string(&self) -> TyId {
            self.adt(self.u.core_path(&["string", "String"]).unwrap(), &[])
        }

        fn global(&self) -> TyId {
            self.adt(self.lang(LangItem::GlobalAlloc), &[])
        }

        pub(crate) fn vec(&self, t: TyId) -> TyId {
            self.adt(self.u.core_path(&["vec", "Vec"]).unwrap(), &[t, self.global()])
        }

        pub(crate) fn boxed(&self, t: TyId) -> TyId {
            self.adt(self.lang(LangItem::OwnedBox), &[t, self.global()])
        }

        pub(crate) fn option(&self, t: TyId) -> TyId {
            self.adt(self.lang(LangItem::Option), &[t])
        }

        /// The collected ADT `name` of std (a path may name a re-export, not the ADT).
        pub(crate) fn std_adt(&self, name: &str) -> DefId {
            let u = &self.u;
            (0..u.prog.defs.len()).map(|i| DefId(i as u32))
                .find(|&d| u.prog.def(d).krate != self.krate && u.prog.name(d) == name && u.tcx.adts.get(&d).is_some())
                .unwrap_or_else(|| panic!("no ADT {name}"))
        }

        pub(crate) fn result(&self, t: TyId, e: TyId) -> TyId {
            self.adt(self.std_adt("Result"), &[t, e])
        }

        pub(crate) fn tuple(&self, v: &[TyId]) -> TyId {
            let tys = &self.u.tcx.tys;
            tys.intern(TyKind::Tuple(tys.mk_list(v)))
        }

        pub(crate) fn array(&self, t: TyId, n: u64) -> TyId {
            let tys = &self.u.tcx.tys;
            tys.mk_array(t, tys.const_usize(n))
        }

        /// The canonical drop glue key of `t`, as fn_id keys its slot.
        pub(crate) fn key(&self, t: TyId) -> FnKey {
            super::super::mono_fold::canonicalize_fn_key(&self.u, FnKey::Glue(GLUE_DROP, t))
        }

        pub(crate) fn plan(&self, t: TyId) -> DropPlanId {
            match self.key(t) {
                FnKey::Glue(g, _) if is_drop_plan_glue(g) => drop_plan_id(g),
                k => panic!("{} folds to {k:?}, no plan", crate::syms::stable_ty(&self.u, t)),
            }
        }

        fn id(&self, key: FnKey) -> u32 {
            crate::owner::call(crate::owner::Class::Program, || self.u.fn_id(key))
        }

        pub(crate) fn verify(&self, ts: &[TyId]) {
            for &t in ts {
                verify_ty(&self.u, t).unwrap_or_else(|e| panic!("RELAX_SHAPE_VERIFY: {e}"));
            }
        }

        fn run(&mut self) -> [usize; 12] {
            let go = self.def("go");
            let u = &mut self.u;
            let entry = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(FnKey::Inst(go, vec![])); u.entry(f) });
            let up = &mut **u as *mut Unit;
            let mut out = [usize::MAX; 12];
            unsafe { crate::jit::call_jit(up, entry, &mut out as *mut [usize; 12] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            out
        }
    }

    /// The fixture's program dropped through its plans: every drop as rustc orders it.
    fn run_checked(x: &mut Fixture) {
        let out = x.run();
        assert_eq!(out[0], 12, "L1 drops x, then y");
        assert_eq!(out[1], 34, "L2 shares L1's plan: x, then y");
        assert_eq!(out[2], 5, "None::<Box<DropLog>> drops nothing, Some drops its box once");
        assert_eq!(out[3], 6, "E3 drops only its B variant's payload");
        assert_eq!(out[4], 7, "a union runs its own Drop only");
        assert_eq!(out[5], 32, "a packed struct's fields are moved to aligned temporaries: a (aligned), then b");
        assert_eq!(out[6], 92, "a's panicking drop still drops b (the unwind ladder)");
        assert_eq!(out[7], 1, "the panic reaches catch_unwind");
        assert_eq!(out[8], 0, "the std-only drops log nothing (and free everything)");
        assert_eq!(out[9], 91, "E4::Y's panicking payload drop unwinds to catch_unwind");
        assert_eq!(out[10], 40, "a long array's elements drop once each, in index order");
        assert_eq!(out[11], 401, "an element's panicking drop still drops the ones after it");
    }

    /// Racing workers give equal plans one id, read an id's plan as soon as they have it, and
    /// keep one key per type.
    #[test]
    fn drop_plan_table_interns_once_and_reads_in_place() {
        const PLANS: u32 = 5000; // past the first chunk
        const WORKERS: u32 = 8;
        let plan = |n: u32| DropPlan::Flat {
            user_drop: None,
            steps: vec![DropStep { off: n, callee: DropCallee::Key(Box::new(FnKey::Glue(GLUE_DROP, TyId(n)))), may_unwind: false, packed_copy: None, count: 1, stride: 0 }],
        };
        let table = DropPlanTable::default();
        let start = std::sync::Barrier::new(WORKERS as usize);
        let ids: Vec<Vec<DropPlanId>> = std::thread::scope(|s| {
            let (table, start, plan) = (&table, &start, &plan);
            let workers: Vec<_> = (0..WORKERS).map(|w| s.spawn(move || {
                start.wait();
                let mut ids = vec![DropPlanId(u32::MAX); PLANS as usize];
                for k in 0..PLANS {
                    let n = (k + w * (PLANS / WORKERS)) % PLANS;
                    let id = table.intern(plan(n));
                    assert_eq!(*table.get_ref(id), plan(n));
                    table.remember(TyId(n), &FnKey::Glue(drop_plan_glue(id), TyId(0)));
                    assert_eq!(table.memo(TyId(n)), Some(FnKey::Glue(drop_plan_glue(id), TyId(0))));
                    ids[n as usize] = id;
                }
                ids
            })).collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        assert_eq!(table.len(), PLANS as usize);
        assert!(ids.iter().all(|v| *v == ids[0]));
        let mut seen = ids[0].clone();
        seen.sort_unstable_by_key(|id| id.0);
        assert!(seen.iter().enumerate().all(|(i, id)| id.0 as usize == i), "the ids are dense");

        // A read is the interned plan itself: no copy, and no count taken on it.
        let id = ids[0][7];
        let entry = &table.plans[id.0 as usize];
        let held = table.get_ref(id);
        assert!(std::ptr::eq(held, &*entry.plan) && std::ptr::eq(held, table.get_ref(id)));
        assert_eq!(Arc::strong_count(&entry.plan), 2, "the entry and the interner's key");
        assert_eq!(table.get(id), *held);

        // The first key of a type stays.
        table.remember(TyId(7), &FnKey::Glue(GLUE_DROP, TyId(7)));
        assert_eq!(table.memo(TyId(7)), Some(FnKey::Glue(drop_plan_glue(id), TyId(0))));
        assert_eq!(table.memo(TyId(PLANS)), None);
    }

    #[test]
    fn drop_plan_own_glue_skips_layout() {
        isolated_test!(drop_plan_own_glue_skips_layout);
        let x = Fixture::new("own");
        let u = &x.u;
        let body = u.tcx.typeck(&u.prog, x.def("capture"));
        let closure = u.tcx.tys.erase_regions(body.ty(ExprId(body.closures[0])));
        assert!(matches!(u.tcx.tys.kind(closure), TyKind::Closure(..)));
        let first = u.drop_plans.len();
        let own = [closure, x.ty("DropLog"), x.ty("Un")];
        for t in own {
            assert!(u.needs_drop_glue(t));
            let key = x.key(t);
            assert_eq!(key, FnKey::Glue(GLUE_DROP, t));
            assert_eq!(u.drop_plans.memo(t), Some(key));
        }
        assert_eq!(u.drop_plans.len(), first);
        assert!(u.lay.laid_out().iter().all(|(t, _)| !own.contains(t)));
        std::mem::forget(x.u);
    }

    #[test]
    fn drop_plan_destructor_visits_droppable_children_in_order() {
        isolated_test!(drop_plan_destructor_visits_droppable_children_in_order);
        let x = Fixture::new("children");
        let u = &x.u;
        let (empty, impossible) = (x.ty("EmptyDrop"), x.ty("Impossible"));
        let first = u.drop_plans.len() as u32;
        assert!(u.needs_drop_glue(impossible) && u.layout_of(impossible).uninhabited);
        assert_eq!(x.key(empty), FnKey::Glue(GLUE_DROP, empty));
        assert_eq!(u.drop_plans.memo(impossible), Some(unit_glue(u)), "the field folded to unit during the parent walk");
        assert_eq!(u.drop_plans.len() as u32, first);

        let (outer, inner) = (x.ty("OuterDrop"), x.ty("E3"));
        let id = x.plan(outer);
        assert_eq!(u.drop_plans.memo(inner), Some(plan_key(u, DropPlanId(first))));
        assert_eq!(id, DropPlanId(first + 1));
        x.verify(&[outer, inner]);

        let was_live = crate::layout::LIVE_SESSION.swap(true, Ordering::Relaxed);
        assert_eq!(x.key(outer), FnKey::Glue(GLUE_DROP, outer), "a watched type bypasses the earlier memo");
        assert_eq!(x.key(inner), FnKey::Glue(GLUE_DROP, inner));
        assert!(build_drop_plan_live(u, x.ty("DropLog")).is_none());
        assert!(build_drop_plan_live(u, outer).is_some());
        crate::layout::LIVE_SESSION.store(was_live, Ordering::Relaxed);
        assert_eq!(x.plan(outer), id);
        std::mem::forget(x.u);
    }

    #[test]
    fn drop_plan_name_keeps_nested_depth_cutoff() {
        isolated_test!(drop_plan_name_keeps_nested_depth_cutoff);
        let x = Fixture::new("depth");
        let u = &x.u;
        let mut id = x.plan(x.ty("L1"));
        for _ in 0..=TEXT_MAX_DEPTH {
            plan_digest(u, id);
            let step = DropStep { off: 0, callee: DropCallee::Plan(id), may_unwind: false, packed_copy: None, count: 1, stride: 0 };
            id = u.drop_plans.intern(DropPlan::Flat { user_drop: None, steps: vec![step] });
        }
        let mut text = String::new();
        child_text(u, PlanSource::Uncached, id, &mut text, 0);
        assert!(text.contains('…'));
        assert_eq!(plan_digest(u, id), fnv64(text.as_bytes()));
        assert_eq!(&*u.drop_plans.text(id).get().unwrap().text, &text);
        std::mem::forget(x.u);
    }

    #[test]
    fn drop_plan_name_memo_bypasses_staging_and_edits() {
        isolated_test!(drop_plan_name_memo_bypasses_staging_and_edits);
        let mut x = Fixture::new("memo");
        let id = x.plan(x.ty("L1"));
        let file = x.u.prog.def(x.def("DropLog")).file;
        let u = &mut x.u;
        let name = plan_name(u, id);
        let (text, digest) = {
            let saved = u.drop_plans.text(id).get().unwrap();
            (saved.text.clone(), saved.digest)
        };
        assert_eq!(fnv64(text.as_bytes()), digest);
        assert_eq!(plan_digest(u, id), digest);
        assert!(Arc::ptr_eq(&text, &u.drop_plans.text(id).get().unwrap().text));

        // A stale rendering must neither supply a name nor be refreshed after an edit.
        u.drop_plans.plans[id.0 as usize].text = PlanText { text: Arc::from("stale"), digest: !digest, height: 0 }.into();
        u.staging = true;
        assert_eq!(plan_name(u, id), name);
        u.staging = false;
        assert_eq!(plan_digest(u, id), !digest);
        let path = &u.prog.file_paths[file as usize];
        let edit = u.prog.parse_version(file, path, SRC.replace("drop 9", "nine").into_bytes()).unwrap();
        let pairs = (0..u.prog.files[file as usize].ast.items.len() as u32).map(|i| (i, i)).collect::<Vec<_>>();
        u.prog.commit_body_version(edit, &pairs).unwrap();
        assert!(u.prog.has_edit_versions());
        assert_eq!(plan_name(u, id), name);
        assert_eq!(u.drop_plans.text(id).get().unwrap().digest, !digest);
        std::mem::forget(x.u);
    }

    #[test]
    fn drop_plan_struct_multi_field_sharing() {
        isolated_test!(drop_plan_struct_multi_field_sharing);
        let mut x = Fixture::new("struct");
        let (s1, s2, l1, l2) = (x.ty("S1"), x.ty("S2"), x.ty("L1"), x.ty("L2"));
        assert_eq!(x.plan(s1), x.plan(s2), "S1 and S2 drop alike: one plan");
        assert_eq!(x.plan(l1), x.plan(l2), "L1 and L2 drop alike: one plan");
        assert_ne!(x.plan(s1), x.plan(l1), "String/Vec fields are not DropLog fields");
        let l = x.u.layout_of(s1);
        let DropPlan::Flat { user_drop: None, steps } = x.u.drop_plans.get(x.plan(s1)) else { panic!("S1: a flat plan without a destructor") };
        let offs: Vec<u32> = steps.iter().map(|s| s.off).collect();
        assert_eq!(offs, [l.fields[1], l.fields[3]], "S1's steps: s, then v (declaration order)");
        assert_eq!(steps[0].callee, steps[1].callee, "String drops as Vec<u8>: one callee");
        let id = x.id(FnKey::Glue(GLUE_DROP, s1));
        assert_eq!(id, x.id(FnKey::Glue(GLUE_DROP, s2)), "one slot for S1's and S2's drop glue");
        assert!(x.u.fns[id as usize].name().starts_with("drop_plan<2 steps>#"), "the slot's name: {}", x.u.fns[id as usize].name());
        x.verify(&[s1, s2, l1, l2]);
        run_checked(&mut x);
        assert_eq!(stats().2, 0, "no verification mismatch");
        std::mem::forget(x.u);
    }

    #[test]
    fn drop_plan_nested_wrapper_flattening() {
        isolated_test!(drop_plan_nested_wrapper_flattening);
        let x = Fixture::new("flatten");
        let (o1, o2, wrap, s) = (x.ty("Outer1"), x.ty("Outer2"), x.ty("Wrap"), x.string());
        assert_eq!(x.plan(o1), x.plan(o2), "Outer1 {{ pad, w: Wrap(String) }} drops as Outer2 {{ pad, v: Vec<u8> }}");
        let DropPlan::Flat { user_drop: None, steps } = x.u.drop_plans.get(x.plan(o1)) else { panic!("Outer1: a flat plan") };
        assert_eq!(steps.len(), 1, "one step, flattened through Wrap and String");
        assert_eq!(steps[0].off, 8, "the flattened field's offset");
        assert_eq!(callee_key(&x.u, &steps[0].callee), x.key(x.vec(x.u.tcx.tys.u8_)), "the step calls Vec<u8>'s drop");
        assert_eq!(x.key(wrap), x.key(s), "Wrap(String) drops as its String (offset-0 unwrap)");
        assert_eq!(x.key(s), x.key(x.vec(x.u.tcx.tys.u8_)), "String drops as its Vec<u8>");
        let pair = x.tuple(&[x.ty("Wrap"), x.u.tcx.tys.u64_]);
        assert_eq!(x.key(pair), x.key(s), "a tuple around a wrapper, unwrapped twice");
        x.verify(&[o1, o2, wrap, s, pair]);
        std::mem::forget(x.u);
    }

    #[test]
    fn drop_plan_option_niche_sharing() {
        isolated_test!(drop_plan_option_niche_sharing);
        let x = Fixture::new("niche");
        let tys = &x.u.tcx.tys;
        let (os, ov) = (x.option(x.string()), x.option(x.vec(tys.u8_)));
        assert_eq!(x.plan(os), x.plan(ov), "Option<String> and Option<Vec<u8>> share a plan");
        assert!(matches!(x.u.drop_plans.get(x.plan(os)), DropPlan::Enum { user_drop: None, kind: EnumDropKind::NicheUntaggedOnly { .. } }), "Option<String>: only Some drops");
        let (ba, bb) = (x.option(x.boxed(x.ty("PodA"))), x.option(x.boxed(x.ty("PodB"))));
        assert_eq!(x.plan(ba), x.plan(bb), "Option<Box<PodA>> and Option<Box<PodB>> share a plan");
        let DropPlan::Enum { kind: EnumDropKind::NicheUntaggedOnly { start, span, steps, .. }, .. } = x.u.drop_plans.get(x.plan(ba)) else { panic!("Option<Box<PodA>>: a niche plan") };
        assert_eq!((start, span, steps.len()), (0, 0, 1), "a null pointer is None; Some drops its box");
        let bl = x.option(x.boxed(x.ty("DropLog")));
        assert!(matches!(x.key(x.boxed(x.ty("DropLog"))), FnKey::Glue(GLUE_DROP, _)), "Box<DropLog>: its destructor alone under its own key keeps its glue (no 1-of-1 plan)");
        assert!(matches!(x.u.drop_plans.get(x.plan(bl)), DropPlan::Enum { kind: EnumDropKind::NicheUntaggedOnly { .. }, .. }));
        x.verify(&[os, ov, ba, bb, bl]);
        std::mem::forget(x.u);
    }

    #[test]
    fn drop_plan_direct_enum_and_single_variant() {
        isolated_test!(drop_plan_direct_enum_and_single_variant);
        let x = Fixture::new("enum");
        let tys = &x.u.tcx.tys;
        let (rs, rv) = (x.result(x.string(), tys.u64_), x.result(x.vec(tys.u8_), tys.prim(Prim::I64)));
        assert_eq!(x.plan(rs), x.plan(rv), "Result<String, u64> and Result<Vec<u8>, i64> share a plan (Err drops nothing)");
        let (e3, e4) = (x.ty("E3"), x.ty("E4"));
        assert_eq!(x.plan(e3), x.plan(e4), "E3 and E4 share a plan");
        let DropPlan::Enum { user_drop: None, kind: EnumDropKind::Direct { variants, .. } } = x.u.drop_plans.get(x.plan(e3)) else { panic!("E3: a Direct plan") };
        assert_eq!(variants.len(), 1, "only B has a payload to drop");
        let infallible = x.result(x.string(), tys.intern(TyKind::Never));
        assert_eq!(x.key(infallible), x.key(x.vec(tys.u8_)), "Result<String, Infallible> (Infallible = !) is single-variant: it drops as Vec<u8>");
        x.verify(&[rs, rv, e3, e4, infallible]);
        std::mem::forget(x.u);
    }

    #[test]
    fn drop_plan_packed_field_alignment_and_unwind_ladder() {
        isolated_test!(drop_plan_packed_field_alignment_and_unwind_ladder);
        let mut x = Fixture::new("packed");
        let p = x.ty("Packed");
        let DropPlan::Flat { user_drop: None, steps } = x.u.drop_plans.get(x.plan(p)) else { panic!("Packed: a flat plan") };
        let al = x.u.layout_of(x.ty("AlignedLog"));
        assert_eq!(steps.iter().map(|s| s.packed_copy).collect::<Vec<_>>(), [Some((al.size, al.align)), Some((1, 1))], "each field moved to an aligned temporary");
        assert!(steps.iter().all(|s| s.may_unwind), "user destructors may unwind: a ladder");
        x.verify(&[p]);
        run_checked(&mut x);
        std::mem::forget(x.u);
    }

    #[test]
    fn drop_plan_array_and_union_and_unsized_exclusion() {
        isolated_test!(drop_plan_array_and_union_and_unsized_exclusion);
        let mut x = Fixture::new("array");
        for element in [x.string(), x.ty("DropLog")] {
            let [short, long] = [33, 4096].map(|n| {
                let array = x.array(element, n);
                let body = super::super::glue::glue_func(&mut x.u, GLUE_DROP, array);
                body.blocks.iter().map(|block| block.insts.len() + 1).sum::<usize>()
            });
            assert!(short == long && long < 32, "a long array's glue is a loop: {short} and {long} instructions");
        }
        let tys = &x.u.tcx.tys;
        let (au, ai) = (x.array(x.boxed(tys.u64_), 4), x.array(x.boxed(tys.prim(Prim::I64)), 4));
        assert_eq!(x.plan(au), x.plan(ai), "[Box<u64>; 4] and [Box<i64>; 4] share a plan");
        let DropPlan::Flat { steps, .. } = x.u.drop_plans.get(x.plan(au)) else { panic!("an array: a flat plan") };
        assert_eq!((steps.len(), steps[0].count, steps[0].stride), (1, 4, 8), "one counted step");
        assert_eq!(x.key(x.array(x.string(), 1)), x.key(x.string()), "[String; 1] drops as its String");
        assert!(matches!(x.key(x.array(x.string(), 33)), FnKey::Glue(GLUE_DROP, _)), "a long array keeps its own glue");
        let un = x.ty("Un");
        assert!(matches!(x.key(un), FnKey::Glue(GLUE_DROP, t) if t == un), "a union with Drop: its destructor alone, its own glue");
        for (what, t) in [("[String]", tys.intern(TyKind::Slice(x.string()))), ("str", tys.str_), ("Tail", x.ty("Tail"))] {
            assert!(matches!(x.key(t), FnKey::Glue(GLUE_DROP, k) if k == t), "{what} is unsized: its own glue");
            assert!(build_drop_plan(&x.u, t).is_none(), "{what}: no plan");
        }
        assert_eq!(x.key(x.ty("PodA")), unit_glue(&x.u), "a type that needs no drop: ()'s glue");
        x.verify(&[au, ai, x.array(x.string(), 1), un]);
        std::mem::forget(x.u);
    }
}
