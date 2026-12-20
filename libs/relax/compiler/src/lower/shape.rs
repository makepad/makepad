//! Shape-keyed sharing of generic instances (SPCS, W2.2b). A generic fn's body is summarised once
//! per definition (`param_summary`): for each type parameter, how much of the type the body can
//! observe -- nothing (`Phantom`), its layout (`LayoutNoDrop`), its layout and its drop
//! (`LayoutWithDrop`), or its identity (`Nominal`: trait dispatch, type names, vtables, consts,
//! closures, formatting). An instance's `ShapeKey` replaces each argument by what the body sees
//! of it (`canonical_shape`): two instances with equal keys run the same machine code. The first
//! instance of a key compiled is its exemplar (`ShapePool`); a later one runs the exemplar's code
//! through its own slot word (`FnEntry::alias_of`, jit/unit.rs `attach_alias`), keeping its own
//! slot, thunk and fn-pointer identity.
//!
//! Any crate's generic fns are shared but a provided crate's (W2.2c; W2.2b shared Relax std's
//! alone). A summary reads the bodies of `def` and of the callees it follows: Relax std's never
//! change, so a summary that read no other crate's callee (`cacheable_alias`) holds for as long as
//! the two instances' own code keys; one that did holds while those callees' crates keep their
//! fingerprints (`dep_crates`), which the stored alias carries (cache.rs `KIND_ALIAS`, also for
//! drop glues: `plan_equiv_with_deps`, `dtor_glue_key_with_deps`). Argument types follow `shape_safe_ty`: no provided crate's
//! type, no coroutine, no open or erroneous type -- a type a live session watches may be shared,
//! as a live edit takes the aliases its change reaches apart (reload/transaction/invalidate.rs
//! `expand_aliases`: the summaries are made again, and every alias of a rebuilt exemplar builds
//! its own code), and a watched type's own drop glue runs the code of its drop plan
//! (drop_plan.rs `live_glue_key`) or of a glue whose destructor has its shape (`dtor_glue_key`).
//!
//! `RELAX_NO_SPCS` turns sharing off. `RELAX_SHAPE_VERIFY=1` lowers both instances of every alias
//! and compares their bodies (`verify_shape_rir_eq`), panicking on a difference.
//! `RELAX_SPCS_STATS=1` prints the counters at the end of the run (`stats_line`).

use super::*;
use crate::jit::{is_drop_plan_glue, drop_plan_id, DropPlanId, GLUE_DROP};
use super::drop_plan::{DropCallee, DropPlan, DropStep, EnumDropKind, UserDrop};
use crate::types::TypeFlags;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// How deep the summaries of callees are followed (deeper: the arguments are nominal).
const MAX_CALL_DEPTH: usize = 16;
/// How deep an ADT's field types are followed for a projection or a drop.
const MAX_TYPE_DEPTH: u32 = 8;
/// How many types one summary scans for their layout (past it: the type is nominal).
const MAX_SCANNED: usize = 4096;

/// Slots that took an exemplar's code (attach_alias), exemplars registered, aliases verified, and
/// verification mismatches.
static ALIASED: AtomicU64 = AtomicU64::new(0);
static EXEMPLARS: AtomicU64 = AtomicU64::new(0);
static VERIFIED: AtomicU64 = AtomicU64::new(0);
static MISMATCHES: AtomicU64 = AtomicU64::new(0);

/// What this module holds of a run, as a fresh process has it (jit::reset_statics).
pub(crate) fn reset_statics() {
    ALIASED.store(0, Ordering::Relaxed);
    EXEMPLARS.store(0, Ordering::Relaxed);
    VERIFIED.store(0, Ordering::Relaxed);
    MISMATCHES.store(0, Ordering::Relaxed);
}

/// Whether instances share code by shape (RELAX_NO_SPCS turns it off, for a comparison run).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_NO_SPCS").is_none())
}

/// RELAX_SPCS_STATS=1: the run's sharing counters are printed at its end (`stats_line`).
pub(crate) fn stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_SPCS_STATS").is_some_and(|v| v == "1"))
}

/// RELAX_SHAPE_VERIFY=1 (shared with drop plans): every alias is checked against a fresh lowering.
pub(crate) fn verify_on() -> bool {
    super::drop_plan::verify_on()
}

/// (aliases attached, exemplars registered, aliases verified, verification mismatches).
pub(crate) fn stats() -> (u64, u64, u64, u64) {
    (ALIASED.load(Ordering::Relaxed), EXEMPLARS.load(Ordering::Relaxed), VERIFIED.load(Ordering::Relaxed), MISMATCHES.load(Ordering::Relaxed))
}

/// The counters as one line (RELAX_SPCS_STATS).
pub(crate) fn stats_line() -> String {
    let (a, e, v, m) = stats();
    format!("SPCS: {a} slots shared an exemplar's code, {e} exemplars, {v} aliases verified, {m} mismatches")
}

pub(crate) fn note_aliased() {
    ALIASED.fetch_add(1, Ordering::Relaxed);
}

// ---------------------------------------------------------------- the summary

/// Monotonic 4-point lattice of how a generic body observes type parameter `i`:
/// `Phantom < LayoutNoDrop < LayoutWithDrop < Nominal`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[repr(u8)]
pub enum ParamUsage {
    /// The parameter never influences layout, ABI, drops, constants or callees (`PhantomData<T>`,
    /// an unused parameter).
    Phantom = 0,
    /// Only its size, alignment, leaves, niche, pointer attributes and layout flags.
    LayoutNoDrop = 1,
    /// Its layout and its drop: equal keys need the same drop code (`CanonDropSlot`).
    LayoutWithDrop = 2,
    /// Its identity: trait impls, associated items, vtables, type names, constants, closures,
    /// formatting, intrinsics that read more than the layout. Never folded.
    Nominal = 3,
}

impl ParamUsage {
    #[inline]
    pub const fn join(self, other: Self) -> Self {
        if (self as u8) >= (other as u8) { self } else { other }
    }
}

/// The summary of a generic `DefId`, made once from its un-instantiated `tcx.typeck` body.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MonoParamSummary {
    /// One per compact type/const parameter (`generic_indices_of(def).types_consts`). A const
    /// parameter's argument is always compared exactly (`shape_key_of`).
    pub params: Box<[ParamUsage]>,
    /// At least one parameter is below `Nominal`.
    pub shareable: bool,
    /// `def` is not shared at all (a provided crate's fn, another ABI, an `asm!`, a coroutine, a
    /// closure or inline const, type errors, coverage counters, no parameters).
    pub whole_fn_nominal: bool,
    /// Every callee whose summary this one read is `def` itself or Relax std's: what it says
    /// changes only with `def`'s own text, which `def`'s instances' code keys hold, so an alias
    /// made from it holds in the disk cache (`KIND_ALIAS`) with the code keys alone. Otherwise
    /// it holds while the crates in `dep_crates` keep their fingerprints: the cache key hashes
    /// no other callee's body.
    pub cacheable_alias: bool,
    /// The crates other than Relax std's of the callees whose summaries this one read
    /// (transitively), sorted and deduplicated: an alias made from it holds while each of them has
    /// the fingerprint it had (cache.rs `KIND_ALIAS` stores them with the alias). Empty exactly
    /// when `cacheable_alias`.
    pub dep_crates: Box<[u32]>,
}

impl MonoParamSummary {
    fn nominal(n: usize) -> Self {
        MonoParamSummary { params: vec![ParamUsage::Nominal; n].into_boxed_slice(), shareable: false, whole_fn_nominal: true, cacheable_alias: true, dep_crates: Box::new([]) }
    }
}

/// `def`'s summary (made on the first ask, then kept in `Unit::param_summaries`). Callees are
/// summarised as they are met, at most MAX_CALL_DEPTH deep: a call back into a definition whose
/// summary is being made (recursion other than a call of itself with its own parameters) makes
/// the arguments nominal, so every summary kept is a safe one.
pub(crate) fn param_summary(u: &Unit, def: DefId) -> Arc<MonoParamSummary> {
    let mut stack = SummaryStack::default();
    summary_at(u, def, &mut stack)
}

/// The definitions whose summaries are being made (outermost first), and how many times a
/// summary under them was cut short: a call back into one of them, or MAX_CALL_DEPTH.
#[derive(Default)]
struct SummaryStack {
    defs: Vec<DefId>,
    cuts: u32,
}

impl std::ops::Deref for SummaryStack {
    type Target = Vec<DefId>;
    fn deref(&self) -> &Vec<DefId> {
        &self.defs
    }
}

impl std::ops::DerefMut for SummaryStack {
    fn deref_mut(&mut self) -> &mut Vec<DefId> {
        &mut self.defs
    }
}

fn summary_at(u: &Unit, def: DefId, stack: &mut SummaryStack) -> Arc<MonoParamSummary> {
    if let Some(s) = u.param_summaries.get(&def) {
        return s;
    }
    let n = u.tcx.generic_indices_of(&u.prog, def).types_consts.len();
    let (outermost, cuts) = (stack.is_empty(), stack.cuts);
    let s = Arc::new(summarise(u, def, n, stack));
    // A callee's summary cut short by where it was asked from (its callers on the stack, their
    // depth) is nominal there only: it is kept when it is asked for itself.
    if outermost || stack.cuts == cuts {
        u.param_summaries.insert(def, s.clone());
    }
    s
}

fn summarise(u: &Unit, def: DefId, n: usize, stack: &mut SummaryStack) -> MonoParamSummary {
    let d = u.prog.def(def);
    if stack.len() >= MAX_CALL_DEPTH {
        stack.cuts += 1;
        return MonoParamSummary::nominal(n);
    }
    if n == 0 || !matches!(d.kind, DefKind::Fn | DefKind::AssocFn) || provided_crate(u, d.krate) || crate::coverage::on() {
        return MonoParamSummary::nominal(n);
    }
    // another ABI (C aggregate classification), rust-call, an intrinsic declaration
    match u.tcx.fn_item_sig(&u.prog, def) {
        Some(sig) if sig.header.abi == crate::types::Abi::Rust && !sig.rustc_intrinsic() && !sig.header.c_variadic => {}
        _ => return MonoParamSummary::nominal(n),
    }
    let body = u.tcx.typeck(&u.prog, def);
    if !body.errors.is_empty() || !body.deferred_misses.is_empty() || !body.awaits.is_empty()
        || !body.inline_const_types.is_empty() || !body.struct_defaults.is_empty()
        || !body.closure_sigs.is_empty() || !body.min_captures.is_empty() || !body.closures.is_empty()
        || u.tcx.tys.flags(body.ret).intersects(TypeFlags::HAS_TY_OPAQUE) {
        return MonoParamSummary::nominal(n);
    }
    stack.push(def);
    let mut sc = Scan { u, def, usage: vec![ParamUsage::Phantom; n], whole: false, cacheable: true, dep_crates: Vec::new(), stack, scanned: Default::default(), dropped: Default::default(), adt_proj: Default::default() };
    sc.body(&body);
    let (whole, cacheable_alias) = (sc.whole, sc.cacheable);
    let usage = std::mem::take(&mut sc.usage);
    let mut dep_crates = std::mem::take(&mut sc.dep_crates);
    stack.pop();
    if whole {
        return MonoParamSummary::nominal(n);
    }
    dep_crates.sort_unstable();
    dep_crates.dedup();
    debug_assert_eq!(dep_crates.is_empty(), cacheable_alias);
    let shareable = usage.iter().any(|&x| x < ParamUsage::Nominal);
    MonoParamSummary { params: usage.into_boxed_slice(), shareable, whole_fn_nominal: false, cacheable_alias, dep_crates: dep_crates.into_boxed_slice() }
}

/// Crate `krate` is a provided crate (its code and types are the host's: never shared).
fn provided_crate(u: &Unit, krate: u32) -> bool {
    u.provided.iter().any(|(k, _)| *k == krate)
}

/// Whether `t` may stand in a shape key or a drop plan made at run time (W2.2c): closed and free of
/// errors, no coroutine, and nothing of a provided crate (`Unit::provided`, its opaque types, a
/// type crossing its boundary: a provided crate's edit takes its own path, which no alias may
/// meet). A type a live session watches may: its edits take the aliases it reaches apart.
pub(crate) fn shape_safe_ty(u: &Unit, t: TyId) -> bool {
    if u.tcx.tys.flags(t).intersects(TypeFlags::HAS_TY_PARAM | TypeFlags::HAS_INFER | TypeFlags::HAS_ERROR) {
        return false;
    }
    if !u.provided.is_empty() && u.provided_shared_contains(t) {
        return false;
    }
    shape_safe_walk(u, t, 0)
}

fn shape_safe_walk(u: &Unit, t: TyId, depth: u32) -> bool {
    if depth > 64 {
        return false;
    }
    let tys = &u.tcx.tys;
    let def_ok = |d: DefId| !provided_crate(u, u.prog.def(d).krate) && !u.provided_types.contains_key(&d);
    let file_ok = |file: u32| u.prog.file_crate.get(file as usize).is_some_and(|&k| !provided_crate(u, k));
    let all = |v: &[TyId]| v.iter().all(|x| shape_safe_walk(u, *x, depth + 1));
    match tys.kind(t) {
        TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::Const(_) => true,
        TyKind::Tuple(v) => all(tys.list(*v)),
        TyKind::Array(e, _) | TyKind::Slice(e) | TyKind::Ref(_, e, _) | TyKind::Ptr(_, e) => shape_safe_walk(u, *e, depth + 1),
        TyKind::Adt(d, v, _) => def_ok(*d) && all(tys.list(*v)),
        TyKind::Foreign(d) => def_ok(*d),
        TyKind::FnPtr(ps, r, _, _) => all(tys.list(*ps)) && shape_safe_walk(u, *r, depth + 1),
        TyKind::FnDef(d, v, _) => def_ok(*d) && all(tys.list(*v)),
        TyKind::Closure(file, _, args) => {
            !u.tcx.is_coroutine(t) && file_ok(*file) && shape_safe_walk(u, args.parent_args, depth + 1) && shape_safe_walk(u, args.tupled_upvars_ty, depth + 1)
        }
        TyKind::Dyn(d, v, bs, ..) => def_ok(*d) && all(tys.list(*v)) && tys.list(*bs).iter().all(|b| shape_safe_walk(u, b.1, depth + 1)),
        // an alias, a parameter, an inference variable, an error, a bound or placeholder type
        _ => false,
    }
}

/// One summary being made: the usage of each parameter so far.
struct Scan<'a, 's> {
    u: &'a Unit,
    def: DefId,
    usage: Vec<ParamUsage>,
    /// the body cannot be shared at all
    whole: bool,
    /// no callee outside Relax std (but `def`) was read (`MonoParamSummary::cacheable_alias`)
    cacheable: bool,
    /// the crates of the callees outside Relax std that were read (`MonoParamSummary::dep_crates`)
    dep_crates: Vec<u32>,
    stack: &'s mut SummaryStack,
    /// types already scanned for their layout / for a drop
    scanned: crate::fxhash::HashSet<TyId>,
    dropped: crate::fxhash::HashSet<TyId>,
    /// per ADT: its fields reach a projection or an opaque type
    adt_proj: crate::fxhash::HashMap<DefId, bool>,
}

fn has_param(u: &Unit, t: TyId) -> bool {
    u.tcx.tys.flags(t).intersects(TypeFlags::HAS_TY_PARAM)
}

impl Scan<'_, '_> {
    fn bump(&mut self, i: u32, to: ParamUsage) {
        match self.usage.get_mut(i as usize) {
            Some(x) => *x = x.join(to),
            None => self.whole = true,
        }
    }

    /// Every parameter in `t` (type or const) gets at least `to`.
    fn bump_all(&mut self, t: TyId, to: ParamUsage) {
        if !has_param(self.u, t) {
            return;
        }
        let mut params = Vec::new();
        collect_params(self.u, t, &mut params, 0);
        if params.is_empty() {
            // (a parameter `collect_params` cannot reach: the whole body)
            self.whole = true;
        }
        for i in params {
            self.bump(i, to);
        }
    }

    fn bump_list(&mut self, l: crate::types::TyList, to: ParamUsage) {
        let v = self.u.tcx.tys.list(l).to_vec();
        for t in v {
            self.bump_all(t, to);
        }
    }

    /// A value of type `t` exists in the body: its layout is read.
    fn layout(&mut self, t: TyId) {
        if !has_param(self.u, t) || !self.scanned.insert(t) {
            return;
        }
        let tys = &self.u.tcx.tys;
        match tys.kind(t).clone() {
            TyKind::Param(i) => self.bump(i, ParamUsage::LayoutNoDrop),
            TyKind::Ref(_, e, _) | TyKind::Ptr(_, e) | TyKind::Slice(e) => self.layout(e),
            TyKind::Array(e, c) => {
                self.layout(e);
                self.konst(c);
            }
            TyKind::Tuple(v) => {
                for x in tys.list(v).to_vec() {
                    self.layout(x);
                }
            }
            TyKind::Adt(d, args, _) => {
                let Some(adt) = self.u.tcx.adts.get(&d) else {
                    self.bump_all(t, ParamUsage::Nominal);
                    return;
                };
                if adt.is_phantom_data() {
                    return;
                }
                // a field laid out from a projection of a parameter: the layout is the impl's
                if self.adt_projects(d, 0) {
                    self.bump_list(args, ParamUsage::Nominal);
                    return;
                }
                // (a type that grows without end through its fields: by identity)
                if self.scanned.len() > MAX_SCANNED {
                    self.bump_all(t, ParamUsage::Nominal);
                    return;
                }
                // its layout is its fields' (a `PhantomData<T>` field reads nothing of T)
                let adt = adt.clone();
                let args_v = tys.list(args).to_vec();
                for v in &adt.variants {
                    for f in &v.fields {
                        let ft = tys.subst_erasing_regions(f.ty, args_v.as_slice());
                        self.layout(ft);
                    }
                }
            }
            TyKind::FnPtr(ps, r, _, _) => {
                for x in tys.list(ps).to_vec() {
                    self.layout(x);
                }
                self.layout(r);
            }
            // a fn item named as a value: a reference to its instance
            TyKind::FnDef(d, args, _) => {
                let args = tys.list(args).to_vec();
                self.callee(d, &args);
            }
            TyKind::Const(c) => self.konst(c),
            // closures (their environment and their parent's identity), trait objects, aliases
            _ => self.bump_all(t, ParamUsage::Nominal),
        }
    }

    fn konst(&mut self, c: relax_types::consts::Const) {
        let t = self.u.tcx.tys.intern(TyKind::Const(c));
        if has_param(self.u, t) {
            self.bump_all(t, ParamUsage::Nominal);
        }
    }

    /// A value of type `t` may be dropped in the body.
    fn drop_of(&mut self, t: TyId, depth: u32) {
        if !has_param(self.u, t) || !self.dropped.insert(t) {
            return;
        }
        if depth > MAX_TYPE_DEPTH {
            self.bump_all(t, ParamUsage::Nominal);
            return;
        }
        let tys = &self.u.tcx.tys;
        match tys.kind(t).clone() {
            TyKind::Param(i) => self.bump(i, ParamUsage::LayoutWithDrop),
            TyKind::Ref(..) | TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::FnDef(..) => {}
            TyKind::Array(e, _) | TyKind::Slice(e) => self.drop_of(e, depth + 1),
            TyKind::Tuple(v) => {
                for x in tys.list(v).to_vec() {
                    self.drop_of(x, depth + 1);
                }
            }
            TyKind::Adt(d, args, _) => {
                let Some(adt) = self.u.tcx.adts.get(&d).cloned() else {
                    self.bump_all(t, ParamUsage::Nominal);
                    return;
                };
                if adt.is_phantom_data() || adt.is_manually_drop() {
                    return;
                }
                let args_v = tys.list(args).to_vec();
                // its destructor: a call of `<Adt<args> as Drop>::drop`. Every argument's layout
                // is read too, whatever the destructor reads of it: whether the drop may unwind
                // (an unwind edge at each drop: Unit::drop_may_unwind) follows the arguments of a
                // std ADT with a destructor, `PhantomData<T>` ones included, and that fact is in
                // the argument's shape (SHAPE_DROP_MAY_UNWIND) only when it is laid out
                if let Some(dtor) = self.u.tcx.adt_destructor(d) {
                    for &a in &args_v {
                        self.layout(a);
                    }
                    match dtor_args(self.u, d, dtor.did, &args_v) {
                        Some(dargs) => self.callee(dtor.did, &dargs),
                        None => self.bump_list(args, ParamUsage::Nominal),
                    }
                }
                // a Box drops its contents before its own drop frees them
                if adt.is_box() {
                    if let Some(&inner) = args_v.first() {
                        self.drop_of(inner, depth + 1);
                    }
                }
                // (a union's fields are never dropped)
                if adt.is_union() {
                    return;
                }
                for v in &adt.variants {
                    for f in &v.fields {
                        let ft = tys.subst_erasing_regions(f.ty, args_v.as_slice());
                        self.drop_of(ft, depth + 1);
                    }
                }
            }
            // a closure's captures, a trait object's vtable, an alias: by identity
            _ => self.bump_all(t, ParamUsage::Nominal),
        }
    }

    /// Whether `d`'s fields (followed through the ADTs they name) hold a projection or an opaque
    /// type: its layout at given arguments is then the impls', not the arguments' layouts.
    fn adt_projects(&mut self, d: DefId, depth: u32) -> bool {
        if let Some(&x) = self.adt_proj.get(&d) {
            return x;
        }
        if depth > MAX_TYPE_DEPTH {
            return true;
        }
        // (assumed not while its fields are walked: a recursive type is decided by its other fields)
        self.adt_proj.insert(d, false);
        let Some(adt) = self.u.tcx.adts.get(&d).cloned() else {
            self.adt_proj.insert(d, true);
            return true;
        };
        let mut found = false;
        'walk: for v in &adt.variants {
            for f in &v.fields {
                if self.ty_projects(f.ty, depth) {
                    found = true;
                    break 'walk;
                }
            }
        }
        self.adt_proj.insert(d, found);
        found
    }

    fn ty_projects(&mut self, t: TyId, depth: u32) -> bool {
        let tys = &self.u.tcx.tys;
        if tys.flags(t).intersects(TypeFlags::HAS_TY_PROJECTION | TypeFlags::HAS_TY_OPAQUE | TypeFlags::HAS_ALIAS) {
            return true;
        }
        match tys.kind(t).clone() {
            TyKind::Adt(d, args, _) => {
                let args = tys.list(args).to_vec();
                args.into_iter().any(|a| self.ty_projects(a, depth + 1)) || self.adt_projects(d, depth + 1)
            }
            TyKind::Ref(_, e, _) | TyKind::Ptr(_, e) | TyKind::Slice(e) | TyKind::Array(e, _) => self.ty_projects(e, depth + 1),
            TyKind::Tuple(v) => tys.list(v).to_vec().into_iter().any(|x| self.ty_projects(x, depth + 1)),
            _ => false,
        }
    }

    /// The body names instance `d<args>`: calls it, takes it as a value, reads it.
    fn callee(&mut self, d: DefId, args: &[TyId]) {
        if !args.iter().any(|&a| has_param(self.u, a)) {
            return;
        }
        let u = self.u;
        let def = u.prog.def(d);
        let nominal = |me: &mut Self| {
            for &a in args {
                me.bump_all(a, ParamUsage::Nominal);
            }
        };
        match def.kind {
            DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn => {
                // an intrinsic: what it reads of its type arguments
                let intrinsic = def.kind == DefKind::ForeignFn && u.is_intrinsic(d)
                    || u.tcx.fn_item_sig(&u.prog, d).is_some_and(|s| s.rustc_intrinsic());
                if intrinsic {
                    return self.intrinsic(u.prog.name(d), args);
                }
                // a call of itself with its own parameters: what the body does already
                if d == self.def && args.iter().enumerate().all(|(k, &a)| matches!(u.tcx.tys.kind(a), TyKind::Param(i) if *i as usize == k)) {
                    return;
                }
                // a trait's item (its impl is chosen by the arguments), a foreign fn, a provided
                // crate's fn
                if def.kind == DefKind::ForeignFn || u.prog.def(def.parent).kind == DefKind::Trait || provided_crate(u, def.krate) {
                    return nominal(self);
                }
                if self.stack.contains(&d) || self.stack.len() >= MAX_CALL_DEPTH {
                    self.stack.cuts += 1;
                    return nominal(self);
                }
                // (a callee outside Relax std may change between runs, and no code key of this
                // def's instances holds its body: an alias read from it is not stored)
                if def.krate != u.core_crate {
                    self.cacheable = false;
                    self.dep_crates.push(def.krate);
                }
                let cs = summary_at(u, d, self.stack);
                if !cs.dep_crates.is_empty() {
                    self.cacheable = false;
                    self.dep_crates.extend_from_slice(&cs.dep_crates);
                }
                if cs.whole_fn_nominal || cs.params.len() != args.len() {
                    return nominal(self);
                }
                for (k, &a) in args.iter().enumerate() {
                    self.arg(a, cs.params[k]);
                }
            }
            // a constructor: the type it builds
            DefKind::Struct | DefKind::Variant => {
                for &a in args {
                    self.layout(a);
                }
            }
            DefKind::Const | DefKind::AssocConst if sized_type_property(u, d) => {
                for &a in args {
                    self.layout(a);
                }
            }
            DefKind::Static => {}
            _ => nominal(self),
        }
    }

    /// An argument `a` handed to a callee parameter the callee uses at `level`.
    fn arg(&mut self, a: TyId, level: ParamUsage) {
        match level {
            ParamUsage::Phantom => {
                // a parameter passed through as it is reads nothing; inside a type, its layout
                if !matches!(self.u.tcx.tys.kind(a), TyKind::Param(_)) {
                    self.layout(a);
                }
            }
            ParamUsage::LayoutNoDrop => self.layout(a),
            ParamUsage::LayoutWithDrop => {
                self.layout(a);
                self.drop_of(a, 0);
            }
            ParamUsage::Nominal => self.bump_all(a, ParamUsage::Nominal),
        }
    }

    /// Intrinsic `name` at type arguments `args` (lower/intrinsics.rs).
    fn intrinsic(&mut self, name: &str, args: &[TyId]) {
        let level = match name {
            "size_of" | "align_of" | "min_align_of" | "pref_align_of" | "size_of_val" | "align_of_val" | "min_align_of_val"
            | "ptr_read" | "ptr_write" | "ptr_add" | "ptr_add_mut" | "ptr_sub" | "ptr_sub_mut" | "arith_offset" | "ptr_offset_from" | "ptr_offset_from_unsigned"
            | "copy_nonoverlapping" | "copy" | "write_bytes" | "zeroed" | "uninit" | "forget" | "black_box" | "transmute" | "transmute_unchecked"
            | "assume" | "likely" | "unlikely" | "volatile_load" | "volatile_store" | "read_via_copy" | "write_via_move" | "unreachable"
            | "abort" | "ptr_guaranteed_cmp" | "is_primitive_scalar" => ParamUsage::LayoutNoDrop,
            // predicates on the type itself: exactly the shape's flags only for a bare parameter
            "needs_drop" | "is_freeze" | "is_copy" => {
                for &a in args {
                    match self.u.tcx.tys.kind(a) {
                        TyKind::Param(i) => self.bump(*i, ParamUsage::LayoutNoDrop),
                        _ => self.bump_all(a, ParamUsage::Nominal),
                    }
                }
                return;
            }
            "drop_in_place" => ParamUsage::LayoutWithDrop,
            _ => ParamUsage::Nominal,
        };
        for &a in args {
            self.arg(a, level);
        }
    }

    /// Everything the typeck body names.
    fn body(&mut self, b: &Body) {
        let u = self.u;
        // the types of every value: their layouts, and their drops
        let mut tys: Vec<TyId> = Vec::with_capacity(b.locals.len() + 1);
        tys.push(b.ret);
        tys.extend(b.locals.iter().map(|l| l.ty));
        tys.extend(b.expr_ty.iter().enumerate().filter(|(i, _)| b.expr_typed.get(*i)).map(|(_, t)| *t));
        tys.extend(b.pat_ty.iter().enumerate().filter(|(i, _)| b.pat_typed.get(*i)).map(|(_, t)| *t));
        for t in tys {
            if self.whole {
                return;
            }
            self.layout(t);
            self.drop_of(t, 0);
        }
        // paths: fns, constants, constructors (an expression's or a pattern's)
        for (&k, &l) in b.res_args.iter() {
            let r = if k & crate::typeck::PAT_KEY != 0 { b.pat_res.get(&(k & !crate::typeck::PAT_KEY)) } else { b.res.get(&k) };
            let args = u.tcx.tys.list(l).to_vec();
            match r {
                Some(Res::Def(d)) => self.callee(*d, &args),
                // (a const parameter's value: compared exactly at the key)
                Some(Res::ConstParam(_)) | Some(Res::Local(_)) => {
                    for a in args { self.bump_all(a, ParamUsage::Nominal); }
                }
                _ => {
                    for a in args { self.bump_all(a, ParamUsage::Nominal); }
                }
            }
        }
        for m in b.methods.values() {
            let args = u.tcx.tys.list(m.args).to_vec();
            self.callee(m.def, &args);
        }
        // trait calls the type check selected for the body (operators, indexing, `for`, `?`)
        for m in b.binops.values() {
            self.bump_list(m.args, ParamUsage::Nominal);
        }
        for &(_, l) in b.ov_index.values().chain(b.mutable_index.values()).chain(b.for_next.values()).chain(b.try_from_residual.values()) {
            self.bump_list(l, ParamUsage::Nominal);
        }
        // a range index of an array or a slice: lowered natively, from the layout, for a plain
        // range (`a..b`, `a..`, `..b`, `..`); an inclusive range (`a..=b`, `..=b`) and a `str`'s
        // go through the std `Index` impl typeck recorded (lower/places.rs `via_std`), a trait call
        for &(_, l) in b.std_index.values() {
            if std_index_inline(u, l) {
                for t in u.tcx.tys.list(l).to_vec() { self.layout(t); }
            } else {
                self.bump_list(l, ParamUsage::Nominal);
            }
        }
        for &(_, l, t) in b.for_into.values().chain(b.try_branch.values()) {
            self.bump_list(l, ParamUsage::Nominal);
            self.bump_all(t, ParamUsage::Nominal);
        }
        for c in b.call_traits.values() {
            self.bump_all(c.self_ty, ParamUsage::Nominal);
            self.bump_all(c.tupled_args, ParamUsage::Nominal);
        }
        for (&k, a) in b.adjustments.iter() {
            for adj in a.operand.iter().chain(a.value.iter()) {
                self.layout(adj.target);
                match adj.kind {
                    crate::typeck::adjustments::Adjust::Deref(Some((_, l))) => self.bump_list(l, ParamUsage::Nominal),
                    crate::typeck::adjustments::Adjust::Coerce(Coerce::ToDyn(x, y) | Coerce::Upcast(x, y)) => {
                        self.bump_all(x, ParamUsage::Nominal);
                        self.bump_all(y, ParamUsage::Nominal);
                    }
                    // a fn item (or a closure) made a fn pointer: the pointer names the instance
                    crate::typeck::adjustments::Adjust::Coerce(Coerce::ReifyFn | Coerce::ClosureFn) => {
                        self.bump_all(adj.target, ParamUsage::Nominal);
                        let e = ExprId(k & !(crate::typeck::DEREF_COERCE_KEY | crate::typeck::ASSIGN_VALUE_KEY));
                        let ix = b.expr_ix(e);
                        match b.expr_ty.get(ix).filter(|_| b.expr_typed.get(ix)) {
                            Some(&t) => self.bump_all(t, ParamUsage::Nominal),
                            None => self.whole = true,
                        }
                    }
                    _ => {}
                }
            }
        }
        for &t in b.hidden_types.values() {
            self.bump_all(t, ParamUsage::Nominal);
        }
        // `{name}` in a format string: formatted by its type's impl
        for r in b.fmt_named.values() {
            if let Res::Local(li) = r {
                if let Some(l) = b.locals.get(*li as usize) {
                    self.bump_all(l.ty, ParamUsage::Nominal);
                }
            }
        }
        self.exprs(b);
    }

    /// The body's expressions the tables do not show: built-in macros (formatting, `vec!`,
    /// `assert_eq!` lower trait calls of their operands' types), `asm!`, casts of a parameter,
    /// coroutines, inline consts and closures. Every expression is looked at, typed or not (an
    /// `asm!` in statement position has no type of its own), and a macro operand with no type
    /// is one whose lowering this scan cannot see: the body is not shared.
    fn exprs(&mut self, b: &Body) {
        let u = self.u;
        let pf = &u.prog.files[b.file as usize];
        let ast = &pf.ast;
        let n = b.expr_ty.len();
        let ty_of = |e: ExprId| -> Option<TyId> {
            let ix = b.expr_ix(e);
            b.expr_ty.get(ix).copied().filter(|_| b.expr_typed.get(ix))
        };
        for i in 0..n {
            if self.whole {
                return;
            }
            let id = if b.expr_lo2 == u32::MAX || (i as u32) < b.expr_n1 { b.expr_lo.wrapping_add(i as u32) } else { b.expr_lo2 + (i as u32 - b.expr_n1) };
            let e = ExprId(id);
            match ast.expr(e).kind() {
                ExprKind::Mac(row) => {
                    let m = *ast.row(row);
                    let name = ast.segs(m.path.segs).last().map_or("", |s| pf.text(ast.seg_name(*s)));
                    if name.contains("asm") {
                        self.whole = true;
                        return;
                    }
                    if m.args == NO_MAC_ARGS {
                        continue;
                    }
                    let margs = *ast.mac_arg(m.args);
                    if margs.asm.get().is_some() {
                        self.whole = true;
                        return;
                    }
                    for &x in ast.list(margs.exprs) {
                        match ty_of(x) {
                            Some(t) => self.bump_all(t, ParamUsage::Nominal),
                            None => {
                                self.whole = true;
                                return;
                            }
                        }
                    }
                }
                ExprKind::Cast(x, _) => {
                    for t in [ty_of(x), ty_of(e)].into_iter().flatten() {
                        if let TyKind::Param(i) = u.tcx.tys.kind(t) {
                            self.bump(*i, ParamUsage::Nominal);
                        }
                    }
                }
                ExprKind::ConstBlock(_) | ExprKind::Async(..) | ExprKind::Await(_) | ExprKind::Yield(_) | ExprKind::Closure(_) => {
                    self.whole = true;
                    return;
                }
                _ => {}
            }
        }
    }
}

/// Whether a `std_index` entry's `[base, index]` is lowered inline (lower/places.rs `via_std`
/// false): an array or a slice indexed by `Range`, `RangeFrom`, `RangeTo` or `RangeFull`.
fn std_index_inline(u: &Unit, l: crate::types::TyList) -> bool {
    let tys = &u.tcx.tys;
    let [base, index] = tys.list(l)[..] else { return false };
    matches!(tys.kind(base), TyKind::Slice(_) | TyKind::Array(..))
        && matches!(tys.kind(index), TyKind::Adt(d, ..) if matches!(u.tcx.lang_items.by_def.get(d), Some(LangItem::Range | LangItem::RangeFrom | LangItem::RangeTo | LangItem::RangeFull)))
}

/// The compact parameter indices in `t` (types and consts).
fn collect_params(u: &Unit, t: TyId, out: &mut Vec<u32>, depth: u32) {
    let tys = &u.tcx.tys;
    if !has_param(u, t) || depth > 64 {
        return;
    }
    let each = |x: TyId, out: &mut Vec<u32>| collect_params(u, x, out, depth + 1);
    match tys.kind(t).clone() {
        TyKind::Param(i) => out.push(i),
        TyKind::Ref(_, e, _) | TyKind::Ptr(_, e) | TyKind::Slice(e) => each(e, out),
        TyKind::Array(e, c) => {
            each(e, out);
            const_params(u, c, out, depth);
        }
        TyKind::Tuple(v) => tys.list(v).iter().for_each(|x| each(*x, out)),
        TyKind::Adt(_, v, _) | TyKind::FnDef(_, v, _) => tys.list(v).iter().for_each(|x| each(*x, out)),
        TyKind::FnPtr(ps, r, _, _) => {
            tys.list(ps).iter().for_each(|x| each(*x, out));
            each(r, out);
        }
        TyKind::Closure(_, _, a) => {
            for x in [a.parent_args, a.closure_kind_ty, a.closure_sig_as_fn_ptr_ty, a.tupled_upvars_ty] {
                each(x, out);
            }
        }
        TyKind::Alias(_, a) => tys.list(a.args).iter().for_each(|x| each(*x, out)),
        TyKind::Dyn(_, v, bs, ..) => {
            tys.list(v).iter().for_each(|x| each(*x, out));
            tys.list(bs).iter().for_each(|b| each(b.1, out));
        }
        TyKind::Const(c) => const_params(u, c, out, depth),
        _ => {}
    }
}

fn const_params(u: &Unit, c: relax_types::consts::Const, out: &mut Vec<u32>, depth: u32) {
    use relax_types::consts::{ConstKind, GenericArg};
    match u.tcx.tys.const_kind(c) {
        ConstKind::Param(p) => out.push(p.index),
        ConstKind::Alias(_, a) => {
            for g in u.tcx.tys.list(a.args).iter() {
                match g {
                    GenericArg::Type(t) => collect_params(u, *t, out, depth + 1),
                    GenericArg::Const(c) => const_params(u, *c, out, depth + 1),
                    GenericArg::Lifetime(_) => {}
                }
            }
        }
        _ => {}
    }
}

/// `<Adt<args> as Drop>::drop`'s own arguments: the impl's parameters as its self type places them.
fn dtor_args(u: &Unit, adt: DefId, dtor: DefId, args: &[TyId]) -> Option<Vec<TyId>> {
    let imp = u.prog.def(dtor).parent;
    let self_ty = u.tcx.impl_self(&u.prog, imp)?;
    let TyKind::Adt(d, sargs, _) = u.tcx.tys.kind(self_ty).clone() else { return None };
    if d != adt {
        return None;
    }
    let n = u.tcx.generic_indices_of(&u.prog, dtor).types_consts.len();
    let mut out: Vec<Option<TyId>> = vec![None; n];
    for (k, &s) in u.tcx.tys.list(sargs).iter().enumerate() {
        let j = match u.tcx.tys.kind(s) {
            TyKind::Param(j) => *j as usize,
            TyKind::Const(c) => match u.tcx.tys.const_kind(*c) {
                relax_types::consts::ConstKind::Param(p) => p.index as usize,
                _ => return None,
            },
            _ => return None,
        };
        let slot = out.get_mut(j)?;
        if slot.is_some() {
            return None;
        }
        *slot = Some(*args.get(k)?);
    }
    out.into_iter().collect()
}

/// `core::mem::SizedTypeProperties::{SIZE, ALIGN, ..}`: constants of the layout alone.
fn sized_type_property(u: &Unit, d: DefId) -> bool {
    let def = u.prog.def(d);
    def.krate == u.core_crate
        && u.prog.name(def.parent) == "SizedTypeProperties"
        && matches!(u.prog.name(d), "SIZE" | "ALIGN" | "ALIGNMENT" | "IS_ZST" | "LAYOUT" | "MAX_SLICE_LEN")
}

// ---------------------------------------------------------------- shapes

/// Exact per-leaf pointer facts (lower/call.rs `pointee_at` through `abi_pointers`, lower/emit.rs
/// `nonnull_at`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct LeafPtrAttr {
    /// 0 none, 1 SharedFrozen, 2 SharedUnfrozen, 3 MutUnpin, 4 MutPinned, 5 BoxUnpinGlobal,
    /// 6 BoxUnpinCustom, 7 BoxPinnedGlobal, 8 BoxPinnedCustom, 9 a pointer of no kind (raw, or
    /// inside a ManuallyDrop).
    pub ptr_kind: u8,
    pub maybe_null: bool,
    pub nonnull: bool,
    /// the pointee's size (0: unsized or none)
    pub deref_size: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ShapeLeaf {
    pub off: u32,
    pub mem: Mem,
    pub cls: Cls,
}

pub const SHAPE_UNINHABITED: u16 = 1 << 0;
pub const SHAPE_IS_FREEZE: u16 = 1 << 1;
pub const SHAPE_IS_UNPIN: u16 = 1 << 2;
pub const SHAPE_IS_COPY: u16 = 1 << 3;
pub const SHAPE_NEEDS_DROP: u16 = 1 << 4;
pub const SHAPE_DROP_MAY_UNWIND: u16 = 1 << 5;
pub const SHAPE_MAY_HOLD_PTR: u16 = 1 << 6;
pub const SHAPE_REPR_C: u16 = 1 << 7;
pub const SHAPE_REPR_PACKED: u16 = 1 << 8;
pub const SHAPE_REPR_SIMD: u16 = 1 << 9;
pub const SHAPE_SCALAR_VOLATILE: u16 = 1 << 10;
pub const SHAPE_PRIMITIVE_SCALAR: u16 = 1 << 11;
pub const SHAPE_ADT_STRUCTURAL: u16 = 1 << 12;
/// `rust_scalars` is Some (a Scalar or ScalarPair repr: which parts get pointer attributes)
pub const SHAPE_RUST_SCALARS: u16 = 1 << 13;
/// ... and a pair
pub const SHAPE_RUST_PAIR: u16 = 1 << 14;
/// `Unit::needs_drop_glue` (the drop glue's own test, beside `needs_drop`'s)
pub const SHAPE_DROP_GLUE: u16 = 1 << 15;

/// The drop a `LayoutWithDrop` parameter's argument runs.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum CanonDropSlot {
    /// none (not `LayoutWithDrop`, or nothing to drop)
    None,
    /// a canonical drop plan
    Plan(DropPlanId),
    /// any other drop glue: its slot
    ExactSlot(u32),
}

/// What a `LayoutNoDrop` / `LayoutWithDrop` body can observe of a sized concrete type.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct CanonicalShape {
    pub size: u32,
    pub align: u32,
    /// 0xFF: passed by pointer (`Layout::leaves` None)
    pub leaves_len: u8,
    pub leaves: [Option<ShapeLeaf>; 4],
    pub niche: Option<crate::layout::Niche>,
    pub ptr_attrs: [LeafPtrAttr; 4],
    pub flags: u16,
    pub canon_drop_slot: CanonDropSlot,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum ShapeArg {
    Phantom,
    Shape(Box<CanonicalShape>),
    Nominal(TyId),
}

/// An instance's pool key: equal keys run the same code.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ShapeKey {
    pub def: DefId,
    pub args: Vec<ShapeArg>,
}

fn unsized_ty(u: &Unit, t: TyId) -> bool {
    u.lay.is_unsized(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t)
}

/// A lowering context with no body of its own: the type queries lowering asks (pointee_at,
/// nonnull_at, rust_scalars, may_hold_pointer) for a concrete type.
fn with_type_lcx<R>(u: &Unit, f: impl FnOnce(&mut Lcx<'_>) -> R) -> Option<R> {
    let def = u.tcx.lang_items.get(LangItem::DropGlue)?;
    let body = Body::empty(def, Vec::new(), u.prog.def(def).file, u.tcx.tys.unit);
    let mut l = Lcx::new(u, &body, String::new(), u32::MAX);
    Some(f(&mut l))
}

/// `ty`'s shape at `usage` (`LayoutNoDrop` or `LayoutWithDrop`), or None: the argument is then
/// compared by identity (an open, erroneous, unsized, over-large or provided type, a coroutine,
/// more than four leaves). A type a live session watches has its shape as it is laid out now.
pub(crate) fn canonical_shape(u: &Unit, ty: TyId, usage: ParamUsage) -> Option<CanonicalShape> {
    let ty = u.tcx.tys.erase_regions(ty);
    if !shape_safe_ty(u, ty) || unsized_ty(u, ty) || u.size_overflows(ty) || u.is_too_big(ty) {
        return None;
    }
    let l = u.layout_of(ty);
    let mut leaves = [None; 4];
    let leaves_len = match &l.leaves {
        None => 0xFF,
        Some(v) if v.len() > 4 => return None,
        Some(v) => {
            for (i, lf) in v.iter().enumerate() {
                leaves[i] = Some(ShapeLeaf { off: lf.off, mem: lf.mem, cls: lf.cls });
            }
            v.len() as u8
        }
    };
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let tys = &u.tcx.tys;
    let mut flags = 0u16;
    let mut set = |on: bool, f: u16| if on { flags |= f };
    set(l.uninhabited, SHAPE_UNINHABITED);
    set(u.tcx.is_freeze(&u.prog, env, ty), SHAPE_IS_FREEZE);
    set(u.is_unpin(ty), SHAPE_IS_UNPIN);
    set(u.is_copy(ty), SHAPE_IS_COPY);
    set(u.tcx.needs_drop(&u.prog, env, ty), SHAPE_NEEDS_DROP);
    let glue = u.needs_drop_glue(ty);
    set(glue, SHAPE_DROP_GLUE);
    set(glue && u.drop_may_unwind(ty), SHAPE_DROP_MAY_UNWIND);
    let kind = tys.kind(ty).clone();
    set(matches!(kind, TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char), SHAPE_PRIMITIVE_SCALAR);
    let pb = u.ptr_bytes();
    set(match kind {
        TyKind::Int(_) | TyKind::Bool | TyKind::Char => true,
        TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::Ref(..) => l.size == pb,
        TyKind::Float(_) => l.size == 4 || l.size == 8,
        _ => false,
    }, SHAPE_SCALAR_VOLATILE);
    if let TyKind::Adt(d, ..) = kind {
        let adt = u.tcx.adts.get(&d)?;
        set(adt.repr_c, SHAPE_REPR_C);
        set(adt.repr_packed != 0, SHAPE_REPR_PACKED);
        set(adt.is_simd(), SHAPE_REPR_SIMD);
        set(u.tcx.adt_destructor(d).is_none() && !adt.is_union() && !adt.is_unsafe_cell(), SHAPE_ADT_STRUCTURAL);
    }
    let leaf_list: Vec<Leaf> = l.leaves.clone().unwrap_or_default();
    let (scalars, attrs, may_hold) = with_type_lcx(u, |lx| {
        let scalars = lx.rust_scalars(ty, 0);
        let mut attrs = [LeafPtrAttr::default(); 4];
        for (i, lf) in leaf_list.iter().enumerate().take(4) {
            if lf.cls != Cls::I || !matches!(lf.mem, Mem::Int(n, _) if n as u32 == pb) {
                continue;
            }
            let mut a = LeafPtrAttr { nonnull: lx.nonnull_at(ty, lf.off, 0), ..Default::default() };
            if scalars.as_ref().is_some_and(|s| s.contains(&lf.off)) {
                if let Some(p) = lx.pointee_at(ty, lf.off, 0) {
                    a.ptr_kind = match p.kind {
                        None => 9,
                        Some(PtrKind::Shared { frozen: true }) => 1,
                        Some(PtrKind::Shared { frozen: false }) => 2,
                        Some(PtrKind::Mut { unpin: true }) => 3,
                        Some(PtrKind::Mut { unpin: false }) => 4,
                        Some(PtrKind::Box { unpin: true, global: true }) => 5,
                        Some(PtrKind::Box { unpin: true, global: false }) => 6,
                        Some(PtrKind::Box { unpin: false, global: true }) => 7,
                        Some(PtrKind::Box { unpin: false, global: false }) => 8,
                    };
                    a.maybe_null = p.maybe_null;
                    a.deref_size = p.size;
                }
            }
            attrs[i] = a;
        }
        (scalars, attrs, lx.may_hold_pointer(ty, 0))
    })?;
    set(may_hold, SHAPE_MAY_HOLD_PTR);
    set(scalars.is_some(), SHAPE_RUST_SCALARS);
    set(scalars.as_ref().is_some_and(|s| s.len() == 2), SHAPE_RUST_PAIR);
    let canon_drop_slot = if usage == ParamUsage::LayoutWithDrop && glue {
        // (a watched type keeps its own glue key: the code that glue runs, its plan's)
        let k = match super::mono_fold::canonicalize_fn_key(u, FnKey::Glue(GLUE_DROP, ty)) {
            FnKey::Glue(GLUE_DROP, t) if t == ty => super::drop_plan::live_glue_key(u, ty).unwrap_or(FnKey::Glue(GLUE_DROP, ty)),
            k => k,
        };
        match k {
            FnKey::Glue(g, _) if is_drop_plan_glue(g) => CanonDropSlot::Plan(drop_plan_id(g)),
            k => CanonDropSlot::ExactSlot(u.fn_id(k)),
        }
    } else {
        CanonDropSlot::None
    };
    Some(CanonicalShape { size: l.size, align: l.align, leaves_len, leaves, niche: l.niche, ptr_attrs: attrs, flags, canon_drop_slot })
}

/// The pool key of instance `def<args>`, or None when every argument stays nominal (or `def`
/// is not shared at all).
pub(crate) fn shape_key_of(u: &Unit, def: DefId, args: &[TyId]) -> Option<ShapeKey> {
    shape_key_with_deps(u, def, args).map(|(k, _)| k)
}

/// Pushes to `out` the crates other than Relax std's that type `ty` names (its definitions, its
/// closures' files), as `shape_safe_walk` walks it: what the type's layout and drop are made
/// from, whose fingerprints (cache.rs `fp_now`: a crate and its dependencies) say whether they
/// are still those of an alias recorded with them.
pub(crate) fn ty_dep_crates(u: &Unit, ty: TyId, out: &mut Vec<u32>) {
    fn walk(u: &Unit, t: TyId, depth: u32, out: &mut Vec<u32>) {
        if depth > 64 {
            return;
        }
        let tys = &u.tcx.tys;
        let mut krate = |k: u32| if k != u.core_crate { out.push(k) };
        match tys.kind(t).clone() {
            TyKind::Tuple(v) => for x in tys.list(v).to_vec() { walk(u, x, depth + 1, out) },
            TyKind::Array(e, _) | TyKind::Slice(e) | TyKind::Ref(_, e, _) | TyKind::Ptr(_, e) => walk(u, e, depth + 1, out),
            TyKind::Adt(d, v, _) | TyKind::FnDef(d, v, _) => {
                krate(u.prog.def(d).krate);
                for x in tys.list(v).to_vec() { walk(u, x, depth + 1, out) }
            }
            TyKind::Foreign(d) => krate(u.prog.def(d).krate),
            TyKind::FnPtr(ps, r, _, _) => {
                for x in tys.list(ps).to_vec() { walk(u, x, depth + 1, out) }
                walk(u, r, depth + 1, out);
            }
            TyKind::Closure(file, _, args) => {
                if let Some(&k) = u.prog.file_crate.get(file as usize) { krate(k); }
                walk(u, args.parent_args, depth + 1, out);
                walk(u, args.tupled_upvars_ty, depth + 1, out);
            }
            TyKind::Dyn(d, v, bs, ..) => {
                krate(u.prog.def(d).krate);
                for x in tys.list(v).to_vec() { walk(u, x, depth + 1, out) }
                for b in tys.list(bs).to_vec() { walk(u, b.1, depth + 1, out) }
            }
            _ => {}
        }
    }
    walk(u, ty, 0, out);
}

/// `shape_key_of`, with the crates other than Relax std's the key was read from beyond the two
/// instances' own code keys (sorted, deduplicated): the callees `def`'s summary read
/// (`MonoParamSummary::dep_crates`), and the crates of an argument whose drop the key names
/// (`LayoutWithDrop`) when it is a type a live session watches (its glue's plan is compared, not
/// its key). An alias made from the key holds while those crates have the fingerprints they had.
pub(crate) fn shape_key_with_deps(u: &Unit, def: DefId, args: &[TyId]) -> Option<(ShapeKey, Vec<u32>)> {
    if !enabled() || args.is_empty() {
        return None;
    }
    let s = param_summary(u, def);
    let mut deps: Vec<u32> = s.dep_crates.to_vec();
    if s.whole_fn_nominal || !s.shareable || s.params.len() != args.len() {
        return None;
    }
    let tys = &u.tcx.tys;
    let mut out = Vec::with_capacity(args.len());
    let mut any = false;
    for (k, &a) in args.iter().enumerate() {
        let a = tys.erase_regions(a);
        let open = tys.flags(a).intersects(TypeFlags::HAS_TY_PARAM | TypeFlags::HAS_TY_INFER | TypeFlags::HAS_NON_REGION_ERROR);
        let arg = match s.params[k] {
            _ if open || matches!(tys.kind(a), TyKind::Const(_)) => ShapeArg::Nominal(a),
            ParamUsage::Phantom if shape_safe_ty(u, a) && !unsized_ty(u, a) => ShapeArg::Phantom,
            level @ (ParamUsage::LayoutNoDrop | ParamUsage::LayoutWithDrop) => match canonical_shape(u, a, level) {
                Some(sh) => {
                    if level == ParamUsage::LayoutWithDrop && sh.flags & SHAPE_DROP_GLUE != 0 && !super::mono_fold::is_fold_safe_ty(u, a) {
                        ty_dep_crates(u, a, &mut deps);
                    }
                    ShapeArg::Shape(Box::new(sh))
                }
                None => ShapeArg::Nominal(a),
            },
            _ => ShapeArg::Nominal(a),
        };
        any |= !matches!(arg, ShapeArg::Nominal(_));
        out.push(arg);
    }
    if !any {
        return None;
    }
    deps.sort_unstable();
    deps.dedup();
    Some((ShapeKey { def, args: out }, deps))
}

// ---------------------------------------------------------------- the pool

/// What one exemplar's code is shared by: an instance's shape key, or (a drop glue that calls its
/// type's destructor alone, W2.2c) the destructor's shape key and whether the drop may unwind.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum PoolKey {
    Inst(ShapeKey),
    DtorGlue(ShapeKey, bool),
    PlanShape(CalleeEquiv),
}

/// The exemplar of each shape key (owner thread).
#[derive(Default)]
pub struct ShapePool {
    /// key -> exemplar slot (`fns[phys].alias_of` is None)
    pub by_shape: crate::fxhash::HashMap<PoolKey, u32>,
    /// exemplar slot -> its key
    pub key_of_phys: crate::fxhash::HashMap<u32, PoolKey>,
    /// Nominal plan for a watched glue. Its layout stays valid across pure body edits,
    /// even when the shape of one of that plan's callees changes.
    pub(crate) watched_plans: crate::fxhash::HashMap<u32, DropPlanId>,
    /// RELAX_SHAPE_VERIFY=1: each exemplar's lowering as it came out of the lowering (before
    /// optimisation and inlining), taken at its first alias
    pub verify_raw_rir: crate::fxhash::HashMap<u32, Arc<Func>>,
    /// Per attached alias: the crates other than Relax std's it was made from beyond the two
    /// slots' code keys (sorted, deduplicated; none: the key alone). Its disk-cache entry and its
    /// startup image record carry them (cache.rs `KIND_ALIAS`), and a watched glue whose plan's
    /// slot is itself an alias takes them on (`spcs_glue_alias`).
    pub(crate) alias_deps: crate::fxhash::HashMap<u32, Box<[u32]>>,
    /// Per exemplar of a drop plan's or a destructor-only glue's shape: the crates its own shape
    /// was read from, which every alias attaching to it takes on with its own.
    pub(crate) phys_deps: crate::fxhash::HashMap<u32, Box<[u32]>>,
}

impl ShapePool {
    /// The exemplar of `key`, or `id` registered as it.
    pub fn exemplar_or_register(&mut self, key: PoolKey, id: u32) -> u32 {
        if let Some(&p) = self.by_shape.get(&key) {
            return p;
        }
        EXEMPLARS.fetch_add(1, Ordering::Relaxed);
        self.key_of_phys.insert(id, key.clone());
        self.by_shape.insert(key, id);
        id
    }

    /// `id` replaces an exemplar that cannot lend its code (its build failed).
    pub fn replace(&mut self, key: PoolKey, old: u32, id: u32) {
        self.key_of_phys.remove(&old);
        self.verify_raw_rir.remove(&old);
        self.phys_deps.remove(&old);
        self.key_of_phys.insert(id, key.clone());
        self.by_shape.insert(key, id);
    }

    /// Exemplar `phys` lends its code to no new alias (a live edit builds it again: its aliases
    /// detach, and the next instance of its key becomes the key's exemplar). Whether it was one.
    pub fn evict_phys(&mut self, phys: u32) -> bool {
        self.verify_raw_rir.remove(&phys);
        self.phys_deps.remove(&phys);
        let Some(k) = self.key_of_phys.remove(&phys) else { return false };
        if self.by_shape.get(&k) == Some(&phys) {
            self.by_shape.remove(&k);
        }
        true
    }
}

// ---------------------------------------------------------------- the verifier

/// How a callee slot compares between two instances' bodies.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum CalleeEquiv {
    /// the instance itself (a recursive call)
    Itself,
    DropPlan(DropPlanId),
    Shape(ShapeKey),
    /// the drop glue of an ADT whose drop is its destructor alone (no field drops), kept as its
    /// own glue slot (drop_plan.rs: no 1-of-1 plan): the destructor's shape, and whether the
    /// drop may unwind
    DtorGlue(ShapeKey, bool),
    /// a drop plan compared by its structure, its keys (a destructor, an unplanned glue) taken
    /// out in order and compared by shape: `Result<RefMut<'_, PodA>, E>`'s plan and
    /// `Result<RefMut<'_, PodB>, E>`'s are two plans that run one code
    PlanShape(Box<DropPlan>, Vec<CalleeEquiv>),
    /// a callee key compared exactly
    Key(FnKey),
    ExactSlot(u32),
}

/// How a key a drop plan calls compares (`CalleeEquiv::PlanShape`).
fn key_equiv(u: &Unit, k: &FnKey, depth: u32) -> CalleeEquiv {
    key_equiv_with_deps(u, k, depth, &mut Vec::new())
}

/// `key_equiv`; `deps` gains the crates
/// the comparison read beyond the key itself (`plan_equiv_with_deps`).
fn key_equiv_with_deps(u: &Unit, k: &FnKey, depth: u32, deps: &mut Vec<u32>) -> CalleeEquiv {
    match k {
        FnKey::Glue(g, _) if is_drop_plan_glue(*g) => plan_equiv_with_deps(u, drop_plan_id(*g), depth, deps),
        FnKey::Glue(GLUE_DROP, ty) => match super::drop_plan::live_glue_key(u, *ty) {
            // (a watched type's glue: the code it runs)
            Some(lk) => {
                ty_dep_crates(u, *ty, deps);
                key_equiv_with_deps(u, &lk, depth + 1, deps)
            }
            None => match dtor_glue_key_with_deps(u, *ty) {
                Some((key, unwinds, d)) => {
                    deps.extend(d);
                    CalleeEquiv::DtorGlue(key, unwinds)
                }
                None => CalleeEquiv::Key(k.clone()),
            },
        },
        FnKey::Inst(d, args) => match shape_key_with_deps(u, *d, args) {
            Some((key, d2)) => {
                let kr = u.prog.def(*d).krate;
                if kr != u.core_crate { deps.push(kr); }
                deps.extend(d2);
                CalleeEquiv::Shape(key)
            }
            None => CalleeEquiv::Key(k.clone()),
        },
        _ => CalleeEquiv::Key(k.clone()),
    }
}

/// Drop plan `id` with its callee keys and nested plans taken out (in order, as their
/// equivalences) and holes left in their place: two plans equal here differ only in callees of
/// equal shape. Past MAX_TYPE_DEPTH nested plans: the plan itself.
pub(crate) fn plan_equiv(u: &Unit, id: DropPlanId, depth: u32) -> CalleeEquiv {
    plan_equiv_with_deps(u, id, depth, &mut Vec::new())
}

/// `plan_equiv`, pushing to `deps` the crates other than Relax std's whose text the comparison
/// read beyond the plan's own structure: the crate of each callee compared by its shape (its
/// body's summary decides the shape) and what that shape read, a destructor-only glue's, and a
/// watched type's whose glue runs its plan's code. Two plans equal here run one code while
/// those crates have the fingerprints they had (cache.rs `KIND_ALIAS`). Not sorted.
pub(crate) fn plan_equiv_with_deps(u: &Unit, id: DropPlanId, depth: u32, deps: &mut Vec<u32>) -> CalleeEquiv {
    if depth > MAX_TYPE_DEPTH {
        return CalleeEquiv::DropPlan(id);
    }
    let hole = FnKey::Glue(GLUE_DROP, u.tcx.tys.unit);
    let mut plan = u.drop_plans.get(id);
    let mut keys = Vec::new();
    let user = |ud: &mut Option<UserDrop>, keys: &mut Vec<CalleeEquiv>, deps: &mut Vec<u32>| {
        if let Some(ud) = ud {
            keys.push(key_equiv_with_deps(u, &ud.key, depth + 1, deps));
            *ud.key = hole.clone();
        }
    };
    let steps = |v: &mut Vec<DropStep>, keys: &mut Vec<CalleeEquiv>, deps: &mut Vec<u32>| {
        for st in v.iter_mut() {
            match &mut st.callee {
                DropCallee::Plan(p) => {
                    keys.push(plan_equiv_with_deps(u, *p, depth + 1, deps));
                    *p = DropPlanId(u32::MAX);
                }
                DropCallee::Key(k) => {
                    keys.push(key_equiv_with_deps(u, k, depth + 1, deps));
                    **k = hole.clone();
                }
            }
        }
    };
    match &mut plan {
        DropPlan::Flat { user_drop, steps: v } => {
            user(user_drop, &mut keys, deps);
            steps(v, &mut keys, deps);
        }
        DropPlan::Enum { user_drop, kind } => {
            user(user_drop, &mut keys, deps);
            match kind {
                EnumDropKind::Direct { variants, .. } => {
                    for (_, v) in variants.iter_mut() {
                        steps(v, &mut keys, deps);
                    }
                }
                EnumDropKind::NicheUntaggedOnly { steps: v, .. } => steps(v, &mut keys, deps),
                EnumDropKind::NicheGeneral { untagged_steps, niche_variants, .. } => {
                    steps(untagged_steps, &mut keys, deps);
                    for (_, v) in niche_variants.iter_mut() {
                        steps(v, &mut keys, deps);
                    }
                }
            }
        }
    }
    CalleeEquiv::PlanShape(Box::new(plan), keys)
}

/// `FnKey::Glue(GLUE_DROP, ty)` of a struct or union whose drop is its destructor alone: the
/// glue calls `<ty as Drop>::drop` and nothing else, so two such glues whose destructors share
/// a shape and agree on unwinding run the same code (`Ref<'_, PodA>` and `Ref<'_, PodB>`).
fn dtor_glue_equiv(u: &Unit, ty: TyId) -> Option<CalleeEquiv> {
    dtor_glue_key(u, ty).map(|(k, unwinds)| CalleeEquiv::DtorGlue(k, unwinds))
}

/// The destructor's shape key, and whether the drop may unwind, of `ty`'s drop glue when that
/// glue is its destructor alone (`dtor_glue_equiv`): two glues with equal answers run one code
/// (for example, `rc::Weak<A>` and `rc::Weak<B>` for two watched types of one shape).
pub(crate) fn dtor_glue_key(u: &Unit, ty: TyId) -> Option<(ShapeKey, bool)> {
    dtor_glue_key_with_deps(u, ty).map(|(k, unwinds, _)| (k, unwinds))
}

/// `dtor_glue_key`, with the crates other than Relax std's it read beyond the glue's own key
/// (sorted, deduplicated): the destructor's crate and what its shape read
/// (`shape_key_with_deps`), and the crates `ty` names (its fields' drops decide the unwinding).
pub(crate) fn dtor_glue_key_with_deps(u: &Unit, ty: TyId) -> Option<(ShapeKey, bool, Vec<u32>)> {
    let ty = u.tcx.tys.erase_regions(ty);
    if !shape_safe_ty(u, ty) || unsized_ty(u, ty) {
        return None;
    }
    let TyKind::Adt(d, args, _) = u.tcx.tys.kind(ty).clone() else { return None };
    let adt = u.tcx.adts.get(&d)?;
    if adt.is_enum || adt.is_box() || adt.is_manually_drop() || adt.variants.len() != 1 {
        return None;
    }
    let dtor = u.tcx.adt_destructor(d)?;
    if !adt.is_union {
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        let fields = adt.variants[0].fields.len();
        if (0..fields).any(|fi| u.needs_drop_glue(u.tcx.field_ty(&u.prog, env, d, 0, fi as u32, u.tcx.tys.list(args)))) {
            return None;
        }
    }
    let args_v = u.tcx.tys.list(args).to_vec();
    let dargs = dtor_args(u, d, dtor.did, &args_v)?;
    let (key, mut deps) = shape_key_with_deps(u, dtor.did, &dargs)?;
    let kr = u.prog.def(dtor.did).krate;
    if kr != u.core_crate { deps.push(kr); }
    ty_dep_crates(u, ty, &mut deps);
    deps.sort_unstable();
    deps.dedup();
    Some((key, u.drop_may_unwind(ty), deps))
}

pub(crate) fn callee_equiv(u: &Unit, me: u32, s: u32) -> CalleeEquiv {
    if s == me {
        return CalleeEquiv::Itself;
    }
    if (s as usize) >= u.fns.len() {
        return CalleeEquiv::ExactSlot(s);
    }
    let exact = || CalleeEquiv::Key(u.fns[u.resolve_alias(s) as usize].key().clone());
    match u.fns[s as usize].key() {
        FnKey::Glue(g, _) if is_drop_plan_glue(*g) => plan_equiv(u, drop_plan_id(*g), 0),
        FnKey::Glue(GLUE_DROP, ty) => match super::drop_plan::live_glue_key(u, *ty) {
            // (a watched type's glue runs its plan's code, aliased or not yet)
            Some(lk) => key_equiv(u, &lk, 0),
            None => dtor_glue_equiv(u, *ty).unwrap_or_else(exact),
        },
        FnKey::Inst(d, args) => match shape_key_of(u, *d, args) {
            Some(k) => CalleeEquiv::Shape(k),
            None => exact(),
        },
        _ => exact(),
    }
}

/// `raw_p` (exemplar `phys`'s lowering) and `raw_l` (instance `logical`'s) are the same body up to
/// callees of equal shape: Err names where they first differ.
pub(crate) fn verify_shape_rir_eq(u: &Unit, phys: u32, raw_p: &Func, logical: u32, raw_l: &Func) -> Result<(), String> {
    VERIFIED.fetch_add(1, Ordering::Relaxed);
    let classes = std::cell::RefCell::new(crate::fxhash::HashMap::<CalleeEquiv, u32>::default());
    let class_of = |me: u32, s: u32| -> u32 {
        let k = callee_equiv(u, me, s);
        let mut c = classes.borrow_mut();
        let n = c.len() as u32;
        *c.entry(k).or_insert(n)
    };
    let mut ma = |s: u32| class_of(phys, s);
    let mut mb = |s: u32| class_of(logical, s);
    let mut same_data = |a: Sym, b: Sym| same_const_data(u, a, b);
    if raw_p.same_body_mapped_syms(&mut ma, raw_l, &mut mb, &mut same_data) {
        return Ok(());
    }
    MISMATCHES.fetch_add(1, Ordering::Relaxed);
    Err(format!("{} vs {}: {}", u.fns[phys as usize].name(), u.fns[logical as usize].name(), first_difference(u, phys, raw_p, logical, raw_l)))
}

/// Two address symbols name equal constants: immutable data objects of one size and alignment
/// and equal bytes, at one offset (a promoted constant is one object per body that promotes it:
/// jit/link.rs `BodyConst::Promoted` is keyed by the body's slot).
fn same_const_data(u: &Unit, a: Sym, b: Sym) -> bool {
    let obj = |s: Sym| match u.syms.kind_ref(s.id) {
        Some(crate::syms::SymKind::Data(i)) => u.syms.obj_info(*i),
        _ => None,
    };
    let (Some((sa, la, aa, ma)), Some((sb, lb, ab, mb))) = (obj(a), obj(b)) else { return false };
    if a.off != b.off || ma || mb || la != lb || aa != ab {
        return false;
    }
    // SAFETY: both are registered, immutable data objects of `la` bytes
    unsafe { std::slice::from_raw_parts(sa as *const u8, la as usize) == std::slice::from_raw_parts(sb as *const u8, lb as usize) }
}

/// Where two bodies first differ, for the verifier's report.
fn first_difference(u: &Unit, phys: u32, a: &Func, logical: u32, b: &Func) -> String {
    let callee = |me: u32, c: &Callee| match c {
        Callee::Fn(s) | Callee::CFn(s, _) => format!("{:?}", callee_equiv(u, me, *s)),
        c => format!("{c:?}"),
    };
    let show = |me: u32, i: &Inst| match i {
        Inst::Call(c, args, rets) => format!("Call({}, {args:?}, {rets:?})", callee(me, c)),
        Inst::FnAddr(v, s) => format!("FnAddr({v:?}, {:?})", callee_equiv(u, me, *s)),
        i => format!("{i:?}"),
    };
    if a.blocks.len() != b.blocks.len() {
        return format!("{} blocks vs {}", a.blocks.len(), b.blocks.len());
    }
    for (bi, (x, y)) in a.blocks.iter().zip(&b.blocks).enumerate() {
        if x.insts.len() != y.insts.len() {
            return format!("block {bi}: {} instructions vs {}", x.insts.len(), y.insts.len());
        }
        for (ii, (p, q)) in x.insts.iter().zip(&y.insts).enumerate() {
            let (sp, sq) = (show(phys, p), show(logical, q));
            if sp != sq {
                return format!("block {bi} inst {ii}: {sp} vs {sq}");
            }
        }
        if format!("{:?}", x.term) != format!("{:?}", y.term) {
            return format!("block {bi} terminator: {:?} vs {:?}", x.term, y.term);
        }
    }
    macro_rules! field {
        ($($f:ident),*) => {$(
            if format!("{:?}", a.$f) != format!("{:?}", b.$f) {
                return format!("{}: {:?} vs {:?}", stringify!($f), a.$f, b.$f);
            }
        )*};
    }
    if a.slots.len() != b.slots.len() {
        return format!("{} frame slots vs {}", a.slots.len(), b.slots.len());
    }
    field!(vregs, params, rets, noalias, withheld_noalias, deref, nonnull, param_ints, owned, sret, cabi, ranged, notes, dbg);
    "a callee, fact or summary list (sret_callees, nocapture, nounwind_inputs, call_summaries, pending, guard_calls, inl_slots)".to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::program::Prim;
    use crate::tcx::Tcx;
    use std::sync::Arc;

    const SRC: &str = r#"
use std::cell::Cell;
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
pub static DROPS: AtomicUsize = AtomicUsize::new(0);
#[derive(Clone, Copy)] pub struct PodA { pub a: u64, pub b: u64 }
#[derive(Clone, Copy)] pub struct PodB { pub a: u64, pub b: u64 }
pub struct DropA { pub a: u64 }
pub struct DropB { pub a: u64 }
impl Drop for DropA { fn drop(&mut self) { DROPS.fetch_add(self.a as usize, Ordering::SeqCst); } }
impl Drop for DropB { fn drop(&mut self) { DROPS.fetch_add(self.a as usize, Ordering::SeqCst); } }
pub struct WidgetA(pub NonZeroU64);
pub struct WidgetB(pub NonZeroU64);
pub struct BigStruct64 { pub a: [u64; 8] }
pub struct PinMe { pub a: u64, pub _p: std::marker::PhantomPinned }
#[repr(C)] pub struct R<'a>(pub &'a u64);
pub struct StructWithDropA { pub s: String, pub n: u64 }
pub struct StructWithDropB { pub s: String, pub n: u64 }
pub struct StructWithDropC { pub s: Vec<u64>, pub n: u64 }
pub struct Ph<T>(pub u64, pub PhantomData<T>);
pub fn phantom<T>(x: Ph<T>) -> u64 { x.0 }
pub fn unused<T>() -> u64 { 7 }
pub fn layout_only<T>(x: &T) -> usize { let _ = x; std::mem::size_of::<T>() }
pub fn drops<T>(x: T) { drop(x) }
pub fn named<T>() -> &'static str { std::any::type_name::<T>() }
pub fn traited<T: Clone>(x: &T) -> T { x.clone() }
pub fn projected<T: Iterator>(mut x: T) -> Option<T::Item> { x.next() }
pub fn to_dyn<T: std::fmt::Debug + 'static>(x: &T) -> &dyn std::fmt::Debug { x }
pub fn reified<T>() -> fn() -> u64 { unused::<T> }
pub fn with_closure<T: Copy>(x: T) -> T { let f = |y: T| y; f(x) }
pub fn formatted<T: std::fmt::Debug>(x: &T) -> String { format!("{:?}", x) }
pub fn const_param<const N: usize>() -> usize { N }
pub fn inner<T>() -> &'static str { std::any::type_name::<T>() }
pub fn outer<T>() -> &'static str { inner::<T>() }
pub fn via<T>(x: &T) -> usize { layout_only::<T>(x) }
pub fn rec<T>(x: &T, n: u32) -> usize { if n == 0 { std::mem::size_of::<T>() } else { rec::<T>(x, n - 1) } }
pub fn poly<T>(x: T, n: u32) -> u32 { if n == 0 { let _ = x; 0 } else { poly::<Option<T>>(Some(x), n - 1) } }
pub fn range_plain<T>(s: &[T], a: usize, b: usize) -> (&[T], &[T], &[T], &[T]) { (&s[a..b], &s[a..], &s[..b], &s[..]) }
pub fn range_array<T>(s: &[T; 4]) -> &[T] { &s[1..3] }
pub fn range_incl<T>(s: &[T], a: usize, b: usize) -> &[T] { &s[a..=b] }
pub fn range_to_incl<T>(s: &[T], b: usize) -> &[T] { &s[..=b] }
pub fn with_asm<T>(x: &T) -> usize { let _ = x; unsafe { std::arch::asm!("nop"); } std::mem::size_of::<T>() }
pub fn guards(out: &mut [usize; 8]) {
    let (ca, cb) = (std::cell::RefCell::new(PodA { a: 1, b: 2 }), std::cell::RefCell::new(PodB { a: 3, b: 4 }));
    let (ca2, cb2) = (std::cell::RefCell::new(PodA { a: 5, b: 6 }), std::cell::RefCell::new(PodB { a: 7, b: 8 }));
    out[0] = (ca.replace(PodA { a: 9, b: 9 }).a + cb.replace(PodB { a: 9, b: 9 }).a) as usize;
    ca.swap(&ca2);
    cb.swap(&cb2);
    out[1] = (ca.borrow().a + cb.borrow().a) as usize;
    DROPS.store(0, Ordering::SeqCst);
    {
        let (da, db) = (std::cell::RefCell::new(DropA { a: 1 }), std::cell::RefCell::new(DropB { a: 10 }));
        let old_a = da.replace(DropA { a: 100 });
        let old_b = db.replace(DropB { a: 1000 });
        out[2] = (old_a.a + old_b.a) as usize;
    }
    out[3] = DROPS.load(Ordering::SeqCst);
    let mut va: Vec<PodA> = (0..4u64).map(|i| PodA { a: i, b: 0 }).collect();
    let mut vb: Vec<PodB> = (0..4u64).map(|i| PodB { a: i, b: 0 }).collect();
    va.insert(1, PodA { a: 50, b: 0 });
    vb.insert(1, PodB { a: 60, b: 0 });
    out[4] = (va.remove(2).a + vb.remove(2).a + va.swap_remove(0).a + vb.swap_remove(0).a) as usize;
    out[5] = va.len() * 100 + vb.len();
}
pub fn go(out: &mut [usize; 8]) {
    let mut va: Vec<PodA> = Vec::new();
    let mut vb: Vec<PodB> = Vec::new();
    for i in 0..5u64 { va.push(PodA { a: i, b: 1 }); vb.push(PodB { a: i, b: 2 }); }
    out[0] = va.len() * 100 + vb.len();
    out[1] = (va[4].a + vb[3].a) as usize;
    DROPS.store(0, Ordering::SeqCst);
    {
        let mut da: Vec<DropA> = Vec::new();
        let mut db: Vec<DropB> = Vec::new();
        for i in 0..4u64 { da.push(DropA { a: 1 }); db.push(DropB { a: 10 + i }); }
        out[2] = da.len() * 100 + db.len();
    }
    out[3] = DROPS.load(Ordering::SeqCst);
    out[4] = named::<PodA>().len() * 1000 + named::<PodB>().len();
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
            let dir = std::env::temp_dir().join(format!("relax-shape-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("lib.rs");
            std::fs::write(&path, SRC).unwrap();
            let session = crate::Session::default();
            let (prog, core, krate) = crate::load_with_std(&Arc::new(session), path.to_str().unwrap(), "shape", false).unwrap();
            std::fs::remove_file(path).unwrap();
            std::fs::remove_dir(dir).unwrap();
            let mut tcx = Tcx::new();
            tcx.collect(&prog);
            Fixture { u: Unit::new(prog, tcx, core), krate }
        }

        fn def_in(&self, krate: u32, name: &str) -> DefId {
            let u = &self.u;
            (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name).unwrap_or_else(|| panic!("no {name}"))
        }

        fn def(&self, name: &str) -> DefId {
            self.def_in(self.krate, name)
        }

        pub(crate) fn ty(&self, name: &str) -> TyId {
            let tys = &self.u.tcx.tys;
            tys.intern(TyKind::Adt(self.def(name), tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY))
        }

        fn adt(&self, d: DefId, args: &[TyId]) -> TyId {
            let tys = &self.u.tcx.tys;
            tys.intern(TyKind::Adt(d, tys.mk_list(args), crate::types::RegionArgsId::EMPTY))
        }

        /// The scan rules on fixture fn `name`'s body alone (`param_summary` keeps the summary)
        fn usage(&self, name: &str) -> Vec<ParamUsage> {
            let d = self.def(name);
            let u = &*self.u;
            crate::owner::call(crate::owner::Class::Program, || {
                let n = u.tcx.generic_indices_of(&u.prog, d).types_consts.len();
                let body = u.tcx.typeck(&u.prog, d);
                let mut stack = SummaryStack { defs: vec![d], cuts: 0 };
                let mut sc = Scan { u, def: d, usage: vec![ParamUsage::Phantom; n], whole: false, cacheable: true, dep_crates: Vec::new(), stack: &mut stack, scanned: Default::default(), dropped: Default::default(), adt_proj: Default::default() };
                sc.body(&body);
                if sc.whole { vec![ParamUsage::Nominal; n] } else { sc.usage.clone() }
            })
        }

        fn shape(&self, t: TyId, usage: ParamUsage) -> Option<CanonicalShape> {
            crate::owner::call(crate::owner::Class::Program, || canonical_shape(&self.u, t, usage))
        }

        /// `Vec::<T>::<name>`'s definition (an inherent method of Vec)
        fn vec_method(&self, name: &str) -> DefId {
            self.inherent(&["vec", "Vec"], name)
        }

        /// The inherent method `name` of std type `path`.
        fn inherent(&self, path: &[&str], name: &str) -> DefId {
            let u = &self.u;
            let ty = u.core_path(path).unwrap();
            (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| {
                let def = u.prog.def(d);
                def.krate == u.core_crate && def.kind == DefKind::AssocFn && u.prog.name(d) == name && u.tcx.impl_trait(&u.prog, def.parent).is_none()
                    && u.tcx.impl_self(&u.prog, def.parent).is_some_and(|s| matches!(u.tcx.tys.kind(s), TyKind::Adt(ad, ..) if *ad == ty))
            }).unwrap_or_else(|| panic!("no {path:?}::{name}"))
        }

        /// What a scan makes of a drop of std ADT `path` at a bare parameter (its destructor and
        /// its fields alone: no layout scan of the type beside it).
        fn drop_usage(&self, path: &[&str]) -> ParamUsage {
            let u = &*self.u;
            let d = self.def("unused");
            let tys = &u.tcx.tys;
            let t = self.adt(u.core_path(path).unwrap_or_else(|| panic!("no {path:?}")), &[tys.intern(TyKind::Param(0))]);
            crate::owner::call(crate::owner::Class::Program, || {
                let mut stack = SummaryStack { defs: vec![d], cuts: 0 };
                let mut sc = Scan { u, def: d, usage: vec![ParamUsage::Phantom], whole: false, cacheable: true, dep_crates: Vec::new(), stack: &mut stack, scanned: Default::default(), dropped: Default::default(), adt_proj: Default::default() };
                sc.drop_of(t, 0);
                if sc.whole { ParamUsage::Nominal } else { sc.usage[0] }
            })
        }

        fn global(&self) -> TyId {
            self.adt(self.u.tcx.lang_items.get(LangItem::GlobalAlloc).unwrap(), &[])
        }
    }

    #[test]
    fn param_summary_lattice_classification() {
        isolated_test!(param_summary_lattice_classification);
        let x = Fixture::new("lattice");
        use ParamUsage::*;
        assert_eq!(x.usage("phantom"), vec![Phantom], "PhantomData<T> reads nothing of T");
        assert_eq!(x.usage("unused"), vec![Phantom], "an unused parameter is phantom");
        assert_eq!(x.usage("layout_only"), vec![LayoutNoDrop], "size_of::<T> and &T read T's layout");
        assert_eq!(x.usage("drops"), vec![LayoutWithDrop], "an owned T is dropped");
        for (f, why) in [("named", "type_name"), ("traited", "a trait method"), ("projected", "an associated type projection"),
                         ("to_dyn", "a ToDyn coercion"), ("reified", "a reified fn pointer"), ("with_closure", "a closure"),
                         ("formatted", "formatting")] {
            assert!(x.usage(f).iter().all(|&p| p == Nominal), "{f}: {why} makes the parameter nominal");
        }
        let push = x.vec_method("push");
        let len = x.vec_method("len");
        let s = crate::owner::call(crate::owner::Class::Program, || param_summary(&x.u, push));
        assert!(s.shareable && !s.whole_fn_nominal, "Vec::push is shareable: {s:?}");
        assert!(s.params[0] >= LayoutNoDrop && s.params[0] < Nominal, "Vec::push reads T's layout (and may drop it): {s:?}");
        let s = crate::owner::call(crate::owner::Class::Program, || param_summary(&x.u, len));
        assert!(s.params[0] <= LayoutNoDrop, "Vec::len reads at most T's layout: {s:?}");
        // a second ask is the kept summary
        assert!(Arc::ptr_eq(&param_summary(&x.u, push), &param_summary(&x.u, push)), "a summary is made once");
        std::mem::forget(x.u);
    }

    #[test]
    fn param_summary_interprocedural_propagation_and_cycles() {
        isolated_test!(param_summary_interprocedural_propagation_and_cycles);
        let x = Fixture::new("cycles");
        // any crate's generic fns but a provided crate's are shared (W2.2c): a user fn's summary
        // reads its body, and goes to the disk cache only when it read no callee outside std
        use ParamUsage::*;
        let summary = |f: &str| { let d = x.def(f); crate::owner::call(crate::owner::Class::Program, || param_summary(&x.u, d)) };
        for (f, want) in [("rec", LayoutNoDrop), ("phantom", Phantom), ("unused", Phantom)] {
            let s = summary(f);
            assert!(!s.whole_fn_nominal && s.shareable && s.params[..] == [want], "{f}: a user fn is shared by its body ({want:?}): {s:?}");
            assert!(s.cacheable_alias, "{f}: read no callee outside std: its aliases are stored: {s:?}");
        }
        let s = summary("via");
        assert!(s.shareable && s.params[..] == [LayoutNoDrop], "via<T> -> layout_only<T> reads T's layout: {s:?}");
        assert!(!s.cacheable_alias, "via read the summary of layout_only, a callee outside std: its aliases are the run's: {s:?}");
        assert_eq!(summary("outer").params[..], [Nominal], "outer<T> -> inner<T> names T (type_name)");
        // std's: a summary follows its callees (Vec::push -> grow_one -> reserve ..) without
        // looping on recursion, and takes their usage in
        let push = x.vec_method("push");
        let grow = x.vec_method("grow_one");
        let (sp, sg) = crate::owner::call(crate::owner::Class::Program, || (param_summary(&x.u, push), param_summary(&x.u, grow)));
        assert!(sp.params[0] >= sg.params[0], "push's T is at least what grow_one makes of it: {sp:?} {sg:?}");
        assert!(sp.cacheable_alias, "std's summaries read std alone: {sp:?}");
        std::mem::forget(x.u);
        // the scan rules themselves, on the fixture's definitions: recursion through itself with
        // its own parameters adds nothing; a polymorphic recursion or a callee naming T is nominal
        let x = Fixture::new("cycles-scan");
        assert_eq!(x.usage("rec"), vec![ParamUsage::LayoutNoDrop], "rec<T> -> rec<T> stays at its layout");
        assert_eq!(x.usage("poly"), vec![ParamUsage::Nominal], "poly<T> -> poly<Option<T>> is nominal");
        assert_eq!(x.usage("outer"), vec![ParamUsage::Nominal], "a callee naming T (inner: type_name) makes its arguments nominal");
        std::mem::forget(x.u);
    }

    #[test]
    fn canonical_shape_abi_and_niche_separation() {
        isolated_test!(canonical_shape_abi_and_niche_separation);
        let x = Fixture::new("shapes");
        let tys = &x.u.tcx.tys;
        let nd = ParamUsage::LayoutNoDrop;
        let wd = ParamUsage::LayoutWithDrop;
        let sh = |t: TyId, k: ParamUsage| x.shape(t, k).unwrap_or_else(|| panic!("no shape for {}", crate::syms::stable_ty(&x.u, t)));
        assert_eq!(sh(x.ty("WidgetA"), nd), sh(x.ty("WidgetB"), nd), "two NonZeroU64 newtypes have one shape");
        let nz = x.adt(x.u.core_path(&["num", "nonzero", "NonZero"]).or_else(|| x.u.core_path(&["num", "NonZero"])).expect("NonZero"), &[tys.u64_]);
        assert_ne!(sh(tys.u64_, nd), sh(nz, nd), "u64 and NonZeroU64: the niche differs");
        assert_ne!(sh(tys.u64_, nd), sh(tys.prim(Prim::F64), nd), "u64 and f64: the leaf class differs");
        assert_ne!(sh(tys.u64_, nd), sh(tys.prim(Prim::I64), nd), "u64 and i64: the leaf's signedness differs");
        let r = |t: TyId| tys.intern(TyKind::Ref(false, t, crate::types::RegionId::ERASED));
        let m = |t: TyId| tys.intern(TyKind::Ref(true, t, crate::types::RegionId::ERASED));
        let cell = x.adt(x.u.core_path(&["cell", "Cell"]).unwrap(), &[tys.u64_]);
        let nonnull = x.adt(x.u.core_path(&["ptr", "NonNull"]).unwrap(), &[tys.u64_]);
        let ptrs = [("&u64", r(tys.u64_)), ("&Cell<u64>", r(cell)), ("&BigStruct64", r(x.ty("BigStruct64"))), ("NonNull<u64>", nonnull), ("&mut PinMe", m(x.ty("PinMe"))), ("R", x.adt(x.def("R"), &[]))];
        for (i, (na, a)) in ptrs.iter().enumerate() {
            for (nb, b) in &ptrs[i + 1..] {
                assert_ne!(sh(*a, nd), sh(*b, nd), "{na} and {nb}: pointer facts or flags differ");
            }
        }
        let (a, b, c) = (x.ty("StructWithDropA"), x.ty("StructWithDropB"), x.ty("StructWithDropC"));
        assert_eq!(sh(a, wd), sh(b, wd), "two structs that drop alike share their drop plan");
        assert!(matches!(sh(a, wd).canon_drop_slot, CanonDropSlot::Plan(_) | CanonDropSlot::ExactSlot(_)), "a drop is named");
        assert_ne!(sh(a, wd), sh(c, wd), "another drop plan, another shape");
        assert_eq!(sh(a, nd).canon_drop_slot, CanonDropSlot::None, "below LayoutWithDrop the drop is not part of the shape");
        // unsized or open types have none
        assert!(x.shape(tys.str_, nd).is_none(), "str is unsized");
        assert!(x.shape(tys.intern(TyKind::Param(0)), nd).is_none(), "a parameter is open");
        std::mem::forget(x.u);
    }

    /// Vec<T>::push's slot for `t`.
    pub(crate) fn push_slot(x: &Fixture, t: TyId) -> u32 {
        let push = x.vec_method("push");
        crate::owner::call(crate::owner::Class::Program, || x.u.fn_id(FnKey::Inst(push, vec![t, x.global()])))
    }

    pub(crate) fn run_go(x: &mut Fixture) -> [usize; 8] {
        run_fn(x, "go")
    }

    /// Runs fixture fn `name(out: &mut [usize; 8])`.
    fn run_fn(x: &mut Fixture, name: &str) -> [usize; 8] {
        let go = x.def(name);
        let entry = crate::owner::call(crate::owner::Class::Program, || { let f = x.u.fn_id(FnKey::Inst(go, vec![])); x.u.entry(f) });
        let up = &mut *x.u as *mut Unit;
        let mut out = [usize::MAX; 8];
        unsafe { crate::jit::call_jit(up, entry, &mut out as *mut [usize; 8] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        out
    }

    #[test]
    fn shape_pool_sharing_and_verify_oracle() {
        isolated_test!(shape_pool_sharing_and_verify_oracle);
        std::env::set_var("RELAX_SHAPE_VERIFY", "1");
        let mut x = Fixture::new("pool");
        let out = run_go(&mut x);
        assert_eq!(out[0], 505, "both POD Vecs hold five elements");
        assert_eq!(out[1], 4 + 3, "the values pushed are read back");
        assert_eq!(out[2], 404, "both droppable Vecs hold four elements");
        assert_eq!(out[3], 4 + (10 + 11 + 12 + 13), "every element dropped once, by its own type's drop");
        assert_eq!(out[4], "shape::PodA".len() * 1000 + "shape::PodB".len(), "type_name stays per type");
        let (pa, pb) = (push_slot(&x, x.ty("PodA")), push_slot(&x, x.ty("PodB")));
        let u = &x.u;
        let (a, b) = (&u.fns[pa as usize], &u.fns[pb as usize]);
        assert!(a.is_compiled() && b.is_compiled(), "both pushes ran");
        assert!(a.alias_of() == Some(pb) || b.alias_of() == Some(pa), "Vec<PodA>::push and Vec<PodB>::push share one exemplar's code: {:?} {:?}", a.alias_of(), b.alias_of());
        let phys = u.resolve_alias(pa);
        assert_eq!(phys, u.resolve_alias(pb), "one exemplar");
        assert!(u.fns[phys as usize].alias_of().is_none(), "an exemplar is no alias (one hop)");
        let logical = if phys == pa { pb } else { pa };
        assert!(u.aliased_by.get(&phys).is_some_and(|v| v.contains(&logical)), "the reverse index names the alias");
        assert_eq!(u.fns[logical as usize].code_len, 0, "an alias owns no code");
        assert_ne!(u.slots.thunk(pa), u.slots.thunk(pb), "each instance keeps its own fn pointer");
        let (aliased, _, verified, mismatches) = stats();
        assert!(aliased >= 1 && verified >= 1, "aliases were made and verified: {:?}", stats());
        assert_eq!(mismatches, 0, "the verifier found no difference");
        std::mem::forget(x.u);
    }

    #[test]
    fn shape_verify_catches_injected_unsound_alias() {
        isolated_test!(shape_verify_catches_injected_unsound_alias);
        let x = Fixture::new("inject");
        let u = &x.u;
        let named = x.def("named");
        let (a, b) = crate::owner::call(crate::owner::Class::Program, || {
            (u.fn_id(FnKey::Inst(named, vec![x.ty("PodA")])), u.fn_id(FnKey::Inst(named, vec![x.ty("PodB")])))
        });
        let up = &*x.u as *const Unit as *mut Unit;
        let (fa, fb) = crate::owner::call(crate::owner::Class::Program, || unsafe {
            (crate::jit::source_rir(up, a).unwrap(), crate::jit::source_rir(up, b).unwrap())
        });
        let r = verify_shape_rir_eq(u, a, &fa, b, &fb);
        assert!(r.is_err(), "type_name::<PodA> and type_name::<PodB> differ: an alias of them is refused");
        assert!(verify_shape_rir_eq(u, a, &fa, a, &fa).is_ok(), "a body equals itself");
        std::mem::forget(x.u);
    }

    #[test]
    fn shape_alias_tier_up_and_warm_cache_verify() {
        isolated_test!(shape_alias_tier_up_and_warm_cache_verify);
        let mut x = Fixture::new("tier");
        let dir = std::env::temp_dir().join(format!("relax-shape-cache-{}", std::process::id()));
        std::env::set_var("RELAX_CACHE_DIR", &dir);
        let up = &mut *x.u as *mut Unit;
        crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::test_open_cache(up) });
        run_go(&mut x);
        let (pa, pb) = (push_slot(&x, x.ty("PodA")), push_slot(&x, x.ty("PodB")));
        let phys = x.u.resolve_alias(pa);
        let logical = if phys == pa { pb } else { pa };
        assert_eq!(x.u.fns[logical as usize].alias_of(), Some(phys), "one push runs the other's code");
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            assert!(crate::jit::test_write_cache(up) > 0, "the cold run must write code");
            let mut verify = crate::cache::Cache::open(&x.u, crate::cache::Mode::Verify).unwrap();
            assert_eq!(verify.lookup_alias(&x.u, logical), Some(phys), "reopen the stored alias");
            assert!(verify.lookup(&mut x.u, phys).is_some(), "the exemplar must have a disk entry");
            let (fresh, _, relocs) = crate::jit::compile_fn(up, phys).unwrap();
            assert_eq!(verify.verify_entry(&x.u, phys, &fresh, &relocs), Some(true), "fresh exemplar code and relocations match the disk entry");
        });
        std::fs::remove_dir_all(&dir).unwrap();
        let word = |u: &Unit, id: u32| crate::jit::slot_word(u, id);
        // its exemplar's code, or while the exemplar's word is something else (its count stub) the
        // exemplar's thunk: never a copy of a count stub (Unit::alias_word)
        let follows = if word(&x.u, phys) == x.u.fns[phys as usize].code { word(&x.u, phys) } else { x.u.slots.thunk(phys) };
        assert_eq!(word(&x.u, logical), follows, "the alias's slot word follows the exemplar's");
        // the exemplar's code is replaced (as an O3 install does): the alias follows it
        let replacement = crate::owner::call(crate::owner::Class::Program, || {
            let u = &mut *x.u;
            let code = u.fns[phys as usize].code;
            u.propagate_aliases(phys, code);
            code
        });
        assert_eq!(word(&x.u, logical), replacement, "propagate_aliases moves the alias with its exemplar");
        // detaching gives the alias its own lazy stub back
        crate::owner::call(crate::owner::Class::Program, || {
            let u = &mut *x.u;
            assert_eq!(u.detach_alias(logical), Some(phys), "detached from its exemplar");
            assert!(u.fns[logical as usize].alias_of().is_none() && !u.aliased_by.get(&phys).is_some_and(|v| v.contains(&logical)), "both indexes forget it");
            assert_eq!(word(u, logical), u.slots.stub(logical), "a detached slot compiles again at its next call");
        });
        let out = run_go(&mut x);
        assert_eq!(out[0], 505, "the detached push compiles again and runs");
        std::mem::forget(x.u);
    }

    /// A range index of an array or slice is lowered inline from the layout only for a plain range
    /// (`a..b`, `a..`, `..b`, `..`); an inclusive one goes through the std `Index` impl
    /// (lower/places.rs `via_std`), a trait call that names T: shared on layout alone, `[PodA]`'s
    /// and `[PodB]`'s instances would call two unshared `<[T] as Index<RangeInclusive>>::index`
    /// slots (RELAX_SHAPE_VERIFY panicked).
    #[test]
    fn param_summary_std_index_range_inclusive_is_nominal() {
        isolated_test!(param_summary_std_index_range_inclusive_is_nominal);
        let x = Fixture::new("std-index");
        use ParamUsage::*;
        // (below Nominal: the `[T]` place an index expression has counts as a value that drops)
        assert!(x.usage("range_plain")[0] < Nominal, "s[a..b], s[a..], s[..b], s[..] read T's layout only: {:?}", x.usage("range_plain"));
        assert!(x.usage("range_array")[0] < Nominal, "an array's plain range reads T's layout only: {:?}", x.usage("range_array"));
        assert_eq!(x.usage("range_incl"), vec![Nominal], "s[a..=b] calls the std Index impl: T is nominal");
        assert_eq!(x.usage("range_to_incl"), vec![Nominal], "s[..=b] calls the std Index impl: T is nominal");
        std::mem::forget(x.u);
    }

    /// The drop of a std ADT with a destructor reads every argument's layout, so whether it may
    /// unwind (Unit::drop_may_unwind follows the arguments) is in the key: `S<PodA>` (a plain call)
    /// and `S<DropA>` (an invoke with a cleanup pad) never share. And a guard's drop glue kept as its
    /// own slot (`Ref`, `RefMut`: the destructor alone, no 1-of-1 plan) compares by its
    /// destructor's shape: `RefCell<PodA>::replace` and `RefCell<PodB>::replace` call two glue
    /// slots that run one code, which RELAX_SHAPE_VERIFY took for a difference.
    #[test]
    fn shape_ref_guard_and_phantom_drop_may_unwind() {
        isolated_test!(shape_ref_guard_and_phantom_drop_may_unwind);
        std::env::set_var("RELAX_SHAPE_VERIFY", "1");
        let mut x = Fixture::new("guards");
        for path in [&["cell", "Ref"][..], &["cell", "RefMut"], &["rc", "Weak"], &["vec", "Vec"]] {
            assert!(x.drop_usage(path) >= ParamUsage::LayoutNoDrop, "{path:?}: a drop of it reads T's layout (its unwinding follows T)");
        }
        let nd = ParamUsage::LayoutNoDrop;
        let flags = |t: TyId| x.shape(t, nd).unwrap().flags;
        assert_eq!(flags(x.ty("PodA")) & SHAPE_DROP_MAY_UNWIND, 0, "PodA's drop cannot unwind");
        assert_ne!(flags(x.ty("DropA")) & SHAPE_DROP_MAY_UNWIND, 0, "DropA's drop may unwind");
        let remove = x.vec_method("remove");
        let key = |t: &str| crate::owner::call(crate::owner::Class::Program, || shape_key_of(&x.u, remove, &[x.ty(t), x.global()]));
        assert!(key("PodA").is_some(), "Vec::remove is shared by shape");
        assert_eq!(key("PodA"), key("PodB"), "Vec<PodA>::remove and Vec<PodB>::remove share a key");
        assert_ne!(key("PodA"), key("DropA"), "a drop that may unwind never shares with one that cannot");
        // the guards' glue slots compare by their destructors' shapes, and by unwinding
        for path in [&["cell", "Ref"][..], &["cell", "RefMut"]] {
            let d = x.u.core_path(path).unwrap();
            let glue = |t: &str| {
                let g = x.adt(d, &[x.ty(t)]);
                crate::owner::call(crate::owner::Class::Program, || { let s = x.u.fn_id(FnKey::Glue(GLUE_DROP, g)); callee_equiv(&x.u, u32::MAX, s) })
            };
            assert!(matches!(glue("PodA"), CalleeEquiv::DtorGlue(..) | CalleeEquiv::PlanShape(..)), "{path:?}<PodA>: its glue compares by shape: {:?}", glue("PodA"));
            assert_eq!(glue("PodA"), glue("PodB"), "{path:?}<PodA> and <PodB>: one glue code");
            assert_eq!(glue("DropA"), glue("DropB"), "{path:?}<DropA> and <DropB>: one glue code");
            assert_ne!(glue("PodA"), glue("DropA"), "{path:?}: a glue that may unwind is another");
        }
        let out = run_fn(&mut x, "guards");
        assert_eq!(out[0], 1 + 3, "replace returns the old values");
        assert_eq!(out[1], 5 + 7, "swap exchanges the cells' values");
        assert_eq!(out[2], 1 + 10, "replace of a droppable value returns it");
        assert_eq!(out[3], 1 + 10 + 100 + 1000, "every droppable value dropped once");
        assert_eq!(out[4], 1 + 1 + 0 + 0, "Vec insert / remove / swap_remove");
        assert_eq!(out[5], 303, "both Vecs hold three elements");
        // (their format pieces are a promoted constant of each instance: compared by bytes)
        for m in ["remove", "insert", "swap_remove"] {
            let d = x.vec_method(m);
            let slot = |t: &str| crate::owner::call(crate::owner::Class::Program, || x.u.fn_id(FnKey::Inst(d, vec![x.ty(t), x.global()])));
            assert_eq!(x.u.resolve_alias(slot("PodA")), x.u.resolve_alias(slot("PodB")), "Vec<PodA>::{m} and Vec<PodB>::{m} run one code, verified");
        }
        let (_, _, verified, mismatches) = stats();
        assert!(verified >= 1, "aliases were verified: {:?}", stats());
        assert_eq!(mismatches, 0, "the verifier found no difference");
        std::mem::forget(x.u);
    }

    /// An `asm!` makes the body unshared whether or not the type check gave it a type (an `asm!`
    /// in statement position has none), and the verifier compares two promoted constants by their
    /// bytes, not their symbols (a promoted value is one data object per body that promotes it).
    #[test]
    fn shape_untyped_asm_nominal_and_promoted_addr_verify() {
        isolated_test!(shape_untyped_asm_nominal_and_promoted_addr_verify);
        let x = Fixture::new("asm-promoted");
        assert_eq!(x.usage("with_asm"), vec![ParamUsage::Nominal], "a body with an asm! is not shared");
        assert_eq!(x.usage("layout_only"), vec![ParamUsage::LayoutNoDrop], "the same body without one is");
        let u = &*x.u;
        let up = &*x.u as *const Unit as *mut Unit;
        let d = x.def("layout_only");
        let (a, f) = crate::owner::call(crate::owner::Class::Program, || {
            let a = u.fn_id(FnKey::Inst(d, vec![x.ty("PodA")]));
            (a, unsafe { crate::jit::source_rir(up, a).unwrap() })
        });
        let obj = |b: &[u8]| crate::owner::call(crate::owner::Class::Program, || u.data_sym(u.data(b, 8, crate::syms::DataKind::Bytes)));
        let bytes: Vec<u8> = (1..=16).collect();
        let (p1, p2) = (obj(&bytes), obj(&bytes));
        let mut other = bytes.clone();
        other[15] = 0;
        let p3 = obj(&other);
        assert_ne!(p1, p2, "two promotions of one value are two data objects");
        let with = |s: Sym| {
            let mut g = f.clone();
            let v = g.vreg(Cls::I);
            g.blocks[0].insts.insert(0, Inst::Addr(v, s));
            g
        };
        assert!(verify_shape_rir_eq(u, a, &with(p1), a, &with(p2)).is_ok(), "promoted constants of equal bytes are one value");
        assert!(verify_shape_rir_eq(u, a, &with(p1), a, &with(p3)).is_err(), "promoted constants of other bytes differ");
        let off = Sym { id: p2.id, off: 8 };
        assert!(verify_shape_rir_eq(u, a, &with(p1), a, &with(off)).is_err(), "another offset into it differs");
        std::mem::forget(x.u);
    }
}
