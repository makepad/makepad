//! The effect directives' search across a session's edits. Only a changed body's summary moves
//! with a body edit: the others stand from one patch to the next.

use super::*;
use crate::fxhash::HashMap;
use relax_types::effects::{BodyEffectSummary, Demand};
use std::sync::Arc;

pub(super) type Summaries = HashMap<DefId, Arc<BodyEffectSummary>>;

/// Which program a search read: a load, rollback or refusal moves it, and so does a commit.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ProgramAt {
    epoch: u64,
    defs: usize,
}

impl ProgramAt {
    pub(super) fn of(u: &Unit) -> ProgramAt {
        ProgramAt { epoch: u.tcx.collect_epoch.load(Ordering::SeqCst), defs: u.prog.defs.len() }
    }
}

/// What the last installed patch's search read, for the program as that patch left it.
pub(in crate::reload) struct EffectsSession {
    at: ProgramAt,
    demand: Arc<Demand>,
    summaries: Summaries,
}

/// A candidate's search. It becomes the session once its patch is installed (`keep`).
pub(super) struct EffectsSearch {
    at: ProgramAt,
    demand: Arc<Demand>,
    summaries: Summaries,
}

/// The summaries searches made themselves so far.
#[cfg(test)]
static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(crate) fn effect_bodies_made() -> usize { MADE.load(Ordering::Relaxed) }

/// The session, if the committed edit is all that moved the program since it was kept. What
/// the owner serves in its waits, before the commit (for the front) or after it, can move it too:
/// the directives of a module loaded there are not in the session's demand.
pub(super) fn session(u: &Unit, tables: &Tables) -> Option<Arc<EffectsSession>> {
    effects_session(u).filter(|s| s.at == tables.before_commit && ProgramAt::of(u) == tables.after_commit)
}

/// Whether an edit of the bodies `changed` alone leaves the other bodies' summaries as they are:
/// no type or constant is made from one of them, and no item inside one is gone. (The commit
/// leaves a removed inner item in the retired file, where a directive of it would still be asked.)
pub(super) fn others_stand(u: &Unit, changed: &[DefId], files: &[(u32, u32)]) -> bool {
    files.iter().all(|&(old, _)| u.prog.defs_in_file(old).iter()
        .all(|&d| matches!(u.prog.def(DefId(d)).kind, DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy))) &&
    changed.iter().all(|&d| matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn)
        && u.tcx.fn_sig(&u.prog, d).is_some_and(|s| !s.is_const())
        && u.prog.opaque_types_defined_by.get(&d).is_none_or(|made| made.is_empty()))
}

/// Checks the candidate's directives: `checked` holds the summaries of its changed bodies, and
/// `before` the session where every body outside `files` (the edited files' versions) stands.
pub(super) fn search(u: &Unit, checked: Summaries, before: Option<&EffectsSession>, files: &[(u32, u32)]) -> (Vec<String>, EffectsSearch) {
    let at = ProgramAt::of(u);
    let demand = before.map_or_else(|| Arc::new(Demand::of(&u.prog)), |s| s.demand.clone());
    let edited = |d: DefId| { let f = u.prog.def(d).file; files.iter().any(|&(old, new)| f == old || f == new) };
    let mut summaries: Summaries = before.map(|s| s.summaries.iter().filter(|(d, _)| !edited(**d)).map(|(d, s)| (*d, s.clone())).collect()).unwrap_or_default();
    summaries.extend(checked);
    let scope: Vec<bool> = (0..u.prog.crates.len() as u32).map(|k| !crate::check::std_crate(&u.prog, k)).collect();
    let mut made = Vec::new();
    let violations = relax_types::effects::verify_with(&u.prog, &u.tcx, &scope, summaries.clone(), &demand, &mut |defs, make| {
        let round = make_all(defs, make);
        made.extend(defs.iter().copied().zip(round.iter().cloned()));
        round
    });
    trace_count("effect_bodies", made.len());
    #[cfg(test)]
    MADE.fetch_add(made.len(), Ordering::Relaxed);
    summaries.extend(made);
    (violations.iter().map(|v| v.to_string()).collect(), EffectsSearch { at, demand, summaries })
}

/// `make` for each of `defs`, in their order, on the pool and this thread, the owner, which then
/// serves the constants the others' type checks still ask for. The workers read the program under
/// FRONT_RW. The owner reads it without (it alone replaces the front), so its own bodies are made
/// as nested work (`owner::nested_guard`), as the requests its wait serves are: a load or a front
/// write one of them needs is cancelled while workers read. A body that was given up (a cancelled
/// request, a lookup in a module not loaded, a panic) is made again here once they are done: its
/// error and the notes a refusal reads are this thread's.
fn make_all(defs: &[DefId], make: &(dyn Fn(DefId) -> Arc<BodyEffectSummary> + Sync)) -> Vec<Arc<BodyEffectSummary>> {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::AtomicUsize;
    /// This thread's miss notes, back when its bodies are made (also when it unwinds).
    struct Notes(Option<(Vec<(u32, String)>, usize)>);
    impl Drop for Notes {
        fn drop(&mut self) {
            if let Some(notes) = self.0.take() { crate::program::missing_restore(notes); }
        }
    }
    /// A body taken: counted off however its turn ends, or the owner would wait for it for good.
    struct Taken<'a>(&'a AtomicUsize);
    impl Drop for Taken<'_> {
        fn drop(&mut self) {
            if self.0.fetch_sub(1, Ordering::AcqRel) == 1 { crate::owner::wake(); }
        }
    }
    // (a few bodies are made before a worker wakes)
    let workers = crate::preload::jobs().min(defs.len() / 8);
    if workers < 2 { return defs.iter().map(|&d| make(d)).collect(); }
    let slots: Vec<std::sync::OnceLock<Arc<BodyEffectSummary>>> = defs.iter().map(|_| Default::default()).collect();
    // bodies are counted, not workers: one the OS gave no thread never starts
    let (next, left) = (AtomicUsize::new(0), AtomicUsize::new(defs.len()));
    let run = |worker: bool| {
        let _notes = Notes(Some(crate::program::missing_save()));
        let mut read = None;
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(&d) = defs.get(i) else { break };
            let _taken = Taken(&left);
            // (with a body taken: the owner serves requests while this waits behind a writer)
            if worker && read.is_none() { read = Some(crate::jit::front_read("effect summaries")); }
            let made = catch_unwind(AssertUnwindSafe(|| make(d)));
            if let (Ok(summary), true) = (made, crate::program::take_missing().is_empty()) { let _ = slots[i].set(summary); }
        }
    };
    #[cfg(test)]
    let writes = crate::jit::front_epoch();
    crate::pool::scope(|scope| {
        for _ in 1..workers { scope.spawn(|| run(true)); }
        let own = catch_unwind(AssertUnwindSafe(|| {
            let _nested = crate::owner::is_owner().then(crate::owner::nested_guard);
            run(false);
        }));
        // (the scope's own wait serves no request)
        crate::owner::pump_wait(&|| left.load(Ordering::Acquire) == 0);
        if let Err(p) = own { std::panic::resume_unwind(p); }
    });
    #[cfg(test)]
    if relax_base::test_points::on() { assert_eq!(crate::jit::front_epoch(), writes, "a front write while other threads read the program"); }
    slots.into_iter().zip(defs).map(|(slot, &d)| slot.into_inner().unwrap_or_else(|| make(d))).collect()
}

/// The installed patch's search is the next edit's to go on from (None: it made none). Not one a
/// module loaded behind: its demand lacks that module's directives.
pub(super) fn keep(u: &Unit, search: Option<EffectsSearch>) {
    keep_effects_session(u, search.filter(|s| s.at == ProgramAt::of(u)).map(|EffectsSearch { at, demand, summaries }| EffectsSession { at, demand, summaries }));
}
