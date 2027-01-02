//! Which bodies the program's directives can ask anything of. A directive in one crate says
//! nothing about the bodies that carry none and name nothing that does: those are neither
//! summarized nor searched.
use super::*;
use crate::borrowck::body::CheckedBody;
use crate::fxhash::HashSet;
use crate::program::{DefKind, NO_DEF};
use relax_front::item_hints::fn_contracts;

/// The program's effect directives and value contracts, by definition (`Demand::of`).
#[derive(Default)]
pub struct Demand {
    /// The definitions there were: one made since is asked about.
    defs: u32,
    /// Every body is asked: a directive sits on a trait's method, or on an implementation of one,
    /// which a body can call without naming it (an operator, a conversion, a `dyn` call).
    pub(super) every: bool,
    /// The fns with a directive or a contract of their own or their module's, impl's or trait's.
    declared: HashSet<DefId>,
    /// Of them, those a caller's check depends on: a ranked acquisition, a value contract.
    called: HashSet<DefId>,
    /// The fns whose contract forbids an effect or caps a lock rank, in definition order.
    pub(super) roots: Vec<DefId>,
    /// The ranked acquisitions.
    pub(super) ranked: Vec<(DefId, u8)>,
    /// Functions in scopes that can see a ranked acquisition, in definition order.
    rank_callers: Vec<DefId>,
}

impl Demand {
    pub fn of(prog: &Program) -> Self {
        const RUN: usize = 4096;
        let n = prog.defs.len();
        let starts: Vec<usize> = (0..n).step_by(RUN).collect();
        let found = crate::lint::par_each(&starts, |&lo| {
            let mut found = Vec::new();
            for d in (lo..n.min(lo + RUN)).map(|i| DefId(i as u32)) {
                if !matches!(prog.def(d).kind, DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn) || !prog.is_live_def(d) { continue; }
                let c = contract(prog, d);
                let decl = prog.trait_item_def_id.get(&d);
                let values = !fn_contracts(prog, d).is_empty() || decl.is_some_and(|&decl| !fn_contracts(prog, decl).is_empty());
                if values || c != EffectContract::default() { found.push((d, c, values)); }
            }
            found
        });
        let mut demand = Demand { defs: n as u32, ..Self::default() };
        for (d, c, values) in found.into_iter().flatten() {
            demand.declared.insert(d);
            if !c.forbid.is_empty() || c.lock_ceiling.is_some() { demand.roots.push(d); }
            if let Some(rank) = c.lock_rank { demand.ranked.push((d, rank)); }
            if c.lock_rank.is_none() && !values { continue; }
            demand.called.insert(d);
            let parent = prog.def(d).parent;
            demand.every |= prog.trait_item_def_id.contains_key(&d) || parent != NO_DEF && prog.def(parent).kind == DefKind::Trait;
        }
        if !demand.ranked.is_empty() { demand.rank_callers = demand.find_rank_callers(prog); }
        demand
    }

    /// Whether it still speaks for every definition of `prog`.
    pub fn stands(&self, prog: &Program) -> bool { self.defs as usize == prog.defs.len() }

    /// The ranked acquisitions with their ranks: what of other definitions' directives a
    /// summary holds (`held`).
    pub fn ranked(&self) -> &[(DefId, u8)] { &self.ranked }

    /// Whether the body holds anything a directive or contract asks about. One that does not has
    /// `BodyEffectSummary::unasked`: it acquires no ranked lock and has nothing to prove.
    pub fn asks(&self, body: &crate::typeck::Body) -> bool {
        let asked = |d: DefId| d.0 >= self.defs || self.called.contains(&d);
        self.every || body.def.0 >= self.defs || self.declared.contains(&body.def)
            || body.dependencies.iter().copied().any(asked)
            || body.methods.values().any(|m| asked(m.def))
            || body.res.values().any(|r| matches!(*r, crate::typeck::Res::Def(d) if asked(d)))
    }

    /// Visibility belongs to the scope. Body edits leave it and the set of declarations intact.
    fn find_rank_callers(&self, prog: &Program) -> Vec<DefId> {
        let visible: Vec<_> = self.ranked.iter().map(|&(d, _)| prog.def_item_vis(d)).collect();
        let mut scopes = vec![None; prog.mods.len()];
        (0..prog.defs.len() as u32).map(DefId).filter(|&d| {
            let def = prog.def(d);
            matches!(def.kind, DefKind::Fn | DefKind::AssocFn) && prog.is_live_def(d)
                && (self.every || *scopes[def.scope as usize].get_or_insert_with(||
                    visible.iter().any(|&v| prog.vis_visible(v, def.scope))))
        }).collect()
    }

    pub(super) fn rank_callers(&self, prog: &Program) -> std::borrow::Cow<'_, [DefId]> {
        if self.stands(prog) { self.rank_callers.as_slice().into() } else { self.find_rank_callers(prog).into() }
    }
}

impl BodyEffectSummary {
    /// The summary of a body no directive asks about (`Demand::asks`). A search that reaches the
    /// body makes its real one.
    pub fn unasked() -> Self { Self(Vec::new()) }

    pub fn is_unasked(&self) -> bool { self.0.is_empty() }

    /// Whether the body calls anything while it holds a ranked lock.
    pub(super) fn holds_rank(&self) -> bool { self.0.iter().any(|n| n.calls.iter().any(|c| c.held.is_some())) }
}

/// `d`'s summary as a search reads it, whether or not a directive asks about its body.
pub(super) fn summary_of(prog: &Program, tcx: &crate::tcx::Tcx, d: DefId) -> BodyEffectSummary {
    if CheckedBody::item(prog, d).is_none() { return BodyEffectSummary(vec![Node::default()]); }
    let _silent = crate::lint::Suppress::new();
    summarize(prog, tcx, &tcx.typeck_unstored(prog, d))
}

/// `d`'s summary where its own check would make one (`Demand::asks`).
pub(super) fn own_summary(prog: &Program, tcx: &crate::tcx::Tcx, demand: &Demand, d: DefId) -> BodyEffectSummary {
    let _silent = crate::lint::Suppress::new();
    let body = tcx.typeck_unstored(prog, d);
    if demand.asks(&body) { summarize(prog, tcx, &body) } else { BodyEffectSummary::unasked() }
}
