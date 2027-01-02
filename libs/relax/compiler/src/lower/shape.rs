//! Shape-keyed sharing of generic instances (SPCS, W2.2b). A generic fn's body is summarised once
//! per definition (`param_summary`): for each type parameter, how much of the type the body can
//! observe -- nothing (`Phantom`), its layout (`LayoutNoDrop`), its layout and its drop
//! (`LayoutWithDrop`), or its identity (`Nominal`: trait dispatch, type names, vtables, consts,
//! escaping closures, formatting). An instance's `ShapeKey` replaces each argument by what the body sees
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
//! A direct call names its shared code before any slot is made (`direct_fn_id`): its key holds the
//! shapes themselves (`TyKind::Shape`), so equal calls make one slot and lower once. A reified fn,
//! a vtable entry and a closure's parent keep their own types. An erased slot cannot give its types
//! back, so a parameter with a trait bound stays nominal, and a live session erases only calls no
//! edit reaches. Off in a session with a code cache (`stores_no_code`) or a pool: shape keys have no encoding there.
//!
//! `RELAX_NO_SPCS` turns sharing off. `RELAX_SHAPE_VERIFY=1`, and every test run of this crate,
//! lowers both instances of every alias
//! and compares their bodies (`verify_shape_rir_eq`), panicking on a difference.
//! `RELAX_SPCS_STATS=1` prints the counters at the end of the run (`stats_line`).

use super::*;
use crate::jit::{is_drop_plan_glue, drop_plan_id, DropPlanId, GLUE_DROP};
use super::drop_plan::{DropCallee, DropPlan, DropStep, EnumDropKind, UserDrop};
use crate::types::TypeFlags;
use crate::types::shape::*;
use crate::layout::MAX_LEAVES;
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

/// RELAX_SHAPE_VERIFY=1 or this crate's tests (shared with drop plans): every alias the run makes
/// is checked against a fresh lowering.
pub(crate) fn verify_on() -> bool {
    super::drop_plan::verify_on()
}

/// Whether the disk cache's aliases are taken as stored. RELAX_SHAPE_VERIFY=1 takes none, so that
/// the run makes and checks every one; the tests take them, each checked by the run that stored it.
pub(crate) fn takes_stored_aliases() -> bool {
    enabled() && !super::drop_plan::verify_asked()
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
    /// `def` is not shared at all (a provided crate's fn, another ABI, an `asm!`, a coroutine,
    /// type errors, coverage counters, no parameters).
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
    /// Callees outside Relax std whose bodies this summary read.
    dep_defs: Box<[DefId]>,
    /// Per parameter: a trait bound of `def` stands on it, so the body's trait queries ask for an
    /// impl its shape cannot answer. Such an instance still shares code after its lowering.
    bounded: Box<[bool]>,
}

impl MonoParamSummary {
    fn nominal(n: usize) -> Self {
        MonoParamSummary { params: vec![ParamUsage::Nominal; n].into_boxed_slice(), shareable: false, whole_fn_nominal: true, cacheable_alias: true, dep_crates: Box::new([]), dep_defs: Box::new([]), bounded: Box::new([]) }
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
        || !body.struct_defaults.is_empty() || body.min_captures.values().any(|c| c.coroutine.is_some() || !c.errors.is_empty())
        || u.tcx.tys.flags(body.ret).intersects(TypeFlags::HAS_TY_OPAQUE) {
        return MonoParamSummary::nominal(n);
    }
    stack.push(def);
    let mut sc = Scan::new(u, def, n, stack);
    sc.body(&body);
    let whole = sc.whole;
    let usage = std::mem::take(&mut sc.usage);
    let mut dep_defs = std::mem::take(&mut sc.dep_defs);
    stack.pop();
    if whole {
        return MonoParamSummary::nominal(n);
    }
    dep_defs.sort_unstable();
    dep_defs.dedup();
    let mut dep_crates: Vec<_> = dep_defs.iter().map(|&d| u.prog.def(d).krate).collect();
    dep_crates.sort_unstable();
    dep_crates.dedup();
    let cacheable_alias = dep_crates.is_empty();
    let shareable = usage.iter().any(|&x| x < ParamUsage::Nominal);
    MonoParamSummary { params: usage.into_boxed_slice(), shareable, whole_fn_nominal: false, cacheable_alias, dep_crates: dep_crates.into_boxed_slice(), dep_defs: dep_defs.into_boxed_slice(), bounded: bounded_params(u, def, n) }
}

/// The parameters of `def` a trait clause names. A shape answers `Sized` and `Copy` (and the `Clone`
/// a `Copy` bound brings); every `SliceIndex<[T]>` impl holds for any `T`.
fn bounded_params(u: &Unit, def: DefId, n: usize) -> Box<[bool]> {
    use crate::next_solver::{ClauseKind, PredicateKind};
    use relax_types::consts::GenericArg;
    let lang = |d| u.tcx.lang_items.by_def.get(&d).copied();
    let env = u.tcx.param_env(&u.prog, def);
    let clauses = || env.clauses.iter().filter_map(|p| match p.kind {
        PredicateKind::Clause(ClauseKind::Trait(c)) => Some(c.trait_ref),
        _ => None,
    });
    let slice_index = u.core_path(&["slice", "SliceIndex"]);
    let mut out = vec![false; n];
    for c in clauses() {
        let args = u.tcx.tys.list(c.args);
        match lang(c.def_id) {
            Some(LangItem::Sized | LangItem::MetaSized | LangItem::Copy) => continue,
            Some(LangItem::Clone) if clauses().any(|o| lang(o.def_id) == Some(LangItem::Copy) && o.args == c.args) => continue,
            _ => {}
        }
        let args = if slice_index == Some(c.def_id) { &args[..1] } else { args };
        let mut named = Vec::new();
        for a in args {
            match *a {
                GenericArg::Type(t) => collect_params(u, t, &mut named, 0),
                GenericArg::Const(k) => const_params(u, k, &mut named, 0),
                GenericArg::Lifetime(_) => {}
            }
        }
        for i in named { if let Some(x) = out.get_mut(i as usize) { *x = true; } }
    }
    out.into_boxed_slice()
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
        TyKind::Shape(_) | TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::Const(_) => true,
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
    /// Transitively read callees outside Relax std.
    dep_defs: Vec<DefId>,
    stack: &'s mut SummaryStack,
    /// Summaries cut short by recursion or depth depend on this caller's active stack.
    /// Reuse them across its call sites, never across different stacks.
    cut_callees: crate::fxhash::HashMap<DefId, Arc<MonoParamSummary>>,
    /// types already scanned for their layout / for a drop
    scanned: crate::fxhash::HashSet<TyId>,
    dropped: crate::fxhash::HashSet<TyId>,
    /// per ADT: its fields reach a projection or an opaque type
    adt_proj: crate::fxhash::HashMap<DefId, bool>,
}

fn has_param(u: &Unit, t: TyId) -> bool {
    u.tcx.tys.flags(t).intersects(TypeFlags::HAS_TY_PARAM)
}

impl<'a, 's> Scan<'a, 's> {
    fn new(u: &'a Unit, def: DefId, n: usize, stack: &'s mut SummaryStack) -> Self {
        Self {
            u, def, usage: vec![ParamUsage::Phantom; n], whole: false, dep_defs: Vec::new(), stack,
            cut_callees: Default::default(), scanned: Default::default(), dropped: Default::default(), adt_proj: Default::default(),
        }
    }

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
            // A local closure's expressions and captures are in this same
            // checked body. The parent args identify it, not its storage.
            TyKind::Closure(file, _, a) if self.local_closure(file, a.parent_args) => {
                self.layout(a.tupled_upvars_ty);
                self.layout(a.closure_sig_as_fn_ptr_ty);
            }
            // foreign closures, trait objects, aliases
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
            TyKind::Closure(file, _, a) if self.local_closure(file, a.parent_args) =>
                self.drop_of(a.tupled_upvars_ty, depth + 1),
            // a foreign closure, a trait object's vtable, an alias: by identity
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

    fn local_closure(&self, file: u32, parent: TyId) -> bool {
        file == self.u.prog.def(self.def).file &&
            matches!(self.u.tcx.tys.kind(parent), TyKind::FnDef(d, ..) if *d == self.def)
    }

    /// Follow a trait call only when the generic environment already
    /// selects an implementation. A bound on T alone cannot choose one.
    fn parametric_impl(&self, d: DefId, args: &[TyId]) -> Option<(DefId, Vec<TyId>)> {
        let u = self.u;
        let item = u.prog.def(d);
        let tr = item.parent;
        if item.kind != DefKind::AssocFn || item.krate != u.core_crate || u.prog.prelude_crate != Some(u.core_crate)
            || args.len() != u.tcx.generic_indices_of(&u.prog, d).types_consts.len() { return None; }
        let lang = &u.tcx.lang_items;
        if !matches!(lang.by_def.get(&tr), Some(LangItem::Deref | LangItem::DerefMut | LangItem::Try
            | LangItem::Iterator | LangItem::Index | LangItem::IndexMut | LangItem::Clone | LangItem::From))
            && lang.get(LangItem::TryTraitFromResidual) != Some(d) && lang.get(LangItem::IntoIterIntoIter) != Some(d)
            && u.core_path(&["default", "Default"]) != Some(tr) { return None; }
        let self_ty = *args.first()?;
        if matches!(u.tcx.tys.kind(self_ty), TyKind::Param(_)) && !(lang.get(LangItem::From) == Some(tr) && args == [self_ty, self_ty]) {
            return None;
        }
        let env = crate::tcx::TypingEnv {
            limit: crate::tcx::RecursionLimit::for_item(&u.prog, self.def),
            param_env: u.tcx.param_env_id(&u.prog, self.def),
            mode: crate::tcx::TypingMode::PostAnalysis,
        };
        let instance = u.tcx.resolve_instance_raw(&u.prog, env, d, args).ok()?;
        let InstanceKind::Item(target) = instance.def else { return None };
        let parent = u.prog.def(target).parent;
        if target == d || u.prog.def(parent).kind != DefKind::Impl || u.tcx.impl_row(&u.prog, parent)?.trait_def() != Some(tr)
            || u.prog.trait_item_def_id.get(&target.skeleton()) != Some(&d) { return None; }
        Some((target, instance.compact_args(&u.tcx)))
    }

    /// The body names instance `d<args>`: calls it, takes it as a value, reads it.
    fn callee(&mut self, d: DefId, args: &[TyId]) {
        // Uses only grow. No later callee can change an all-nominal key.
        if self.whole || self.usage.iter().all(|&p| p == ParamUsage::Nominal) || !args.iter().any(|&a| has_param(self.u, a)) {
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
                if def.kind == DefKind::ForeignFn || provided_crate(u, def.krate) {
                    return nominal(self);
                }
                if u.prog.def(def.parent).kind == DefKind::Trait {
                    return match self.parametric_impl(d, args) {
                        Some((target, impl_args)) => self.callee(target, &impl_args),
                        None => nominal(self),
                    };
                }
                if self.stack.contains(&d) || self.stack.len() >= MAX_CALL_DEPTH {
                    self.stack.cuts += 1;
                    return nominal(self);
                }
                let cs = if let Some(cs) = self.cut_callees.get(&d) {
                    cs.clone()
                } else {
                    let cuts = self.stack.cuts;
                    let cs = summary_at(u, d, self.stack);
                    if self.stack.cuts != cuts {
                        self.cut_callees.insert(d, cs.clone());
                    }
                    // A stored alias depends on every non-std callee read by this summary.
                    if def.krate != u.core_crate {
                        self.dep_defs.push(d);
                    }
                    self.dep_defs.extend_from_slice(&cs.dep_defs);
                    cs
                };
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
            n if layout_intrinsic(n) => ParamUsage::LayoutNoDrop,
            // Volatile access and primitive tests distinguish a scalar from
            // an ABI-identical newtype. Only their users need this distinction.
            "volatile_load" | "volatile_store" | "is_primitive_scalar" => ParamUsage::Nominal,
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
        // A return type is transferred to the caller. Locals, destructured
        // values and temporaries may also be dropped here, including on unwind.
        self.layout(b.ret);
        for sig in b.closure_sigs.values() { self.layout(sig.liberated); }
        for &t in b.inline_const_types.values() { self.layout(t); }
        let patterns = b.pat_ty.iter().enumerate().filter(|(i, _)| b.pat_typed.get(*i)).map(|(_, t)| *t);
        for t in b.locals.iter().map(|l| l.ty).chain(patterns) {
            if self.whole {
                return;
            }
            self.layout(t);
            self.drop_of(t, 0);
        }
        for (i, &t) in b.expr_ty.iter().enumerate() {
            if !b.expr_typed.get(i) || !has_param(u, t) { continue; }
            self.layout(t);
            // Reading through a borrowed pointer/slice cannot move out
            // a droppable value. Its pointee contributes only its layout.
            let e = b.expr_at(i);
            let ast = &u.prog.files[b.file as usize].ast;
            let source = match ast.expr(e).kind() {
                ExprKind::Unary(UnOp::Deref, x) | ExprKind::Index(x, _) => Some(x),
                _ => None,
            };
            if source.is_some_and(|x| {
                let j = b.expr_ix(x);
                b.expr_typed.get(j) && matches!(u.tcx.tys.kind(b.expr_ty[j]), TyKind::Ref(..) | TyKind::Ptr(..) | TyKind::Slice(_))
            }) { continue; }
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
        for &(d, l) in b.ov_index.values().chain(b.mutable_index.values()).chain(b.for_next.values()).chain(b.try_from_residual.values()) {
            self.callee(d, u.tcx.tys.list(l));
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
        for &(d, l, t) in b.for_into.values().chain(b.try_branch.values()) {
            self.callee(d, u.tcx.tys.list(l));
            self.layout(t);
            self.drop_of(t, 0);
        }
        for c in b.call_traits.values() {
            if matches!(u.tcx.tys.kind(c.self_ty), TyKind::Closure(file, _, a) if self.local_closure(*file, a.parent_args)) {
                self.layout(c.self_ty);
                self.layout(c.tupled_args);
                self.drop_of(c.tupled_args, 0);
            } else {
                self.bump_all(c.self_ty, ParamUsage::Nominal);
                self.bump_all(c.tupled_args, ParamUsage::Nominal);
            }
        }
        for (&k, a) in b.adjustments.iter() {
            for adj in a.operand.iter().chain(a.value.iter()) {
                self.layout(adj.target);
                match adj.kind {
                    crate::typeck::adjustments::Adjust::Deref(Some((d, l))) => {
                        let method = if adj.mutbl { u.tcx.mutable_place_op(&u.prog, d) } else { Some(d) };
                        match method {
                            Some(method) => self.callee(method, u.tcx.tys.list(l)),
                            None => self.bump_list(l, ParamUsage::Nominal),
                        }
                    }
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
    /// coroutines. Inline consts and local closures use these same tables.
    /// Every expression is looked at, typed or not (an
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
            let e = b.expr_at(i);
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
                        match u.tcx.tys.kind(t) {
                            TyKind::Param(i) => self.bump(*i, ParamUsage::Nominal),
                            TyKind::FnDef(..) | TyKind::Closure(..) => self.bump_all(t, ParamUsage::Nominal),
                            _ => {}
                        }
                    }
                }
                ExprKind::Async(..) | ExprKind::Await(_) | ExprKind::Yield(_) => {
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

/// The drop a `LayoutWithDrop` parameter's argument runs.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum CanonDropSlot {
    /// none (not `LayoutWithDrop`, or nothing to drop)
    None,
    /// a canonical drop plan
    Plan(DropPlanId),
    /// A concrete glue key, without allocating a runtime slot.
    Key(Box<FnKey>),
}

/// What a `LayoutNoDrop` / `LayoutWithDrop` body can observe of a sized concrete type.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct CanonicalShape {
    pub abi: ShapeAbi,
    pub canon_drop_slot: CanonDropSlot,
}

/// Intrinsics that read no more of their type arguments than the layouts.
fn layout_intrinsic(name: &str) -> bool {
    matches!(name, "size_of" | "align_of" | "min_align_of" | "pref_align_of" | "size_of_val" | "align_of_val" | "min_align_of_val"
        | "ptr_read" | "ptr_write" | "ptr_add" | "ptr_add_mut" | "ptr_sub" | "ptr_sub_mut" | "arith_offset" | "ptr_offset_from" | "ptr_offset_from_unsigned"
        | "copy_nonoverlapping" | "copy" | "write_bytes" | "zeroed" | "uninit" | "forget" | "black_box" | "transmute" | "transmute_unchecked"
        | "assume" | "likely" | "unlikely" | "read_via_copy" | "write_via_move" | "unreachable"
        | "slice_from_raw" | "slice_from_raw_mut" | "slice_ptr" | "slice_len" | "ptr_is_null" | "null_mut"
        | "abort" | "ptr_guaranteed_cmp")
}

impl CanonicalShape {
    fn intern(self, u: &Unit) -> Option<TyId> {
        let drop = match self.canon_drop_slot {
            CanonDropSlot::None => ShapeDrop::None,
            CanonDropSlot::Plan(id) => {
                let digest = super::drop_plan::plan_digest(u, id);
                ShapeDrop::Plan(id, [digest as u32, (digest >> 32) as u32])
            }
            CanonDropSlot::Key(k) => match *k {
                FnKey::Glue(GLUE_DROP, ty) => ShapeDrop::Glue(ty),
                _ => return None,
            }
        };
        Some(u.tcx.tys.intern_shape(&self.abi, drop))
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum ShapeArg {
    Phantom,
    Shape(TyId),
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
/// compared by identity (an open, erroneous, unsized, over-large or provided type, a coroutine). A type a live session watches has its shape as it is laid out now.
pub(crate) fn canonical_shape(u: &Unit, ty: TyId, usage: ParamUsage) -> Option<CanonicalShape> {
    let ty = u.tcx.tys.erase_regions(ty);
    if let &TyKind::Shape(id) = u.tcx.tys.kind(ty) {
        let abi = u.tcx.tys.shape_abi(id);
        let canon_drop_slot = match id.drop {
            _ if usage != ParamUsage::LayoutWithDrop => CanonDropSlot::None,
            ShapeDrop::None if abi.flags & SHAPE_NEEDS_DROP != 0 => return None,
            ShapeDrop::None => CanonDropSlot::None,
            ShapeDrop::Plan(plan, _) => CanonDropSlot::Plan(plan),
            ShapeDrop::Glue(t) => CanonDropSlot::Key(Box::new(FnKey::Glue(GLUE_DROP, t))),
        };
        return Some(CanonicalShape { abi, canon_drop_slot });
    }
    if !shape_safe_ty(u, ty) || unsized_ty(u, ty) || u.size_overflows(ty) || u.is_too_big(ty) {
        return None;
    }
    let l = u.layout_of(ty);
    // A shape says nothing of an enum's variants, which choose its result registers (ret_parts).
    if super::ret::mem_parts(u, ty).is_some() { return None; }
    let mut leaves = [None; MAX_LEAVES];
    let leaves_len = match &l.leaves {
        None => 0xFF,
        Some(v) => {
            for (i, lf) in v.iter().enumerate() {
                leaves[i] = Some(*lf);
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
    let glue = u.needs_drop_glue(ty);
    set(glue, SHAPE_NEEDS_DROP);
    set(u.prog.session.options.unwind && glue && u.drop_may_unwind(ty), SHAPE_DROP_MAY_UNWIND);
    let kind = tys.kind(ty).clone();
    let direct_ref = matches!(kind, TyKind::Ref(..));
    set(direct_ref, SHAPE_DIRECT_REF);
    set(matches!(kind, TyKind::Ptr(..)), SHAPE_DIRECT_PTR);
    let pb = u.ptr_bytes();
    if let TyKind::Adt(d, ..) = kind {
        let adt = u.tcx.adts.get(&d)?;
        set(adt.repr_packed != 0, SHAPE_REPR_PACKED);
        set(adt.is_simd(), SHAPE_REPR_SIMD);
    }
    let leaf_list = l.leaves.as_deref().unwrap_or_default();
    let (scalars, attrs, may_hold, int128) = with_type_lcx(u, |lx| {
        let scalars = lx.rust_scalars(ty, 0);
        let int128 = lx.f.used_features & relax_backend::rir::IrFeature::Int128.bit() != 0;
        let mut attrs = [LeafPtrAttr::default(); MAX_LEAVES];
        for (i, lf) in leaf_list.iter().enumerate() {
            if lf.cls != Cls::I || !matches!(lf.mem, Mem::Int(n, _) if n as u32 == pb) {
                continue;
            }
            let mut a = LeafPtrAttr { nonnull: lx.nonnull_at(ty, lf.off, 0), ..Default::default() };
            if scalars.is_some_and(|pair| lf.off == 0 || lf.off == pair) {
                if let Some(mut p) = lx.pointee_at(ty, lf.off, 0) {
                    // Only retain sizes used for a dereferenceability guarantee.
                    if !direct_ref && (p.maybe_null || !matches!(p.kind, Some(PtrKind::Shared { frozen: true } | PtrKind::Mut { unpin: true }))) {
                        p.size = 0;
                    }
                    a.pointee = Some(p);
                }
            }
            attrs[i] = a;
        }
        (scalars, attrs, lx.may_hold_pointer(ty, 0), int128)
    })?;
    set(may_hold, SHAPE_MAY_HOLD_PTR);
    set(int128, SHAPE_INT128);
    set(scalars.is_some(), SHAPE_RUST_SCALARS);
    set(scalars.is_some_and(|pair| pair != 0), SHAPE_RUST_PAIR);
    let canon_drop_slot = if usage == ParamUsage::LayoutWithDrop && glue {
        // (a watched type keeps its own glue key: the code that glue runs, its plan's)
        let k = match super::mono_fold::canonicalize_fn_key(u, FnKey::Glue(GLUE_DROP, ty)) {
            FnKey::Glue(GLUE_DROP, t) if t == ty => super::drop_plan::live_glue_key(u, ty).unwrap_or(FnKey::Glue(GLUE_DROP, ty)),
            k => k,
        };
        match k {
            FnKey::Glue(g, _) if is_drop_plan_glue(g) => CanonDropSlot::Plan(drop_plan_id(g)),
            k => CanonDropSlot::Key(Box::new(k)),
        }
    } else {
        CanonDropSlot::None
    };
    let pair_offset = scalars.unwrap_or_default();
    let abi = ShapeAbi { size: l.size, align: l.align, leaves_len, leaves, niche: l.niche, ptr_attrs: attrs, flags, pair_offset };
    Some(CanonicalShape { abi, canon_drop_slot })
}

/// The compact argument used by both the pre-slot lookup and the alias pool.
/// Never cache a partial layout: CTFE may re-enter lowering while it is being
/// computed. The layout epoch is retired alongside the summaries on reload.
fn erased_arg(u: &Unit, a: TyId, usage: ParamUsage) -> Option<TyId> {
    let tys = &u.tcx.tys;
    // A slice keeps its dynamic length. Only the element is sized.
    if let &TyKind::Slice(elem) = tys.kind(a) {
        return Some(tys.intern(TyKind::Slice(erased_arg(u, elem, usage)?)));
    }
    if let &TyKind::Shape(id) = tys.kind(a) {
        if tys.shape_flags(id) & SHAPE_PHANTOM != 0 { return None; }
        return match (usage, id.drop) {
            (ParamUsage::LayoutNoDrop, ShapeDrop::Plan(..) | ShapeDrop::Glue(_)) =>
                Some(tys.intern_shape(&tys.shape_abi(id), ShapeDrop::None)),
            (ParamUsage::LayoutWithDrop, ShapeDrop::None) if tys.shape_flags(id) & SHAPE_NEEDS_DROP != 0 => None,
            _ => Some(a),
        };
    }
    let map = u.shape_pool.args.get_or_init(|| crate::conc::MemoMap::new_kept(12));
    if let Some(t) = map.get(&(a, usage)) { return Some(t); }
    let before = crate::jit::partial_layout_reads();
    let t = canonical_shape(u, a, usage)?.intern(u)?;
    if crate::jit::partial_layout_reads() != before { return None; }
    Some(map.insert_first((a, usage), t))
}

const STORES_NO_CODE: u8 = 1;
const STORES_CODE: u8 = 2;

/// `u`'s session keeps no code cache, whose entries cannot name a shape. The owner decides at its
/// first direct call and a cache attached later ends it for good: `u.cache` itself is the owner's
/// alone, and is out of the unit while the owner works on it. Undecided, a helper erases nothing.
fn stores_no_code(u: &Unit) -> bool {
    let state = &u.shape_pool.stores;
    if crate::owner::is_owner() {
        if u.cache.is_some() {
            state.store(STORES_CODE, Ordering::Relaxed);
        } else if state.load(Ordering::Relaxed) == 0 {
            // (this crate's tests attach their caches by hand, before anything is lowered)
            let off = cfg!(test) || crate::cache::mode_from_env(&u.prog.session.options).is_none();
            state.store(if off { STORES_NO_CODE } else { STORES_CODE }, Ordering::Relaxed);
        }
    }
    state.load(Ordering::Relaxed) == STORES_NO_CODE
}

impl Lcx<'_> {
    /// Unsized slice drop receives the data address and the dynamic length.
    /// Its loop uses precisely the element ABI, unwind flag and drop target.
    pub(super) fn direct_slice_drop(&self, t: TyId) -> Option<u32> {
        if !matches!(self.kind(t), TyKind::Slice(_)) || !self.erases_direct_calls()
            || !super::mono_fold::covered_by_caller(self.u, &self.b.args, t) { return None; }
        let erased = erased_arg(self.u, t, ParamUsage::LayoutWithDrop)?;
        Some(self.u.fn_id(FnKey::Glue(GLUE_DROP, erased)))
    }

    fn erases_direct_calls(&self) -> bool {
        let u = self.u;
        enabled() && !self.ctfe_steps && !self.in_promoted && !u.aux && !u.staging
            && !u.cache_target_only && !u.immutable_dispatch()
            && u.provided.is_empty() && !crate::boundary::on() && stores_no_code(u)
    }

    /// Only edges known to be direct use this lookup. Reified functions and
    /// vtables keep their nominal keys and independent entry thunks.
    pub(super) fn direct_fn_id(&mut self, def: DefId, args: Vec<TyId>) -> u32 {
        let u = self.u;
        if args.is_empty() || !self.erases_direct_calls() || !matches!(u.prog.def(def).kind, DefKind::Fn | DefKind::AssocFn) {
            return u.fn_id(FnKey::Inst(def, args));
        }
        // Pointer-only operations can erase even more than the ABI shape.
        // Compare from the same canonical slot identity as a nominal lookup.
        let key = u.direct_lookup_key(FnKey::Inst(def, args));
        let FnKey::Inst(_, nominal) = &key else { unreachable!() };
        let live = u.prog.session.options.live || crate::layout::LIVE_SESSION.load(Ordering::Relaxed);
        // A live edit can override a trait default for just one receiver.
        // Its slot is what retarget_overrides patches.
        if live && u.prog.def(u.prog.def(def).parent).kind == DefKind::Trait { return u.direct_slot(key); }
        let summary = param_summary(u, def);
        if !summary.shareable || summary.params.len() != nominal.len() { return u.direct_slot(key); }
        // An erased slot cannot give its types back. When an edit makes the body, or one it
        // calls, name a parameter's identity, a frame from before the edit may still enter the
        // slot, compiled or not: a live session erases only what no edit reaches.
        let watched = |d: DefId| u.shape_pool.watches(&u.prog, u.prog.def(d).file);
        if live && (watched(def) || summary.dep_defs.iter().any(|&d| watched(d))) { return u.direct_slot(key); }
        let tys = &u.tcx.tys;
        let mut shaped = None;
        for (i, (&a, &usage)) in nominal.iter().zip(summary.params.iter()).enumerate() {
            if usage == ParamUsage::Nominal || summary.bounded[i] || matches!(tys.kind(a), TyKind::Const(_)) { continue; }
            let arg = if usage == ParamUsage::Phantom {
                (shape_safe_ty(u, a) && !unsized_ty(u, a)).then(|| tys.intern_shape(&ShapeAbi::phantom(), ShapeDrop::None))
            } else {
                erased_arg(u, a, usage)
            };
            if let Some(t) = arg.filter(|&t| t != a) {
                shaped.get_or_insert_with(|| nominal.clone())[i] = t;
            }
        }
        let Some(shaped) = shaped else { return u.direct_slot(key) };
        // A type built from a shape and an argument that has none (a provided crate's, a coroutine)
        // has none either: the body would call a slot of its own for it, not the nominal type's.
        if nominal.iter().zip(&shaped).any(|(&a, &t)| a == t && !shape_safe_ty(u, a)) { return u.direct_slot(key); }
        let shaped = FnKey::Inst(def, shaped);
        if verify_on() {
            let calls = match &mut self.shape_shadow {
                Some(s) => &mut s.calls,
                None => &mut self.rare.get_or_insert_default().shape_calls,
            };
            calls.push((shaped.clone(), key));
        }
        u.fn_id(shaped)
    }

    /// RELAX_SHAPE_VERIFY=1: proves the direct calls this lowering erased. One made off the
    /// owner may name a slot that does not exist yet: a later lowering proves it.
    pub(super) fn verify_erased_calls(&mut self) {
        if self.shape_shadow.is_some() || !verify_on() { return; }
        let u = self.u;
        let mut calls = std::mem::take(&mut *u.shape_pool.unverified.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(r) = &mut self.rare { calls.append(&mut r.shape_calls); }
        verify_direct(u, calls);
    }
}

/// Kept only for the verifier. Calls reached through an erased parent
/// still have to be proved from each distinct nominal argument list.
pub(super) struct Shadow {
    pub(super) owner: u32,
    calls: Vec<(FnKey, FnKey)>,
}

/// A distinct nominal caller can reach a slot that has already compiled.
/// Check its lowering too, without ever creating a nominal executable slot.
fn verify_direct(u: &Unit, mut pending: Vec<(FnKey, FnKey)>) {
    type Checked = crate::conc::MemoMap<FnKey, u32>;
    let checked = u.shape_pool.verified.get_or_init(|| Checked::new_kept(12));
    while let Some((phys, nominal)) = pending.pop() {
        // A watched type's shape may fold further (mono_fold.rs) than the type: only the slot is
        // the fold's, the body compared here is the shape's own.
        let Some(id) = u.fn_map.get(&u.direct_lookup_key(phys.clone())) else {
            let _keep = crate::zone_alloc::kept();
            u.shape_pool.unverified.lock().unwrap_or_else(|e| e.into_inner()).push((phys.clone(), nominal.clone()));
            continue;
        };
        if checked.get(&nominal) == Some(id) { continue; }
        let lower = |key: &FnKey, calls: &mut Vec<_>| {
            let FnKey::Inst(def, args) = key else { unreachable!() };
            let b = crate::typeck::codegen_body(&u.prog, &u.tcx, *def, args);
            let mut work = vec![(None, id)];
            let mut raw = crate::fxhash::HashMap::default();
            while let Some((ce, slot)) = work.pop() {
                if raw.contains_key(&slot) { continue; }
                let mut l = Lcx::new(u, &b, u.fns[slot as usize].name().to_string(), slot);
                l.shape_shadow = Some(Box::new(Shadow { owner: id, calls: Vec::new() }));
                if let Some(ce) = ce { l.lower_closure_body(ce); } else { l.lower_fn_body(*def); }
                l.finish();
                assert!(l.errors.is_empty(), "RELAX_SHAPE_VERIFY {key:?}: {:?}", l.errors);
                calls.append(&mut l.shape_shadow.take().unwrap().calls);
                work.extend(l.new_closures.into_iter().map(|(ce, slot)| (Some(ce), slot)));
                raw.insert(slot, l.f);
            }
            raw
        };
        let raw_p = lower(&phys, &mut pending);
        let raw_l = lower(&nominal, &mut pending);
        assert_eq!(raw_p.len(), raw_l.len(), "RELAX_SHAPE_VERIFY {nominal:?} -> {phys:?}: closure count");
        for (slot, f) in raw_p {
            let g = raw_l.get(&slot).expect("RELAX_SHAPE_VERIFY closure identity");
            if let Err(why) = verify_shape_rir_eq(u, slot, &f, slot, g) {
                panic!("RELAX_SHAPE_VERIFY {nominal:?} -> {phys:?}: {why}");
            }
        }
        checked.insert(crate::zone_alloc::kept_clone(&nominal), id);
    }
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
            level @ (ParamUsage::LayoutNoDrop | ParamUsage::LayoutWithDrop) => match erased_arg(u, a, level) {
                Some(t) => {
                    if level == ParamUsage::LayoutWithDrop && u.needs_drop_glue(t) && !super::mono_fold::is_fold_safe_ty(u, a) {
                        ty_dep_crates(u, a, &mut deps);
                    }
                    ShapeArg::Shape(t)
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
    /// `stores_no_code`'s answer (0: not decided)
    stores: std::sync::atomic::AtomicU8,
    args: std::sync::OnceLock<crate::conc::MemoMap<(TyId, ParamUsage), TyId>>,
    watched: std::sync::OnceLock<crate::conc::MemoMap<String, bool>>,
    verified: std::sync::OnceLock<crate::conc::MemoMap<FnKey, u32>>,
    /// Erased calls (the key at its shapes, the call's own) lowered before their slot existed.
    unverified: relax_session::sync::Mutex<Vec<(FnKey, FnKey)>>,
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
    /// File numbers can be reused on reload. The watch rule depends only on
    /// the path and the session's standard library directory.
    pub(super) fn watches(&self, prog: &crate::program::Program, file: u32) -> bool {
        let Some(path) = prog.file_paths.get(file as usize) else { return false };
        let map = self.watched.get_or_init(|| crate::conc::MemoMap::new_kept(10));
        if let Some(watched) = map.get(path) { return watched; }
        let watched = crate::reload::own_source_file(prog, file);
        let _keep = crate::zone_alloc::kept();
        map.insert_first(path.clone(), watched)
    }

    /// Called under front_write at the same epoch boundary as param_summaries.
    pub(crate) fn invalidate_types(&self, pure_body: bool) {
        if !pure_body {
            if let Some(m) = self.args.get() { m.clear(); }
        }
        if let Some(m) = self.verified.get() { m.clear(); }
        self.unverified.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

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
    /// Direct call of the same checked closure in two equivalent parents.
    NestedClosure(u32, u32),
    DropPlan(DropPlanId),
    Shape(ShapeKey),
    /// The optional unwind flag distinguishes a destructor glue from a direct call.
    WithDrops(ShapeKey, Option<bool>, Vec<(usize, CalleeEquiv)>),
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
    let hole = || Box::new(FnKey::Glue(GLUE_DROP, u.tcx.tys.unit));
    let mut keys = Vec::new();
    let user = |ud: &Option<UserDrop>, keys: &mut Vec<CalleeEquiv>, deps: &mut Vec<u32>| {
        ud.as_ref().map(|ud| {
            keys.push(key_equiv_with_deps(u, &ud.key, depth + 1, deps));
            UserDrop { key: hole(), may_unwind: ud.may_unwind }
        })
    };
    let steps = |v: &[DropStep], keys: &mut Vec<CalleeEquiv>, deps: &mut Vec<u32>| -> Vec<DropStep> {
        v.iter().map(|st| {
            keys.push(match &st.callee {
                DropCallee::Plan(p) => plan_equiv_with_deps(u, *p, depth + 1, deps),
                DropCallee::Key(k) => key_equiv_with_deps(u, k, depth + 1, deps),
            });
            // (a watched type's own glue key compares by its plan too)
            DropStep { callee: DropCallee::Key(hole()), ..*st }
        }).collect()
    };
    let plan = match u.drop_plans.get_ref(id) {
        DropPlan::Flat { user_drop, steps: v } => {
            let user_drop = user(user_drop, &mut keys, deps);
            DropPlan::Flat { user_drop, steps: steps(v, &mut keys, deps) }
        }
        DropPlan::Enum { user_drop, kind } => {
            let user_drop = user(user_drop, &mut keys, deps);
            let kind = match kind {
                &EnumDropKind::Direct { tag_off, tag_bytes, tag_signed, ref variants } => EnumDropKind::Direct {
                    tag_off, tag_bytes, tag_signed,
                    variants: variants.iter().map(|(t, v)| (*t, steps(v, &mut keys, deps))).collect(),
                },
                &EnumDropKind::NicheUntaggedOnly { tag_off, tag_bytes, tag_signed, start, span, steps: ref v } => EnumDropKind::NicheUntaggedOnly {
                    tag_off, tag_bytes, tag_signed, start, span, steps: steps(v, &mut keys, deps),
                },
                &EnumDropKind::NicheGeneral { tag_off, tag_bytes, tag_signed, start, span, ref untagged_steps, ref niche_variants } => {
                    let untagged_steps = steps(untagged_steps, &mut keys, deps);
                    EnumDropKind::NicheGeneral {
                        tag_off, tag_bytes, tag_signed, start, span, untagged_steps,
                        niche_variants: niche_variants.iter().map(|(r, v)| (*r, steps(v, &mut keys, deps))).collect(),
                    }
                }
            };
            DropPlan::Enum { user_drop, kind }
        }
    };
    CalleeEquiv::PlanShape(Box::new(plan), keys)
}

/// `FnKey::Glue(GLUE_DROP, ty)` of a struct or union whose drop is its destructor alone: the
/// glue calls `<ty as Drop>::drop` and nothing else, so two such glues whose destructors share
/// a shape and agree on unwinding run the same code (`Ref<'_, PodA>` and `Ref<'_, PodB>`).
fn dtor_glue_equiv(u: &Unit, ty: TyId) -> Option<CalleeEquiv> {
    dtor_glue(u, ty, true).map(|(k, unwinds, _)| CalleeEquiv::DtorGlue(k, unwinds))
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
    dtor_glue(u, ty, false)
}

/// `boxes`: also a `Box`'s glue (the verifier's comparison alone: a Box's glue slot shares no code).
fn dtor_glue(u: &Unit, ty: TyId, boxes: bool) -> Option<(ShapeKey, bool, Vec<u32>)> {
    let ty = u.tcx.tys.erase_regions(ty);
    if !shape_safe_ty(u, ty) || unsized_ty(u, ty) {
        return None;
    }
    let TyKind::Adt(d, args, _) = u.tcx.tys.kind(ty).clone() else { return None };
    let adt = u.tcx.adts.get(&d)?;
    if adt.is_enum || (adt.is_box() && !boxes) || adt.is_manually_drop() || adt.variants.len() != 1 {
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

/// The nested drop of an argument is a call dependency, just like a
/// top-level drop. Keep its exact ABI and argument position. Compare each
/// plan by the same step offsets, strides, unwind edges and callee proofs
/// used for a direct call of the plan.
fn verified_shape(u: &Unit, mut key: ShapeKey, dtor: Option<bool>) -> CalleeEquiv {
    let tys = &u.tcx.tys;
    let mut drops = Vec::new();
    for (i, arg) in key.args.iter_mut().enumerate() {
        let ShapeArg::Shape(t) = arg else { continue };
        let &TyKind::Shape(id) = tys.kind(*t) else { continue };
        let proof = match id.drop {
            ShapeDrop::None => continue,
            ShapeDrop::Plan(p, _) => plan_equiv(u, p, 0),
            ShapeDrop::Glue(a) => key_equiv(u, &FnKey::Glue(GLUE_DROP, a), 0),
        };
        drops.push((i, proof));
        *t = tys.intern_shape(&tys.shape_abi(id), ShapeDrop::None);
    }
    if !drops.is_empty() { return CalleeEquiv::WithDrops(key, dtor, drops); }
    match dtor {
        Some(unwinds) => CalleeEquiv::DtorGlue(key, unwinds),
        None => CalleeEquiv::Shape(key),
    }
}

/// A watched type keeps its own slots where its shape folds further (mono_fold.rs): `Vec<Item>`'s
/// drop is its own glue, `Vec<shape of Item>`'s a plan whose one destructor is keyed by plain
/// bytes. Both sides compare by the fold, and a destructor alone in one form.
fn folded_equiv(u: &Unit, e: CalleeEquiv) -> CalleeEquiv {
    let all = |keys: Vec<CalleeEquiv>| keys.into_iter().map(|k| folded_equiv(u, k)).collect::<Vec<_>>();
    match e {
        CalleeEquiv::Shape(k) => CalleeEquiv::Shape(folded_shape(u, k)),
        CalleeEquiv::DtorGlue(k, unwinds) => verified_shape(u, folded_shape(u, k), Some(unwinds)),
        CalleeEquiv::WithDrops(k, dtor, drops) => CalleeEquiv::WithDrops(k, dtor, drops.into_iter().map(|(i, d)| (i, folded_equiv(u, d))).collect()),
        CalleeEquiv::PlanShape(plan, keys) => match (&*plan, &keys[..]) {
            (DropPlan::Flat { user_drop: Some(ud), steps }, [CalleeEquiv::Shape(k)]) if steps.is_empty() =>
                verified_shape(u, folded_shape(u, k.clone()), Some(ud.may_unwind)),
            _ => CalleeEquiv::PlanShape(plan, all(keys)),
        },
        e => e,
    }
}

/// The key of the instance `mono_fold` runs for `k`'s, its shapes standing for the types.
fn folded_shape(u: &Unit, k: ShapeKey) -> ShapeKey {
    let args: Option<Vec<TyId>> = k.args.iter().map(|a| match a {
        ShapeArg::Shape(t) | ShapeArg::Nominal(t) => Some(*t),
        ShapeArg::Phantom => None,
    }).collect();
    args.and_then(|a| super::mono_fold::fold_inst_args(u, k.def, &a)).and_then(|a| shape_key_of(u, k.def, &a)).unwrap_or(k)
}

pub(crate) fn callee_equiv(u: &Unit, me: u32, s: u32) -> CalleeEquiv {
    folded_equiv(u, callee_equiv_as_keyed(u, me, s))
}

fn callee_equiv_as_keyed(u: &Unit, me: u32, s: u32) -> CalleeEquiv {
    if s == me {
        return CalleeEquiv::Itself;
    }
    if (s as usize) >= u.fns.len() {
        return CalleeEquiv::ExactSlot(s);
    }
    let exact = || CalleeEquiv::Key(u.fns[u.resolve_alias(s) as usize].key().clone());
    match u.fns[s as usize].key() {
        FnKey::Closure(file, expr, parent) if *parent == me => CalleeEquiv::NestedClosure(*file, *expr),
        FnKey::Glue(g, _) if is_drop_plan_glue(*g) => plan_equiv(u, drop_plan_id(*g), 0),
        // The loop in drop_unsized takes the length at runtime. As in direct_slice_drop,
        // keep the element ABI (including stride and unwind) and its complete drop key.
        FnKey::Glue(GLUE_DROP, ty) if matches!(u.tcx.tys.kind(*ty), TyKind::Slice(_)) =>
            erased_arg(u, *ty, ParamUsage::LayoutWithDrop).map_or_else(exact, |t| CalleeEquiv::Key(FnKey::Glue(GLUE_DROP, t))),
        FnKey::Glue(GLUE_DROP, ty) => match super::drop_plan::live_glue_key(u, *ty) {
            // (a watched type's glue runs its plan's code, aliased or not yet)
            Some(lk) => key_equiv(u, &lk, 0),
            None => dtor_glue_equiv(u, *ty).unwrap_or_else(exact),
        },
        FnKey::Inst(d, args) => match shape_key_of(u, *d, args) {
            Some(k) => verified_shape(u, k, None),
            // (an intrinsic has no summary of its own: its callers' count it so)
            None if layout_intrinsic(u.prog.name(*d)) && u.tcx.fn_item_sig(&u.prog, *d).is_some_and(|s| s.rustc_intrinsic()) =>
                CalleeEquiv::Shape(ShapeKey { def: *d, args: args.iter().map(|&a| erased_arg(u, a, ParamUsage::LayoutNoDrop).map_or(ShapeArg::Nominal(a), ShapeArg::Shape)).collect() }),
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
    // Equivalence of code reached by calls says nothing about pointer identity.
    fn addresses(f: &Func) -> impl Iterator<Item = u32> + '_ {
        f.blocks.iter().flat_map(|b| b.insts).filter_map(|i| match i {
            Inst::FnAddr(_, s) => Some(*s),
            _ => None,
        })
    }
    // A shape names Int128 for every body that may ask its scalars: one that only passes the
    // value on need not. The instructions below show any use of it.
    let int128 = relax_backend::rir::IrFeature::Int128.bit();
    let marked;
    let raw_p = if (raw_p.used_features ^ raw_l.used_features) == int128 {
        marked = {
            let mut f = raw_p.clone();
            f.used_features = raw_l.used_features;
            f
        };
        &marked
    } else { raw_p };
    if addresses(raw_p).eq(addresses(raw_l)) && raw_p.same_body_mapped_syms(&mut ma, raw_l, &mut mb, &mut same_data) {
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
    let callee = |me: u32, f: &Func, c: Callee| match c {
        Callee::Fn(s) | Callee::CFn(s, _) => format!("{} {:?}", if (s as usize) < u.fns.len() { u.fns[s as usize].name().to_string() } else { String::new() }, callee_equiv(u, me, s)),
        c => format!("{:?}", f.ops.callee(c)),
    };
    let show = |me: u32, f: &Func, i: &Inst| match i {
        _ if let Some(CallRef { callee: c, flags, args, rets }) = f.ops.as_call(i) => format!("Call({}, {flags}, {args:?}, {rets:?})", callee(me, f, c)),
        Inst::FnAddr(v, s) => format!("FnAddr({v:?}, {s})"),
        i => format!("{:?}", f.ops.inst(i)),
    };
    if a.blocks.len() != b.blocks.len() {
        return format!("{} blocks vs {}", a.blocks.len(), b.blocks.len());
    }
    for (bi, (x, y)) in a.blocks.iter().zip(&b.blocks).enumerate() {
        if x.insts.len() != y.insts.len() {
            return format!("block {bi}: {} instructions vs {}", x.insts.len(), y.insts.len());
        }
        for (ii, (p, q)) in x.insts.iter().zip(y.insts).enumerate() {
            let (sp, sq) = (show(phys, a, p), show(logical, b, q));
            if sp != sq {
                return format!("block {bi} inst {ii}: {sp} vs {sq}");
            }
        }
        if x.pos() != y.pos() || x.term_pos() != y.term_pos() {
            return format!("block {bi} positions: {:?}/{} vs {:?}/{}", x.pos(), x.term_pos(), y.pos(), y.term_pos());
        }
        let (tp, tq) = (format!("{:?}", a.ops.term(&x.term)), format!("{:?}", b.ops.term(&y.term)));
        if tp != tq {
            return format!("block {bi} terminator: {tp} vs {tq}");
        }
    }
    macro_rules! field {
        ($x:ident; $($f:expr),*) => {$({
            let p = { let $x = a; format!("{:?}", $f) };
            let q = { let $x = b; format!("{:?}", $f) };
            if p != q {
                return format!("{}: {p} vs {q}", stringify!($f));
            }
        })*};
    }
    if a.slots.len() != b.slots.len() {
        return format!("{} frame slots vs {}", a.slots.len(), b.slots.len());
    }
    for (i, (x, y)) in a.slots.iter().zip(&b.slots).enumerate() {
        let p = (x.size, x.align(), x.arg(), x.born(), x.ret());
        let q = (y.size, y.align(), y.arg(), y.born(), y.ret());
        if p != q { return format!("frame slot {i}: {p:?} vs {q:?}"); }
    }
    field!(f; f.used_features, f.file, f.vregs, f.params, f.rets(), f.plain_calls(), f.derefs().collect::<Vec<_>>(), f.sret(),
        f.aux().cabi, f.aux().ranged, f.aux().notes, f.aux().dbg, f.baseline(), f.full(), f.naked(), f.aux().inl, f.aux().halves, f.aux().guard_size, f.keep_frames(), f.aux().hints);
    field!(f; f.aux().nocapture, f.aux().sret_callees, f.aux().nounwind_inputs, f.aux().call_summaries, f.aux().pending, f.aux().inl_slots);
    "a callee, fact or summary list (nocapture, sret_callees, nounwind_inputs, call_summaries, pending, inl_slots)".to_string()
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
#[derive(Clone, Copy)] pub struct Word(pub u64);
pub unsafe fn volatile<T>(p: *const T) -> T { std::ptr::read_volatile(p) }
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
pub fn cast<T>() -> usize { unused::<T> as fn() -> u64 as usize }
pub fn with_closure<T: Copy>(x: T) -> T { let f = |y: T| y; f(x) }
pub fn closure_layout<T>(x: &T) -> usize { let f = || std::mem::size_of_val(x); f() }
pub fn closure_named<T>() -> &'static str { let f = || std::any::type_name::<T>(); f() }
pub fn closure_ptr<T>() -> fn() -> usize { || std::mem::size_of::<T>() }
pub fn inline_layout<T>() -> usize { const { std::mem::size_of::<T>() } }
pub fn borrowed<T>(v: &[T]) -> &T { &v[0] }
pub fn size_only<T>() -> usize { std::mem::size_of::<T>() }
pub fn pair_size<K, V>(_: &K, _: &V) -> usize { size_only::<(K, V)>() }
pub fn deref_vec<T>(v: &Vec<T>) -> &[T] { std::ops::Deref::deref(v) }
pub fn clone_handle<T>(x: &std::sync::Arc<T>) -> std::sync::Arc<T> { x.clone() }
pub fn pass<T>(x: Option<T>) -> Option<T> { Some(x?) }
pub fn formatted<T: std::fmt::Debug>(x: &T) -> String { format!("{:?}", x) }
pub fn const_param<const N: usize>() -> usize { N }
pub fn inner<T>() -> &'static str { std::any::type_name::<T>() }
pub fn outer<T>() -> &'static str { inner::<T>() }
pub fn via<T>(x: &T) -> usize { layout_only::<T>(x) }
pub fn rec<T>(x: &T, n: u32) -> usize { if n == 0 { std::mem::size_of::<T>() } else { rec::<T>(x, n - 1) } }
pub fn poly<T>(x: T, n: u32) -> u32 { if n == 0 { let _ = x; 0 } else { poly::<Option<T>>(Some(x), n - 1) } }
pub fn repeated<A, B, C>(a: A, b: B) -> u32 { poly(a, 0) + poly(b, 0) }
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
    let ia: fn(&mut Vec<PodA>, usize, PodA) = Vec::<PodA>::insert;
    let ib: fn(&mut Vec<PodB>, usize, PodB) = Vec::<PodB>::insert;
    let ra: fn(&mut Vec<PodA>, usize) -> PodA = Vec::<PodA>::remove;
    let rb: fn(&mut Vec<PodB>, usize) -> PodB = Vec::<PodB>::remove;
    let sa: fn(&mut Vec<PodA>, usize) -> PodA = Vec::<PodA>::swap_remove;
    let sb: fn(&mut Vec<PodB>, usize) -> PodB = Vec::<PodB>::swap_remove;
    ia(&mut va, 1, PodA { a: 50, b: 0 });
    ib(&mut vb, 1, PodB { a: 60, b: 0 });
    out[4] = (ra(&mut va, 2).a + rb(&mut vb, 2).a + sa(&mut va, 0).a + sb(&mut vb, 0).a) as usize;
    va.insert(1, PodA { a: 50, b: 0 });
    vb.insert(1, PodB { a: 60, b: 0 });
    assert_eq!(va.remove(1).a + vb.remove(1).a, 110);
    assert_eq!(va.swap_remove(1).a + vb.swap_remove(1).a, 110);
    va.push(PodA { a: 0, b: 0 });
    vb.push(PodB { a: 0, b: 0 });
    out[5] = va.len() * 100 + vb.len();
}
pub fn direct(out: &mut [usize; 8]) {
    let a = PodA { a: 10, b: 12 };
    let b = PodB { a: 70, b: 22 };
    let wide = 1_u128 << 104;
    assert_eq!(unsafe { std::ptr::read_unaligned(&wide) }, wide);
    out[0] = layout_only(&a) + layout_only(&b);
    out[1] = with_closure(a).a as usize + with_closure(b).b as usize;
    out[2] = closure_layout(&a) + closure_layout(&b);
    out[3] = inline_layout::<PodA>() + inline_layout::<PodB>();
    out[4] = (unused::<PodA>() + unused::<PodB>()) as usize;
    let fa = unused::<PodA> as fn() -> u64;
    let fb = unused::<PodB> as fn() -> u64;
    assert_eq!(fa as usize, cast::<PodA>());
    assert_eq!(fb as usize, cast::<PodB>());
    out[5] = (fa as usize != fb as usize) as usize;
    DROPS.store(0, Ordering::SeqCst);
    drops(DropA { a: 3 });
    drops(DropB { a: 30 });
    out[6] = DROPS.load(Ordering::SeqCst);
    out[7] = named::<PodA>().len() * 1000 + named::<PodB>().len();
    let task = async {};
    assert_eq!(pair_size(&task, &a), pair_size(&task, &b));
}
pub fn go(out: &mut [usize; 8]) {
    let mut va: Vec<PodA> = Vec::new();
    let mut vb: Vec<PodB> = Vec::new();
    // Take both addresses so the shape pool must provide distinct callable
    // slots even when all the direct pushes lower into their caller.
    let push_a: fn(&mut Vec<PodA>, PodA) = Vec::<PodA>::push;
    let push_b: fn(&mut Vec<PodB>, PodB) = Vec::<PodB>::push;
    push_a(&mut va, PodA { a: 0, b: 1 });
    push_b(&mut vb, PodB { a: 0, b: 2 });
    for i in 1..5u64 { va.push(PodA { a: i, b: 1 }); vb.push(PodB { a: i, b: 2 }); }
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
                let mut sc = Scan::new(u, d, n, &mut stack);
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
                let mut sc = Scan::new(u, d, 1, &mut stack);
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
        assert_eq!(x.usage("volatile"), vec![Nominal], "volatile access reads primitive representation");
        let parametric = ["with_closure", "closure_layout", "inline_layout", "borrowed", "deref_vec", "clone_handle", "pass"];
        let summaries = parametric.map(|name| crate::owner::call(crate::owner::Class::Program, || (name, param_summary(&x.u, x.def(name)))));
        assert!(summaries.iter().all(|(_, s)| s.shareable && s.params[0] < Nominal), "{summaries:?}");
        assert_eq!(x.usage("borrowed"), vec![LayoutNoDrop], "a borrowed element is never dropped");
        for (f, why) in [("named", "type_name"), ("traited", "a trait method"), ("projected", "an associated type projection"),
                         ("to_dyn", "a ToDyn coercion"), ("reified", "a reified fn pointer"), ("closure_named", "a closure observing T"),
                         ("closure_ptr", "a reified closure"), ("cast", "an explicit function address"),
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
    fn recursive_callee_scanned_once_per_caller() {
        isolated_test!(recursive_callee_scanned_once_per_caller);
        let x = Fixture::new("repeated");
        let (caller, poly) = (x.def("repeated"), x.def("poly"));
        crate::owner::call(crate::owner::Class::Program, || {
            let mut many = SummaryStack::default();
            let s = summary_at(&x.u, caller, &mut many);
            use ParamUsage::*;
            assert_eq!(s.params[..], [Nominal, Nominal, Phantom], "apply the summary to both argument lists");
            assert!(s.dep_defs.contains(&poly));
            assert!(x.u.param_summaries.get(&poly).is_none(), "a recursive callee's partial summary is local");
            let mut one = SummaryStack::default();
            summary_at(&x.u, poly, &mut one);
            assert!(one.cuts > 0);
            assert_eq!(many.cuts, one.cuts, "repeated uses must not multiply recursive scans");
            let mut stack = SummaryStack::default();
            let mut sc = Scan::new(&x.u, caller, 3, &mut stack);
            sc.usage.fill(Nominal);
            sc.callee(poly, &[x.u.tcx.tys.intern(TyKind::Param(0))]);
            assert_eq!(stack.cuts, 0, "a saturated summary needs no further scans");
        });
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
        assert_eq!(sh(x.ty("Word"), nd), sh(tys.u64_, nd), "a plain newtype has its scalar's ABI");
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
        let slots = x.u.fns.len();
        assert_eq!(sh(a, wd), sh(b, wd), "two structs that drop alike share their drop plan");
        assert!(matches!(sh(a, wd).canon_drop_slot, CanonDropSlot::Plan(_) | CanonDropSlot::Key(_)), "a drop is named");
        assert_ne!(sh(a, wd), sh(c, wd), "another drop plan, another shape");
        assert_eq!(sh(a, nd).canon_drop_slot, CanonDropSlot::None, "below LayoutWithDrop the drop is not part of the shape");
        assert_ne!(sh(x.ty("DropA"), wd), sh(x.ty("DropB"), wd), "distinct user drop code stays distinct");
        assert_eq!(slots, x.u.fns.len(), "asking about a drop never creates an executable slot");
        // unsized or open types have none
        assert!(x.shape(tys.str_, nd).is_none(), "str is unsized");
        assert!(x.shape(tys.intern(TyKind::Param(0)), nd).is_none(), "a parameter is open");
        std::mem::forget(x.u);
    }

    #[test]
    fn erased_type_preserves_abi_and_drop_glue() {
        isolated_test!(erased_type_preserves_abi_and_drop_glue);
        let x = Fixture::new("erased-abi");
        let u = &x.u;
        let tys = &u.tcx.tys;
        let r = |m, t| tys.intern(TyKind::Ref(m, t, crate::types::RegionId::ERASED));
        let cell = x.adt(u.core_path(&["cell", "Cell"]).unwrap(), &[tys.u64_]);
        let pair = tys.intern(TyKind::Tuple(tys.mk_list(&[r(true, tys.u32_), r(false, tys.u64_)])));
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        crate::owner::call(crate::owner::Class::Program, || {
            let ct = u.fns.len();
            for ty in [tys.unit, tys.u64_, tys.prim(Prim::I128), tys.prim(Prim::F32), pair, cell, r(false, cell),
                r(true, x.ty("PinMe")), r(false, tys.intern(TyKind::Slice(tys.u32_))), x.ty("BigStruct64"),
                x.ty("WidgetA"), x.ty("DropA"), x.ty("StructWithDropA"), x.ty("StructWithDropC")] {
                let wd = ParamUsage::LayoutWithDrop;
                let sh = canonical_shape(u, ty, wd).unwrap();
                let t = sh.clone().intern(u).unwrap();
                assert!(matches!(tys.kind(t), TyKind::Shape(_)));
                assert_eq!(canonical_shape(u, t, wd), Some(sh));
                let a = u.layout_of(ty);
                let b = u.layout_of(t);
                assert_eq!((a.size, a.align, &a.leaves, a.niche, a.uninhabited), (b.size, b.align, &b.leaves, b.niche, b.uninhabited));
                assert_eq!(u.is_copy(t), u.is_copy(ty));
                assert_eq!(u.is_unpin(t), u.is_unpin(ty));
                assert_eq!(u.tcx.is_freeze(&u.prog, env, t), u.tcx.is_freeze(&u.prog, env, ty));
                assert_eq!(u.needs_drop_glue(t), u.needs_drop_glue(ty));
                assert_eq!(u.drop_may_unwind(t), u.drop_may_unwind(ty));
                let drop_key = |ty| super::super::drop_plan::canonicalize_drop_glue(u, ty);
                assert_eq!(drop_key(t), drop_key(ty));
                super::super::drop_plan::verify_ty(u, t).unwrap();
                let attrs = |arg| with_type_lcx(u, |l| {
                    let _ = l.abi_param(arg);
                    (l.f.params.iter().map(|p| p.key()).collect::<Vec<_>>(), l.f.vregs.iter().map(|v| v.bits()).collect::<Vec<_>>(), l.f.derefs().collect::<Vec<_>>())
                }).unwrap();
                assert_eq!(attrs(t), attrs(ty), "{}", crate::syms::stable_ty(u, ty));
            }
            assert_eq!(u.fns.len(), ct);
        });
        std::mem::forget(x.u);
    }

    /// An array nested past the walk's depth limit still answers for its elements: `alias_prone`
    /// counts on a pointer in it being seen.
    #[test]
    fn deep_arrays_may_hold_pointers() {
        isolated_test!(deep_arrays_may_hold_pointers);
        let x = Fixture::new("deep-arrays");
        let u = &x.u;
        let tys = &u.tcx.tys;
        let r = |m| tys.intern(TyKind::Ref(m, tys.u64_, crate::types::RegionId::ERASED));
        let one = tys.const_usize(1);
        let pointers = [r(true), r(false), x.adt(x.def("R"), &[])];
        // (what differs is asserted here: a panic on the owner thread loses its message)
        let wrong = crate::owner::call(crate::owner::Class::Program, || {
            let mut wrong = Vec::new();
            for depth in 0..8 {
                let arrays = |t| (0..depth).fold(t, |t, _| tys.intern(TyKind::Array(t, one)));
                let tuples = |t| (0..depth).fold(t, |t, _| tys.intern(TyKind::Tuple(tys.mk_list(&[t]))));
                for (t, want) in pointers.map(|p| (p, true)).into_iter().chain([(tys.u64_, false)]) {
                    for t in [arrays(t), tuples(arrays(t))] {
                        if with_type_lcx(u, |l| l.may_hold_pointer(t, 0)) != Some(want) {
                            wrong.push(format!("{}: not {want}", crate::syms::stable_ty(u, t)));
                        }
                    }
                }
            }
            wrong
        });
        assert!(wrong.is_empty(), "{wrong:#?}");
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
    fn direct_shapes_precede_slot_creation() {
        isolated_test!(direct_shapes_precede_slot_creation);
        let mut x = Fixture::new("direct");
        let out = run_fn(&mut x, "direct");
        assert_eq!(out, [32, 32, 32, 32, 14, 1, 33, "shape::PodA".len() * 1000 + "shape::PodB".len()]);
        let keys = |name| {
            let def = x.def(name);
            x.u.fns.iter().filter_map(|f| match f.key() {
                FnKey::Inst(d, args) if *d == def => Some(args[0]),
                _ => None,
            }).collect::<Vec<_>>()
        };
        for name in ["layout_only", "with_closure", "closure_layout", "inline_layout"] {
            let ts = keys(name);
            assert!(matches!(&ts[..], [t] if matches!(x.u.tcx.tys.kind(*t), TyKind::Shape(_))), "{name}: {ts:?}");
        }
        let unused = keys("unused");
        assert_eq!(unused.len(), 3, "one direct slot and two reified thunks: {unused:?}");
        for name in ["PodA", "PodB"] { assert!(unused.contains(&x.ty(name))); }
        assert_eq!(keys("named").len(), 2);
        assert_eq!(keys("cast").len(), 2);
        for name in ["pair_size", "size_only"] {
            let ts = keys(name);
            assert_eq!(ts.len(), 2, "beside a type with no shape, the other argument keeps its own: {ts:?}");
        }
        assert!(stats().2 >= 8 && stats().3 == 0, "verified all direct edges: {:?}", stats());
        std::mem::forget(x.u);
    }

    /// Work on the cache takes it out of the unit for a moment: a call lowered then, or on a helper,
    /// still gets the key the cache can store.
    #[test]
    fn direct_shapes_stay_off_while_the_cache_is_out() {
        isolated_test!(direct_shapes_stay_off_while_the_cache_is_out);
        let own = |f: &mut (dyn FnMut() -> bool + Send)| crate::owner::call(crate::owner::Class::Program, f);
        let x = Fixture::new("uncached");
        assert!(!stores_no_code(&x.u), "a helper does not decide");
        assert!(own(&mut || stores_no_code(&x.u)) && stores_no_code(&x.u));
        std::mem::forget(x.u);
        let mut x = Fixture::new("cached");
        let dir = std::env::temp_dir().join(format!("relax-shape-cache-out-{}", std::process::id()));
        let cache = crate::cache::tests::open_test_cache(&x.u, &dir);
        x.u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        assert!(!own(&mut || stores_no_code(&x.u)));
        let out = x.u.cache.take();
        assert!(!own(&mut || stores_no_code(&x.u)) && !stores_no_code(&x.u));
        x.u.cache = out;
        std::mem::forget(x.u);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shape_pool_sharing_and_verify_oracle() {
        isolated_test!(shape_pool_sharing_and_verify_oracle);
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
        // its exemplar's code, or while the exemplar's word is something else, the
        // exemplar's thunk (Unit::alias_word)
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
        let mut x = Fixture::new("guards");
        for path in [&["cell", "Ref"][..], &["cell", "RefMut"], &["rc", "Weak"], &["vec", "Vec"]] {
            assert!(x.drop_usage(path) >= ParamUsage::LayoutNoDrop, "{path:?}: a drop of it reads T's layout (its unwinding follows T)");
        }
        let nd = ParamUsage::LayoutNoDrop;
        let flags = |t: TyId| x.shape(t, nd).unwrap().abi.flags;
        assert_eq!(flags(x.ty("PodA")) & SHAPE_DROP_MAY_UNWIND, 0, "PodA's drop cannot unwind");
        assert_ne!(flags(x.ty("DropA")) & SHAPE_DROP_MAY_UNWIND, 0, "DropA's drop may unwind");
        let vec = |a: TyId| x.adt(x.u.core_path(&["vec", "Vec"]).unwrap(), &[x.ty("PodA"), a]);
        assert_eq!(flags(vec(x.global())) & SHAPE_DROP_MAY_UNWIND, 0, "Global frees a Vec without a panic");
        assert_ne!(flags(vec(x.ty("PodB"))) & SHAPE_DROP_MAY_UNWIND, 0, "another allocator's `deallocate` is not std's");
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
            // A track_caller function pointer is a reify shim. Its direct call
            // and the source calls should already have used one physical slot.
            let ids: Vec<_> = x.u.fns.iter().enumerate().filter_map(|(i, f)| {
                matches!(f.key(), FnKey::Inst(k, _) if *k == d).then_some(i as u32)
            }).collect();
            assert_eq!(ids.len(), 1, "{m}: {ids:?}");
            let phys = ids[0];
            assert!(x.u.fns[phys as usize].is_compiled());
            // Also demand the two independent nominal slots, as a stored link
            // can. The same proof must still let both borrow that single body.
            let (a, b) = (slot("PodA"), slot("PodB"));
            for id in [a, b] {
                assert_ne!(unsafe { crate::jit::compile_slot(&mut *x.u, id) }, 0);
                assert_eq!(x.u.resolve_alias(id), phys);
            }
            assert_eq!(x.u.resolve_alias(a), x.u.resolve_alias(b), "Vec<PodA>::{m} and Vec<PodB>::{m} run one code, verified");
        }
        let proof = |name| crate::owner::call(crate::owner::Class::Program, || {
            verified_shape(&x.u, shape_key_of(&x.u, x.def("drops"), &[x.ty(name)]).unwrap(), None)
        });
        assert_ne!(proof("DropA"), proof("DropB"), "same layout, different destructor");
        let (_, _, verified, mismatches) = stats();
        assert!(verified >= 1, "aliases were verified: {:?}", stats());
        assert_eq!(mismatches, 0, "the verifier found no difference");
        std::mem::forget(x.u);
    }

    #[test]
    fn nested_and_slice_glue_preserve_element_drop_and_layout() {
        isolated_test!(nested_and_slice_glue_preserve_element_drop_and_layout);
        let x = Fixture::new("nested-glue");
        let u = &x.u;
        crate::owner::call(crate::owner::Class::Program, || {
            let map = u.core_path(&["collections", "btree_map", "BTreeMap"]).unwrap();
            let set = u.core_path(&["collections", "btree_set", "BTreeSet"]).unwrap();
            let proof = |t| callee_equiv(u, u32::MAX, u.fn_id(FnKey::Glue(GLUE_DROP, t)));
            let nested = |name: &str| proof(x.adt(map, &[x.ty("PodA"), x.adt(set, &[x.ty(name)])]));
            let slice = |name: &str| proof(u.tcx.tys.intern(TyKind::Slice(x.ty(name))));
            for glue in [&nested as &dyn Fn(&str) -> CalleeEquiv, &slice] {
                assert_eq!(glue("PodA"), glue("PodB"));
                assert_ne!(glue("PodA"), glue("BigStruct64"));
                assert_ne!(glue("DropA"), glue("DropB"));
            }
        });
        std::mem::forget(x.u);
    }

    /// The drop of a watched type's `Vec` is its own glue, that of its shape's a plan: one code.
    #[test]
    fn shape_watched_vec_drop_compares_by_its_fold() {
        isolated_test!(shape_watched_vec_drop_compares_by_its_fold);
        let x = Fixture::new("watched-vec");
        crate::layout::LIVE_SESSION.store(true, Ordering::Relaxed);
        let u = &*x.u;
        let drop_of = |t: TyId| {
            let v = x.adt(u.core_path(&["vec", "Vec"]).unwrap(), &[t, x.global()]);
            crate::owner::call(crate::owner::Class::Program, || {
                let key = super::super::drop_plan::canonicalize_drop_glue(u, v);
                (matches!(key, FnKey::Glue(GLUE_DROP, _)), callee_equiv(u, u32::MAX, u.fn_id(key)))
            })
        };
        let shape = |t: TyId, usage| crate::owner::call(crate::owner::Class::Program, || erased_arg(u, t, usage).unwrap());
        let (a, b) = (x.ty("PodA"), x.ty("BigStruct64"));
        let (own, nominal) = drop_of(a);
        let (own_shaped, shaped) = drop_of(shape(a, ParamUsage::LayoutNoDrop));
        assert!(own && !own_shaped, "the watched type keeps its glue, its shape folds to a plan");
        assert_eq!(nominal, shaped);
        assert_ne!(nominal, drop_of(shape(b, ParamUsage::LayoutNoDrop)).1, "another size frees another block");
        assert_ne!(nominal, drop_of(x.ty("DropA")).1, "elements that drop");
        assert_ne!(drop_of(x.ty("DropA")).1, drop_of(x.ty("DropB")).1, "elements with other destructors");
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
            g.blocks.at_mut(0).insert(0, Inst::Addr(v, s), 0);
            g
        };
        assert!(verify_shape_rir_eq(u, a, &with(p1), a, &with(p2)).is_ok(), "promoted constants of equal bytes are one value");
        assert!(verify_shape_rir_eq(u, a, &with(p1), a, &with(p3)).is_err(), "promoted constants of other bytes differ");
        let off = Sym { id: p2.id, off: 8 };
        assert!(verify_shape_rir_eq(u, a, &with(p1), a, &with(off)).is_err(), "another offset into it differs");
        std::mem::forget(x.u);
    }
}
