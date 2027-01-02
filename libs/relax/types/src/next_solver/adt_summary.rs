//! Region-independent proofs for ground marker-trait goals. Depths are in
//! SearchGraph edges, including edges hidden inside a nominal type's summary.
use super::{eval_ctxt, ClauseKind, ClausePolarity, GenericArg, ParamEnvId, PredicateKind};
use crate::consts::{Const, ConstKind};
use crate::fxhash::HashMap;
use crate::lang_items::LangItem;
use crate::program::{DefId, Program};
use crate::tcx::{Tcx, TypingMode};
use crate::types::{RegionKind, TyId, TyKind, TypeFlags};
use std::cell::Cell;
use std::sync::Arc;

pub const MAX_SUMMARY_DEPTH: u16 = 512;
type Dependency = (u16, DefId, u16);

#[derive(Clone, Debug, Default)]
pub enum ParamRule {
    AlwaysTrue { base_depth: u16 },
    AlwaysFalse,
    Deps { base_depth: u16, deps: Arc<[Dependency]> },
    #[default]
    Fallback,
}

pub(super) type CachedSummary = (ParamRule, crate::type_queries::Misses, crate::query::DepNodeIndex);

thread_local! {
    static IN_SOLVER_VERIFY: Cell<bool> = const { Cell::new(false) };
}
pub(super) fn in_verifier() -> bool { IN_SOLVER_VERIFY.get() }
pub(super) fn with_verifier(f: impl FnOnce()) {
    struct Restore;
    impl Drop for Restore { fn drop(&mut self) { IN_SOLVER_VERIFY.set(false); } }
    assert!(!IN_SOLVER_VERIFY.replace(true));
    let _guard = Restore;
    f();
}

pub(super) fn eligible_env(tcx: &Tcx, mode: TypingMode, env: ParamEnvId) -> bool {
    !mode.is_coherence() && !matches!(mode, TypingMode::Reflection)
        && (env == ParamEnvId::EMPTY || tcx.param_env_meta(env).0 & ParamEnvId::ENV_GROUND_SAFE != 0)
}

fn ground(tcx: &Tcx, ty: TyId) -> bool {
    !tcx.tys.flags(ty).intersects(TypeFlags::HAS_ANY_INFER | TypeFlags::HAS_ALIAS |
        TypeFlags::HAS_TY_OPAQUE | TypeFlags::HAS_PARAM | TypeFlags::HAS_BOUND_VARS |
        TypeFlags::HAS_ERROR | TypeFlags::HAS_PLACEHOLDER)
}

#[derive(Clone, Copy)]
struct Context<'a> {
    tcx: &'a Tcx,
    prog: &'a Program,
    record: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Failure { Unsupported, Negative, TooDeep }
type Proof<T> = Result<T, Failure>;
use Failure::{Negative, TooDeep, Unsupported};

/// Compact type/const positions in a constructor. References also have a
/// lifetime, checked separately when matching an impl binder.
fn arg_at(tcx: &Tcx, ty: TyId, pos: usize) -> Option<GenericArg> {
    let tys = &tcx.tys;
    match *tys.kind(ty) {
        TyKind::Adt(_, args, _) => Some(match *tys.kind(*tys.list(args).get(pos)?) {
            TyKind::Const(c) => GenericArg::Const(c),
            _ => GenericArg::Type(tys.list(args)[pos]),
        }),
        TyKind::Array(t, _) | TyKind::Slice(t) | TyKind::Ref(_, t, _) | TyKind::Ptr(_, t) if pos == 0 => Some(GenericArg::Type(t)),
        TyKind::Array(_, c) if pos == 1 => Some(GenericArg::Const(c)),
        _ => None,
    }
}

impl Context<'_> {
    fn tracked(self, tr: DefId) -> bool {
        matches!(self.tcx.lang_items.by_def.get(&tr), Some(LangItem::Copy | LangItem::TrivialClone))
            || self.tcx.trait_is_auto(self.prog, tr)
    }

    fn read(self, def: DefId) -> Proof<()> {
        if self.record { self.tcx.queries.read_def_declarations(self.prog, def).map_err(|_| Unsupported)?; }
        Ok(())
    }

    /// The same simplified heads that suppress structural assembly. A
    /// blanket, specialized head, or ambiguous impl set stays with the solver.
    /// (the impl and whether it is negative)
    fn explicit_impl(self, ty: TyId, tr: DefId) -> Proof<Option<(DefId, bool)>> {
        self.tcx.trait_dispatch.unique_explicit_impl_for_summary(self.tcx, self.prog, tr, ty).map_err(|()| Unsupported)
    }

    /// For a symbolic const we can defer the check to the summary's caller
    /// exactly when its declaration requires the same ground type.
    fn const_has_type(self, c: Const, expected: TyId, owner: Option<DefId>) -> bool {
        let tys = &self.tcx.tys;
        if !ground(self.tcx, expected) { return false; }
        match tys.const_kind(c) {
            ConstKind::Value(v) => v.ty == expected,
            ConstKind::Param(_) => owner.is_some_and(|d| self.tcx.own_clauses_of(self.prog, d).iter().any(|p|
                matches!(p.kind, PredicateKind::Clause(ClauseKind::ConstArgHasType(k, t)) if k == c && t == expected))),
            _ => false,
        }
    }

    fn valid_const_args(self, def: DefId, ty: TyId, owner: Option<DefId>) -> bool {
        let Some(adt) = self.tcx.adts.get(&def) else { return false };
        if adt.generic_indices().consts.is_empty() { return true; }
        self.tcx.own_clauses_of(self.prog, def).iter().all(|p| {
            let PredicateKind::Clause(ClauseKind::ConstArgHasType(k, expected)) = p.kind else { return true };
            let ConstKind::Param(k) = self.tcx.tys.const_kind(k) else { return false };
            matches!(arg_at(self.tcx, ty, k.index as usize), Some(GenericArg::Const(c)) if self.const_has_type(c, expected, owner))
        })
    }

    fn impl_depth(self, (imp, negative): (DefId, bool), ty: TyId, owner: Option<DefId>,
        mut child: impl FnMut(TyId, DefId, bool) -> Proof<u16>) -> Proof<u16> {
        let tcx = self.tcx;
        let tys = &tcx.tys;
        self.read(imp)?;
        let head = tcx.impl_self(self.prog, imp).expect("collected impl");
        let indices = tcx.generic_indices_of(self.prog, imp);
        if tys.list(tcx.identity_impl_trait_ref(self.prog, imp).args).len() != 1
            || !tcx.impl_super_outlives(self.prog, imp).is_empty() { return Err(Unsupported); }
        let regions = match tys.kind(head) {
            TyKind::Adt(_, _, rs) => tys.region_args(*rs),
            TyKind::Ref(_, _, r) => std::slice::from_ref(r),
            TyKind::Array(..) | TyKind::Ptr(..) | TyKind::Slice(..) => &[],
            _ if head == ty => &[],
            _ => return Err(Unsupported),
        };
        if regions.len() != indices.lifetimes.len() || !indices.lifetimes.iter().all(|i|
            regions.iter().filter(|&&r| tys.region_kind(r) == RegionKind::ReEarlyParam(*i)).count() == 1) {
            return Err(Unsupported);
        }
        let n = indices.types_consts.len();
        if arg_at(tcx, head, n).is_some() { return Err(Unsupported); }
        let mut positions = vec![None; n];
        for pos in 0..n {
            let (idx, is_const) = match arg_at(tcx, head, pos).ok_or(Unsupported)? {
                GenericArg::Type(t) => match tys.kind(t) { TyKind::Param(k) => (*k, false), _ => return Err(Unsupported) },
                GenericArg::Const(c) => match tys.const_kind(c) { ConstKind::Param(k) => (k.index, true), _ => return Err(Unsupported) },
                _ => return Err(Unsupported),
            };
            let k = idx as usize;
            if k >= n || indices.consts.contains(&indices.types_consts[k]) != is_const || positions[k].replace(pos).is_some() {
                return Err(Unsupported);
            }
        }
        let clauses = tcx.clauses_of(self.prog, imp);
        if negative {
            return Err(if clauses.is_empty() { Negative } else { Unsupported });
        }
        let mapped = |k: u32| arg_at(tcx, ty, (*positions.get(k as usize)?)?);
        let mut depth = 0;
        for p in clauses {
            if !p.bound_vars.is_empty() { return Err(Unsupported); }
            match p.kind {
                PredicateKind::Clause(ClauseKind::Trait(c)) if c.polarity == ClausePolarity::Positive => {
                    let [GenericArg::Type(t)] = tys.list(c.trait_ref.args) else { return Err(Unsupported) };
                    let TyKind::Param(k) = *tys.kind(*t) else { return Err(Unsupported) };
                    let Some(GenericArg::Type(actual)) = mapped(k) else { return Err(Unsupported) };
                    let tr = c.trait_ref.def_id;
                    self.read(tr)?;
                    let d = match tcx.lang_items.by_def.get(&tr) {
                        Some(LangItem::PointeeSized) => 0,
                        Some(LangItem::MetaSized | LangItem::Sized) => child(actual, tr, false)?,
                        _ if self.tracked(tr) => child(actual, tr, false)?,
                        _ => return Err(Unsupported),
                    };
                    depth = depth.max(d + 1);
                }
                PredicateKind::Clause(ClauseKind::ConstArgHasType(c, t)) => {
                    let ConstKind::Param(k) = tys.const_kind(c) else { return Err(Unsupported) };
                    let Some(GenericArg::Const(c)) = mapped(k.index) else { return Err(Unsupported) };
                    if !self.const_has_type(c, t, owner) { return Err(Unsupported); }
                    depth = depth.max(1);
                }
                _ => return Err(Unsupported),
            }
        }
        Ok(depth)
    }

    /// One solver candidate. Each child is reached through exactly one edge.
    fn expand(self, ty: TyId, tr: DefId, owner: Option<DefId>,
        mut child: impl FnMut(TyId, DefId, bool) -> Proof<u16>) -> Proof<u16> {
        let tcx = self.tcx;
        self.read(tr)?;
        let kind = *tcx.tys.kind(ty);
        if let TyKind::Adt(def, ..) = kind { self.read(def)?; }
        if matches!(kind, TyKind::Foreign(_) | TyKind::Const(_) | TyKind::Alias(..) | TyKind::Closure(..)
            | TyKind::Dyn(..) | TyKind::Error | TyKind::Bound(..) | TyKind::Placeholder(_) | TyKind::Infer(_)
            | TyKind::IntVar(_) | TyKind::FloatVar(_) | TyKind::Param(_)) { return Err(Unsupported); }
        let auto = self.tcx.trait_is_auto(self.prog, tr);
        if let Some(imp) = self.explicit_impl(ty, tr)? {
            return self.impl_depth(imp, ty, owner, child);
        }
        match kind {
            TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never if auto => Ok(0),
            TyKind::FnDef(..) | TyKind::FnPtr(..) => Ok(0),
            TyKind::Tuple(ts) => {
                let mut d = 0;
                for &t in tcx.tys.list(ts) { d = d.max(1 + child(t, tr, auto)?); }
                Ok(d)
            }
            TyKind::Str if auto => {
                let slice = tcx.tys.intern(TyKind::Slice(tcx.tys.u8_));
                if self.explicit_impl(slice, tr)?.is_some() || self.explicit_impl(tcx.tys.u8_, tr)?.is_some() {
                    return Err(Unsupported);
                }
                Ok(2)
            }
            TyKind::Array(t, _) | TyKind::Slice(t) | TyKind::Ref(_, t, _) | TyKind::Ptr(_, t) if auto =>
                Ok(1 + child(t, tr, true)?),
            TyKind::Adt(def, args, rs) if auto => {
                let adt = tcx.adts.get(&def).ok_or(Unsupported)?;
                let args = tcx.tys.list(args);
                if adt.is_phantom_data() { return Ok(1 + child(*args.first().ok_or(Unsupported)?, tr, true)?); }
                let full = tcx.complete_args(self.prog, def, args, rs);
                let mut d = 0;
                for v in &adt.variants {
                    for field in &v.fields {
                        let t = tcx.instantiate_ty(self.prog, def, &full, field.ty);
                        d = d.max(1 + child(t, tr, true)?);
                    }
                }
                Ok(d)
            }
            _ => Err(Unsupported),
        }
    }
}

#[derive(Default)]
struct RuleBuilder { base: u16, deps: Vec<Dependency> }
impl RuleBuilder {
    fn merge(&mut self, rule: &ParamRule, edge: u16) -> Proof<u16> {
        let (base, deps) = match rule {
            ParamRule::AlwaysTrue { base_depth } => (*base_depth, &[][..]),
            ParamRule::Deps { base_depth, deps } => (*base_depth, &**deps),
            ParamRule::AlwaysFalse => return Err(Negative),
            ParamRule::Fallback => return Err(Unsupported),
        };
        self.base = self.base.max(edge + base);
        for &(param, tr, d) in deps {
            let d = d + edge;
            if d > MAX_SUMMARY_DEPTH { return Err(TooDeep); }
            match self.deps.iter_mut().find(|(k, t, _)| *k == param && *t == tr) {
                Some(dep) => dep.2 = dep.2.max(d),
                None => self.deps.push((param, tr, d)),
            }
        }
        Ok(base)
    }
    fn finish(self, depth: u16) -> Proof<ParamRule> {
        let base_depth = self.base.max(depth);
        if base_depth > MAX_SUMMARY_DEPTH { return Err(TooDeep); }
        Ok(if self.deps.is_empty() { ParamRule::AlwaysTrue { base_depth } }
            else { ParamRule::Deps { base_depth, deps: self.deps.into() } })
    }
}

struct Frame {
    key: (TyId, DefId),
    structural: u16,
    min_cycle_idx: usize,
}

struct SummaryBuilder<'a> {
    cx: Context<'a>,
    owner: DefId,
    stack: Vec<Frame>,
    completed: HashMap<(TyId, DefId), ParamRule>,
}

impl SummaryBuilder<'_> {
    fn node(&mut self, ty: TyId, tr: DefId, structural: u16) -> Proof<ParamRule> {
        let cx = self.cx;
        let tys = &cx.tcx.tys;
        // A field may hide a projection even when the enclosing ADT has no
        // generic arguments. add_goal normalizes the entire field predicate
        // before selecting its candidate, including unused phantom arguments.
        if tys.flags(ty).intersects(TypeFlags::HAS_ALIAS | TypeFlags::HAS_TY_OPAQUE |
            TypeFlags::HAS_ANY_INFER | TypeFlags::HAS_ERROR | TypeFlags::HAS_PLACEHOLDER |
            TypeFlags::HAS_BOUND_VARS) { return Err(Unsupported); }
        if let TyKind::Param(k) = *tys.kind(ty) {
            return Ok(ParamRule::Deps { base_depth: 0, deps: Arc::from([(u16::try_from(k).map_err(|_| Unsupported)?, tr, 0)]) });
        }
        if let Some(lang @ (LangItem::Sized | LangItem::MetaSized)) = cx.tcx.lang_items.by_def.get(&tr) {
            if !ground(cx.tcx, ty) || !eval_ctxt::fast_path::trivial_sizedness(cx.tcx, cx.prog, ty, *lang == LangItem::MetaSized) {
                return Err(Unsupported);
            }
            return Ok(ParamRule::AlwaysTrue { base_depth: 0 });
        }
        let key = (ty, tr);
        if let Some(head) = self.stack.iter().position(|f| f.key == key) {
            let productive = structural > self.stack[head].structural && cx.tcx.trait_is_auto(cx.prog, tr);
            let parent = self.stack.last_mut().unwrap();
            parent.min_cycle_idx = parent.min_cycle_idx.min(head);
            return if productive { Ok(ParamRule::AlwaysTrue { base_depth: 0 }) } else { Err(Unsupported) };
        }
        let index = self.stack.len();
        if index > usize::from(MAX_SUMMARY_DEPTH) { return Err(TooDeep); }
        // A ground (parameterless) nested ADT is also in its own identity
        // binder. Its anonymous task can be shared with a later root query.
        let cache_key = match *tys.kind(ty) {
            TyKind::Adt(def, args, rs) if index == 0 ||
                (tys.list(args).is_empty() && tys.region_args(rs).is_empty()) => Some((def, tr)),
            _ => None,
        };
        if let Some(key) = cache_key {
            if let Some(rule) = cx.cached(key) { return Ok(rule); }
        } else if let Some(rule) = self.completed.get(&key) { return Ok(rule.clone()); }
        self.stack.push(Frame { key, structural, min_cycle_idx: usize::MAX });
        // Local memo hits replay no dep-node. Keep them inside the task
        // which recorded the original declaration and deferred-name reads.
        let outer_memo = (cache_key.is_some() && cx.record).then(|| std::mem::take(&mut self.completed));
        let mut compute = || crate::stack::ensure_sufficient_stack(|| {
            let mut out = RuleBuilder::default();
            let base = cx.expand(ty, tr, Some(self.owner), |t, tr, structural_edge| {
                out.merge(&self.node(t, tr, structural + u16::from(structural_edge))?, 1)
            })?;
            out.finish(base)
        });
        let (result, task) = if cache_key.is_some() && cx.record {
            let ((r, misses), node) = cx.tcx.queries.engine.with_anon_task(&mut || crate::type_queries::with_misses(&mut compute));
            (r, Some((misses, node)))
        } else { (compute(), None) };
        if let Some(outer) = outer_memo { self.completed = outer; }
        let frame = self.stack.pop().unwrap();
        if let Some(p) = self.stack.last_mut() { p.min_cycle_idx = p.min_cycle_idx.min(frame.min_cycle_idx); }
        let rule = match result {
            Ok(r) => r,
            Err(Negative) => ParamRule::AlwaysFalse,
            Err(Unsupported) => ParamRule::Fallback,
            Err(TooDeep) => return Err(TooDeep),
        };
        if frame.min_cycle_idx >= index {
            self.completed.insert(key, rule.clone());
            if let (Some(k), Some((misses, node))) = (cache_key, task) {
                cx.tcx.queries.solver.adt_trait_summaries.insert(k, (rule.clone(), misses, node));
            }
        }
        Ok(rule)
    }
}

impl Context<'_> {
    fn cached(self, key: (DefId, DefId)) -> Option<ParamRule> {
        let (rule, misses, node) = self.tcx.queries.solver.adt_trait_summaries.get(&key)?;
        if self.record {
            if let Some(misses) = &misses { crate::program::note_misses(misses); }
            self.tcx.queries.engine.read_index(node);
        }
        Some(rule)
    }

    fn summary(self, def: DefId, tr: DefId) -> Proof<ParamRule> {
        if let Some(rule) = self.cached((def, tr)) { return Ok(rule); }
        let adt = self.tcx.adts.get(&def).ok_or(Unsupported)?;
        let tys = &self.tcx.tys;
        let ty = tys.intern(TyKind::Adt(def, tys.mk_list(&adt.generic_indices().identity_types_consts(tys)), adt.region_params));
        SummaryBuilder { cx: self, owner: def, stack: Vec::new(), completed: Default::default() }.node(ty, tr, 0)
    }
}

type Key = (TyId, DefId);
#[derive(Default)]
struct Memo {
    small: [Option<(Key, u16)>; 8],
    spill: Option<HashMap<Key, u16>>,
}
impl Memo {
    fn get(&self, key: Key) -> Option<u16> {
        if let Some(map) = &self.spill { return map.get(&key).copied(); }
        self.small.iter().flatten().find(|(k, _)| *k == key).map(|p| p.1)
    }
    fn insert(&mut self, key: Key, depth: u16) {
        if self.spill.is_none() {
            if let Some(slot) = self.small.iter_mut().find(|s| s.is_none()) {
                *slot = Some((key, depth));
                return;
            }
        }
        self.spill.get_or_insert_with(|| self.small.iter().flatten().copied().collect()).insert(key, depth);
    }
}

fn evaluate(cx: Context<'_>, memo: &mut Memo, ty: TyId, tr: DefId, remaining: u16) -> Proof<u16> {
    let key = (ty, tr);
    let tcx = cx.tcx;
    let depth = if let Some(d) = memo.get(key) { d } else {
        let d = crate::stack::ensure_sufficient_stack(|| {
            if let Some(lang @ (LangItem::Sized | LangItem::MetaSized)) = tcx.lang_items.by_def.get(&tr) {
                cx.read(tr)?;
                return if eval_ctxt::fast_path::trivial_sizedness(tcx, cx.prog, ty, *lang == LangItem::MetaSized) { Ok(0) } else { Err(Unsupported) };
            }
            if let TyKind::Adt(def, args, _) = *tcx.tys.kind(ty) {
                if !cx.valid_const_args(def, ty, None) { return Err(Unsupported); }
                return match cx.summary(def, tr)? {
                    ParamRule::AlwaysTrue { base_depth } => Ok(base_depth),
                    ParamRule::AlwaysFalse => Err(Negative),
                    ParamRule::Fallback => Err(Unsupported),
                    ParamRule::Deps { base_depth, deps } => {
                        if base_depth > remaining { return Err(TooDeep); }
                        let mut d = base_depth;
                        for &(pos, tr, edge) in &*deps {
                            let arg = *tcx.tys.list(args).get(usize::from(pos)).ok_or(Unsupported)?;
                            let budget = remaining.checked_sub(edge).ok_or(TooDeep)?;
                            d = d.max(edge + evaluate(cx, memo, arg, tr, budget)?);
                        }
                        Ok(d)
                    }
                };
            }
            cx.expand(ty, tr, None, |t, tr, _| evaluate(cx, memo, t, tr, remaining.checked_sub(1).ok_or(TooDeep)?))
        })?;
        memo.insert(key, d);
        d
    };
    if depth <= remaining { Ok(depth) } else { Err(TooDeep) }
}

pub(super) fn adt_trait_fast_eval(tcx: &Tcx, prog: &Program, tr: DefId, ty: TyId, depth_budget: usize, record_deps: bool) -> Option<usize> {
    let cx = Context { tcx, prog, record: record_deps };
    if tcx.codedb.is_some() || in_verifier() || !ground(tcx, ty) || tcx.is_coroutine(ty) || !cx.tracked(tr) { return None; }
    let limit = depth_budget.min(usize::from(MAX_SUMMARY_DEPTH)) as u16;
    evaluate(cx, &mut Memo::default(), ty, tr, limit).ok().map(usize::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infer::InferCtxt;
    use crate::mir::build::pattern::tests::{named, program};
    use crate::next_solver::{collect, Goal};
    use crate::tcx::RecursionLimit;
    use crate::types::RegionArgsId;

    fn adt(tcx: &Tcx, def: DefId, args: &[TyId]) -> TyId {
        tcx.tys.intern(TyKind::Adt(def, tcx.tys.mk_list(args), RegionArgsId::EMPTY))
    }

    fn wrap(tcx: &Tcx, def: DefId, inner: TyId, n: usize) -> TyId {
        (0..n).fold(inner, |ty, _| adt(tcx, def, &[ty]))
    }

    fn goal(t: &Tcx, tr: DefId, ty: TyId) -> Goal {
        Goal { predicate: collect::trait_predicate(&t.tys, tr, &[GenericArg::Type(ty)]), param_env: ParamEnvId::EMPTY }
    }

    #[test]
    fn adt_summary_respects_recursion_limit_and_overflow() {
        let mut src = String::from("#![recursion_limit = \"32\"]\nauto trait Send {} struct Wrap<T>(T); struct Pair<T>(T,T); struct L0;");
        let nest = |inner: &str, n: usize| format!("{}{inner}{}", "Wrap<".repeat(n), ">".repeat(n));
        src.push_str(&format!("struct Ten<T>({});", nest("T", 10)));
        for i in 1..=40 { src.push_str(&format!("struct L{i}(L{});", i-1)); }
        let (p, t) = program(&src);
        let send = named(&p, "Send");
        let w = named(&p, "Wrap");
        let u = t.tys.u8_;
        let fast = |ty, budget| adt_trait_fast_eval(&t, &p, send, ty, budget, true);
        let cx = InferCtxt::for_item(&t, &p, TypingMode::non_body_analysis(), w);
        assert_eq!(fast(wrap(&t, w, u, 24), 32), Some(24));
        for n in [42, 70] {
            let ty = wrap(&t, w, u, n);
            assert_eq!(fast(ty, 32), None);
            let result = cx.evaluate_root_goal(&p, goal(&t, send, ty), None).unwrap();
            assert!(if n == 42 { result.certainty.is_yes() } else { result.certainty.is_overflow() }, "{n}: {result:?}");
        }
        let chain = adt(&t, named(&p, "L40"), &[]);
        assert_eq!(fast(chain, 32), None);
        assert_eq!(fast(chain, 40), Some(40));
        let tens = wrap(&t, named(&p, "Ten"), u, 4);
        assert_eq!(fast(tens, 32), None);
        assert_eq!(fast(tens, 44), Some(44));
        assert_eq!(fast(u, 0), Some(0));
        let single = wrap(&t, w, u, 1);
        assert_eq!(fast(single, 0), None);
        let zero = InferCtxt::new(&t, TypingMode::PostAnalysis, RecursionLimit(0));
        assert!(zero.evaluate_root_goal(&p, goal(&t, send, single), None).unwrap().certainty.is_overflow());
        let long = wrap(&t, w, u, 30);
        let skew = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[long, wrap(&t, w, long, 4)])));
        assert_eq!(fast(skew, 34), None);
        assert_eq!(fast(skew, 35), Some(35));
        assert_eq!(fast(wrap(&t, named(&p, "Pair"), u, 30), 30), Some(30));
    }

    #[test]
    fn adt_summary_nested_depth_and_global_cache_required_depth() {
        let n = |d| format!("{}u8{}", "Wrap<".repeat(d), ">".repeat(d));
        let src = format!("#![recursion_limit = \"32\"]\nauto trait Send {{}} trait Chain {{}} struct Wrap<T>(T);
            struct Stop; impl<T: Chain> Chain for Wrap<T> {{}} impl Chain for Stop where {}: Send {{}}
            trait Tr {{}} impl Tr for Stop where {}: Send {{}}", n(30), n(20));
        let (mut p, t) = program(&src);
        drop(t);
        let dir = std::env::temp_dir().join(format!("relax-summary-owner-{}-{}", std::process::id(), crate::unique_test_id()));
        std::fs::create_dir(&dir).unwrap();
        for (name, limit) in [("low", 4), ("high", 64)] {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, format!("#![no_std]\n#![recursion_limit=\"{limit}\"]\nfn {name}() {{}}")).unwrap();
            p.load_crate(name, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&p.session, &[]), vec![]).unwrap();
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
        let mut t = Tcx::new();
        t.collect(&p);
        let w = named(&p, "Wrap");
        let stop = adt(&t, named(&p, "Stop"), &[]);
        let cx = |owner| InferCtxt::for_item(&t, &p, TypingMode::non_body_analysis(), owner);
        assert!(cx(w).evaluate_root_goal(&p, goal(&t, named(&p, "Chain"), wrap(&t, w, stop, 40)), None).unwrap().certainty.is_overflow());
        let g = goal(&t, named(&p, "Tr"), stop);
        let high = cx(named(&p, "high"));
        assert!(high.evaluate_root_goal(&p, g.clone(), None).unwrap().certainty.is_yes());
        let tree = high.evaluate_root_goal_for_proof_tree(&p, g.clone());
        assert!(tree.result.unwrap().value.certainty.is_yes());
        assert!(tree.required_depth.0 >= 21, "nested summary charged only {:?}", tree.required_depth);
        assert!(cx(named(&p, "low")).evaluate_root_goal(&p, g, None).unwrap().certainty.is_overflow());
    }

    #[test]
    fn adt_summary_cyclic_and_phantom_data_soundness() {
        let (p, t) = program("auto trait Send {} auto trait Sync {}
            #[lang=\"phantom_data\"] struct PhantomData<T>;
            impl<T> !Send for *mut T {} impl<T> !Sync for *mut T {}
            struct Arc<T>(*mut T); impl<T: Sync + Send> Send for Arc<T> {} impl<T: Sync + Send> Sync for Arc<T> {}
            enum Option<T> { None, Some(T) } struct Node(Option<Arc<Node>>);
            struct A(Arc<B>, *mut u8); struct B(Arc<A>);");
        let send = named(&p, "Send");
        let fast = |ty, budget| adt_trait_fast_eval(&t, &p, send, ty, budget, true);
        let cx = InferCtxt::new(&t, TypingMode::PostAnalysis, RecursionLimit(64));
        for ty in [adt(&t, named(&p, "A"), &[]), adt(&t, named(&p, "B"), &[]),
            adt(&t, named(&p, "PhantomData"), &[t.tys.intern(TyKind::Ptr(true, t.tys.u8_))])] {
            assert_eq!(fast(ty, 64), None);
            assert!(cx.evaluate_root_goal(&p, goal(&t, send, ty), None).is_err());
        }
        assert_eq!(fast(adt(&t, named(&p, "PhantomData"), &[t.tys.u8_]), 1), Some(1));
        let node = adt(&t, named(&p, "Node"), &[]);
        let depth = fast(node, 64).expect("productive cycle");
        assert!(depth >= 6);
        cx.verify_summary(&p, &goal(&t, send, node), depth);
        let low = InferCtxt::new(&t, TypingMode::PostAnalysis, RecursionLimit(1));
        assert!(low.evaluate_root_goal(&p, goal(&t, send, node), None).unwrap().certainty.is_overflow());
    }

    #[test]
    fn adt_trait_summary_handles_recursive_send_vs_copy_and_explicit_impls() {
        let (p, t) = program("auto trait Send {} auto trait Sync {} #[lang=\"copy\"] trait Copy {}
            struct Bad; impl !Send for Bad {}
            struct Both<A,B>(A,B); impl<A,B: Send> Send for Both<B,A> {}
            struct Only<'a>(&'a u8); impl Send for Only<'static> {}
            struct Vec2(f32,f32); impl Copy for Vec2 {}
            struct Raw(*mut u8); impl Send for Raw {} impl<T> !Sync for *mut T {}
            struct Cell<T>(*mut T); impl<T: Send + Sync> Send for Cell<T> {}
            struct Wrap<T>(Cell<T>); struct Node(Cell<Node>);");
        let send = named(&p, "Send");
        let sync = named(&p, "Sync");
        let copy = named(&p, "Copy");
        let cx = Context { prog: &p, tcx: &t, record: true };
        let eval = |ty, tr| adt_trait_fast_eval(&t, &p, tr, ty, 64, true);
        let bad = adt(&t, named(&p, "Bad"), &[]);
        let both = named(&p, "Both");
        assert_eq!(eval(adt(&t, both, &[t.tys.u8_, bad]), send), Some(1));
        assert_eq!(eval(adt(&t, both, &[bad, t.tys.u8_]), send), None);
        assert!(matches!(cx.summary(named(&p, "Only"), send), Ok(ParamRule::Fallback)));
        assert_eq!(eval(adt(&t, named(&p, "Vec2"), &[]), copy), Some(0));
        assert_eq!(eval(t.tys.u8_, copy), None);
        assert_eq!(eval(adt(&t, named(&p, "Node"), &[]), copy), None);
        let raw = adt(&t, named(&p, "Raw"), &[]);
        assert_eq!(eval(raw, send), Some(0));
        assert_eq!(eval(raw, sync), None);
        let Ok(ParamRule::Deps { deps, .. }) = cx.summary(named(&p, "Wrap"), send) else { panic!("missing dependency rule") };
        assert!(deps.contains(&(0, send, 2)) && deps.contains(&(0, sync, 2)));
    }
    #[test]
    fn solver_verify_oracle_zero_divergences_on_std_and_fixtures() {
        use crate::consts::{ScalarInt, ValTree};
        let (p, t, _) = crate::borrowck::mir_source_tests::load_source(
            "struct W<T>(T); struct Fixed<T, const N: usize>(T);
             unsafe impl<T: Send, const N: usize> Send for Fixed<T, N> {}", 2021, "summary_verify");
        let send = named(&p, "Send");
        let tr_clone = t.lang_items.get(LangItem::TrivialClone).unwrap();
        let ct = |ty, bytes| Const::new_value(&t.tys, ValTree::from_scalar_int(&t.tys,
            ScalarInt::try_from_uint(1, bytes).unwrap()), ty);
        let one = ct(t.tys.usize_, std::mem::size_of::<usize>() as u8);
        let wrong = ct(t.tys.u8_, 1);
        let array = |c| t.tys.intern(TyKind::Array(t.tys.u8_, c));
        let fixed = |c| adt(&t, named(&p, "Fixed"), &[t.tys.u8_, t.tys.intern(TyKind::Const(c))]);
        let cx = InferCtxt::new(&t, TypingMode::PostAnalysis, RecursionLimit(8));
        for (ty, tr) in [(fixed(one), send), (array(one), tr_clone), (t.tys.str_, send),
            (adt(&t, named(&p, "W"), &[t.tys.u8_]), send)] {
            let d = adt_trait_fast_eval(&t, &p, tr, ty, 8, true).expect("std marker proof");
            cx.verify_summary(&p, &goal(&t, tr, ty), d);
            assert_eq!(adt_trait_fast_eval(&t, &p, tr, ty, 8, false), Some(d));
        }
        assert_eq!(adt_trait_fast_eval(&t, &p, send, fixed(wrong), 8, true), None);
        assert_eq!(adt_trait_fast_eval(&t, &p, tr_clone, array(wrong), 8, true), None);
    }

    #[test]
    fn ground_goal_preserves_caller_bound_during_impl_argument_inference() {
        let (p, mut t) = program("trait Pick { type Item; } impl Pick for () { type Item = u32; }
            trait Gate<T> {} impl Gate<u32> for () {}
            trait Ready {} impl<X> Ready for () where (): Gate<X> + Pick<Item=X> {}
            fn caller<U>() where (): Gate<U> {}
            struct Boxed<T>(T); trait Gate2 {} impl Gate2 for Boxed<u32> {}
            trait Ready2 {} impl<X> Ready2 for () where Boxed<X>: Gate2, (): Pick<Item=X> {}
            fn caller_wrapped<U>() where Boxed<U>: Gate2 {}");
        t.queries.solver.verify = true;
        for (caller, ready) in [("caller", "Ready"), ("caller_wrapped", "Ready2")] {
            let owner = named(&p, caller);
            let cx = InferCtxt::for_item(&t, &p, TypingMode::non_body_analysis(), owner);
            let mut g = goal(&t, named(&p, ready), t.tys.unit);
            g.param_env = t.intern_param_env(t.param_env(&p, owner));
            assert_eq!(t.param_env_meta(g.param_env).0 & ParamEnvId::ENV_GROUND_SAFE, 0, "{caller}");
            // The first nested goal binds the impl's X to the caller's U.
            assert!(cx.evaluate_root_goal(&p, g, None).is_err(), "{caller} must retain its bound");
        }
    }

    #[test]
    fn ground_goal_strips_bare_param_self_bound_with_impl_arg_inference() {
        let (p, mut t) = program("trait Pick { type Item; } impl Pick for () { type Item = u32; }
            trait Gate {} impl Gate for u32 {}
            trait Ready {} impl<X> Ready for () where X: Gate, (): Pick<Item=X> {}
            fn caller<U: Gate>() {}");
        t.queries.solver.verify = true;
        let owner = named(&p, "caller");
        let cx = InferCtxt::for_item(&t, &p, TypingMode::non_body_analysis(), owner);
        let mut g = goal(&t, named(&p, "Ready"), t.tys.unit);
        g.param_env = t.intern_param_env(t.param_env(&p, owner));
        assert_ne!(t.param_env_meta(g.param_env).0 & ParamEnvId::ENV_GROUND_SAFE, 0);
        assert!(crate::next_solver::canonical::can_strip_env(&cx, &g, TypingMode::ErasedNotCoherence));
        assert!(cx.evaluate_root_goal(&p, g, None).unwrap().certainty.is_yes());
    }

    #[test]
    fn ground_goal_bails_on_error_self_ty_under_bare_param_env() {
        let (p, mut t) = program("trait Trait { type Assoc; } trait Other {} struct NeverOther;
            struct Bad; impl Trait for Bad {}
            trait Check {} impl Check for () where <Bad as Trait>::Assoc: Trait,
                <<Bad as Trait>::Assoc as Trait>::Assoc: Other {}
            fn caller<U: Trait<Assoc=NeverOther>>() {}");
        t.queries.solver.verify = true;
        let owner = named(&p, "caller");
        let cx = InferCtxt::for_item(&t, &p, TypingMode::non_body_analysis(), owner);
        let mut g = goal(&t, named(&p, "Check"), t.tys.unit);
        g.param_env = t.intern_param_env(t.param_env(&p, owner));
        assert_ne!(t.param_env_meta(g.param_env).0 & ParamEnvId::ENV_GROUND_SAFE, 0);
        assert_eq!(cx.evaluate_root_goal(&p, g, None).unwrap_err(), crate::next_solver::NoSolution);
        // This fixture omits the impl well-formedness pass that normally diagnoses Bad.
        assert_eq!(t.dcx.take_delayed(), ["missing associated item definition"]);
    }
}
