//! The all-or-nothing reload transaction: its entry points and phases.

use super::*;

// apply_locked's phases (reload/transaction/).
mod classify;
mod reach;
mod publish;
mod invalidate;
mod verify;
mod effects;
mod stage;
mod refuse;
mod install;

use classify::*;
use reach::*;
use publish::*;
use invalidate::*;
use verify::*;
pub(super) use effects::EffectsSession;
#[cfg(test)]
pub(crate) use effects::effect_bodies_made;
#[cfg(test)]
pub(crate) use refuse::refuse_over;
use stage::*;
use refuse::*;
use install::*;

/// The edit as classified against the running version.
pub(super) struct Edited {
    /// each new version with its plan
    versions: Vec<(crate::program::FileVersion, Plan)>,
    changes: Vec<Change>,
    /// the statics whose layout changes: their types are compared at the commit
    static_type_defs: Vec<DefId>,
    /// why the edit needs a restart (empty: it does not)
    restart: Vec<String>,
    /// the items of incomplete files kept at their running version
    kept: Option<usize>,
}

/// The changed consts' cache keys before the commit (`validate_restarts`).
pub(super) struct ConstKeys {
    /// Includes pool hits with no legacy item graph.
    linked_process: bool,
    legacy_linked: bool,
    const_before: Vec<(DefId, Option<u128>)>,
}

/// What the edit reaches, found before the commit (`analyze`).
pub(super) struct Reached {
    /// per crate: whether it can see the edit
    visible_crates: Vec<bool>,
    /// (struct, replaced fn, converts it): raw writers among the code the edit replaces
    replaced_raw: Vec<(DefId, DefId, bool)>,
    /// the bodies to check and rebuild
    body_defs: Vec<DefId>,
    /// names a mention of which reaches a body, anywhere
    set_names: Vec<Vec<u8>>,
    /// names a mention reaches only in some places
    placed_names: Vec<(Vec<u8>, NameReach)>,
    /// names a removed or edited `use` bound
    use_names: Vec<Vec<u8>>,
    layout_defs: Vec<DefId>,
    /// where each layout edit is in the new text
    layout_pos: Vec<(DefId, String)>,
    layout: LayoutReach,
    /// the types holding a struct that takes its new layout
    fresh_held: Vec<DefId>,
    /// the consts a fresh layout evaluates again
    fresh_consts: Vec<DefId>,
    /// the traits whose methods change
    edited_traits: Vec<DefId>,
    removed: RemovedImpls,
    /// the fns replaced because their opaque return type is rebuilt
    moving: Vec<DefId>,
}

/// What the layout edits reach (`layout_reach`).
pub(super) struct LayoutReach {
    /// (scoreboard) fns naming a removed or renamed field, and those of them that use it
    field_named: usize,
    field_deps: usize,
    /// per struct: the fields that left their slot
    moved_fields: Vec<(DefId, Vec<u32>)>,
    /// the structs that take their new layout, each with the ADTs holding it
    fresh_structs: Vec<(DefId, Vec<DefId>)>,
    /// the structs whose layout changes while a running value may be left: where
    held_values: Vec<(DefId, String)>,
    /// restarts decided after the commit, where the edit's errors can still refuse it
    late_restart: Vec<String>,
    /// the enums whose stored holders could not be laid out: why
    unchecked_reach: Vec<(DefId, String)>,
}

/// The removed items' impls and their callers (`removed_impl_callers`).
pub(super) struct RemovedImpls {
    std_crates: Vec<u32>,
    removed_all: Vec<DefId>,
    gone_impls: Vec<DefId>,
    /// the removed impls with no items
    empty_gone: Vec<DefId>,
    /// the generic code at a removed impl's type that called it
    impl_over: Vec<u32>,
}

/// The slots the patch builds again.
pub(super) struct Rebuild {
    /// the slot count before the edit
    n0: usize,
    /// slots with code
    slots: Vec<u32>,
    /// slots of changed defs never compiled
    fresh: Vec<u32>,
    /// the slots whose replaced bodies the install retires as inline candidates
    flagged: Vec<u32>,
    inlining_callers: Vec<u32>,
    facts: FactReaders,
}

/// What the commit changes in the program's tables: a refusal or a rollback puts it back.
pub(super) struct Tables {
    /// (running file, new version)
    news: Vec<(u32, u32)>,
    news_pairs: Vec<Vec<(u32, u32)>>,
    added_defs: Vec<DefId>,
    removed_defs: Vec<DefId>,
    use_undo: Vec<crate::program::UseUndo>,
    /// fns declared again: a type their unchanged signature names moved (decls_naming_removed)
    redeclared: Vec<DefId>,
    saved_adts: Vec<(DefId, crate::tcx::AdtT)>,
    saved_variants: Vec<(DefId, Vec<DefId>)>,
    saved_traits: Vec<(usize, Vec<DefId>)>,
    saved_consts: Vec<SavedConst>,
    /// the coroutines lowered before the edit
    coros0: CoroKeys,
    saved_failed: Vec<(DefId, Vec<TyId>)>,
    scope: Option<Vec<bool>>,
    full_inputs: bool,
    ctfe_relevant: bool,
    carry: bool,
    /// the owners whose text the edit changes
    changed_owners: Vec<DefId>,
    imports0: usize,
    /// the program as the commit found it, its wait for the front over, and as it left it
    before_commit: effects::ProgramAt,
    after_commit: effects::ProgramAt,
    /// the slot count when the patch opened
    journal_start: usize,
    /// (file, path, text) of an incomplete edit that may retry with fewer items
    retry_sources: Vec<(u32, String, Vec<u8>)>,
}

/// What `prepare_commit` reads of the running program.
pub(super) struct BeforeCommit {
    /// when the commit began
    t1: Instant,
    /// bodies, const values and static initializers only
    body_only: bool,
    /// the changed consts and static initializers
    ctfe_items: Vec<DefId>,
    legacy_owners: Vec<DefId>,
    /// (fn, impl, trait item) of the fns removed from trait impls that stay
    gone_overrides: Vec<(DefId, DefId, DefId)>,
    /// the held items' fns, checked against the edit and not rebuilt
    held_defs: Vec<DefId>,
    file_fns: Vec<(DefId, Vec<TyId>)>,
    fv_cx: Option<std::rc::Rc<crate::borrowck::field_views::SummaryCx>>,
    pre_summaries: Vec<Vec<crate::borrowck::field_views::Summary>>,
}

/// Why the candidate cannot install.
#[derive(Default)]
pub(super) struct Findings {
    add_errs: Vec<String>,
    removed_errs: Vec<String>,
    layout_restart: Vec<String>,
    /// a type edit the commit left at its running definition, or a trait's opaque types it does
    /// not apply live (its restart's reason says why): bodies checked against them would report
    /// errors the new text does not have
    types_unapplied: bool,
    /// every reason the edit does not install
    errs: Vec<String>,
    /// the edit's own errors, which refuse it even where a restart is also needed
    real: Vec<String>,
    as_restart: bool,
}

/// The code built and not yet installed, and how it goes in.
pub(super) struct Staged {
    staged: Vec<(u32, Code)>,
    pre: Vec<(u32, Result<Code, String>)>,
    pre_n: usize,
    /// the copy records the builds start over: a refusal puts them back
    copies_before: Vec<(u32, Vec<u32>)>,
    /// (old version, new code it runs from the install on)
    rebind: Vec<(u32, u32)>,
    /// The old closures of a rebuilt parent this patch does not rebind, by complement (every old
    /// closure the blocks below look at that is not rebound, whatever the reason): entered in
    /// Unit::kept_old before the layout checks (they read it: I2), when the parent's def is the
    /// program's and the closure is not what its new lowering makes (kept_retired).
    kept_closures: Vec<(u32, &'static str)>,
    /// (slot, the slot of the fn its instance resolves to now)
    retarget: Vec<(u32, u32)>,
    /// slots that take their own code back
    homes: Vec<u32>,
    rebuilt_hosts: Vec<u32>,
    /// what the rebuilt poll functions' lowerings had recorded: a refusal puts it back
    coro_before: Vec<CoroBefore>,
    /// SPCS: (alias, the exemplar whose code it runs) of the rebuilt aliases: their frames run
    /// that exemplar's code (pause_for_layout), the install detaches them first (commit_patch),
    /// and a refusal leaves them aliases (rollback_refused)
    aliases_before: Vec<(u32, u32)>,
    /// SPCS: the rebuilt exemplars taken out of the shape pool: no new alias takes their old code
    /// (a later instance of their key becomes its exemplar)
    evicted_exemplars: Vec<u32>,
    fronts: jit::PatchFronts,
}

/// The coroutines this program has lowered: what an edit adds to them goes when it is refused.
pub(super) struct CoroKeys {
    slots: crate::fxhash::HashSet<u32>,
    lowered: crate::fxhash::HashSet<u32>,
    frames: crate::fxhash::HashSet<TyId>,
    shapes: crate::fxhash::HashSet<TyId>,
    /// what each slot ran: code that came since may have been built with a new coroutine's frame
    code: Vec<u64>,
}

impl CoroKeys {
    fn of(u: &Unit) -> CoroKeys {
        CoroKeys { slots: u.tcx.coro_slot_ty.keys(), lowered: u.coro_rir.keys(), frames: u.tcx.coro_frames.keys(), shapes: u.tcx.coro_shapes.keys(), code: u.fns.iter().map(|f| f.code).collect() }
    }
}

/// A coroutine's poll function built again in place: its lowering, and the state its suspended
/// values are in.
pub(super) struct CoroBefore {
    slot: u32,
    rir: Option<relax_backend::rir::Func>,
    state: Option<(TyId, [u8; 32])>,
}

/// The pause a layout-changing patch installs under (`pause_for_layout`).
pub(super) struct LayoutPause {
    /// the closures this patch entered in `kept_old`
    staged_keeps: Vec<u32>,
    /// the enums and structs changing layout under running code
    breaking: Vec<DefId>,
    pre_paused: bool,
    frame_restart: Option<String>,
}

/// Most functions the precompile of one edit may compile (beyond it, they compile lazily)
pub(super) const PRECOMPILE_MAX: usize = 4000;

/// Of those, compiled before an edit's install; the rest go to the background compilers
pub(super) const PRECOMPILE_SYNC: usize = 300;

/// Applies `edits` as one transaction. The caller makes a unit call.
pub unsafe fn apply(up: *mut Unit, edits: Vec<Edit>) -> Outcome {
    apply_mode(up, edits, &[], 1, false)
}

/// `apply`, with the texts of `sources` (files no running version has: a Rust file an include!
/// read) as the transaction's snapshots of them.
pub unsafe fn apply_with_sources(up: *mut Unit, edits: Vec<Edit>, sources: &[Edit]) -> Outcome {
    apply_mode(up, edits, sources, 1, false)
}

/// A live update of a running program: keep its changed units for the JIT
/// channel before applying. Offline classifier tests use `apply` directly.
pub unsafe fn apply_update(up: *mut Unit, edits: Vec<Edit>) -> Outcome {
    crate::hot_failure::begin(up, &edits);
    // Unloaded source files have no running version to pair. Their snapshots
    // still belong to this transaction: a new `mod` reads them while collecting
    // the edited parent, rather than a stale source-registry read from a refusal.
    let (sources, edits): (Vec<_>, Vec<_>) = edits.into_iter().partition(|e| e.file == u32::MAX);
    // A disk save/checkout is one transaction, including on retry. Never install
    // a parseable subset of a tree that is still being written.
    // A save of a file of a module the file selection deferred, which nothing has loaded: its
    // crate reads the saved text from now on, for the module's outline and its first load (else
    // that load reads the text the boot read).
    let saved = if sources.is_empty() { Vec::new() } else {
        jit::save_skipped_sources(up, &sources.iter().map(|s| (s.path.as_str(), s.src.as_slice())).collect::<Vec<_>>())
    };
    let copy = |edits: &[Edit]| edits.iter().map(|e| Edit { file: e.file, path: e.path.clone(), src: e.src.clone() }).collect::<Vec<_>>();
    let mut out = apply_mode(up, copy(&edits), &sources, 0, false);
    // refused for names of modules the file selection deferred (`Outcome::deferred`): those load
    // (their files as saved) and the edit applies again. Each round loads a module that was not
    // loaded, so the rounds end.
    while out.rung == Rung::Refuse && !out.deferred.is_empty() && jit::load_skipped(up, &out.deferred) > 0 {
        out = apply_mode(up, copy(&edits), &sources, 0, false);
    }
    // A saved file whose module is still deferred: the program has its outline alone, so the
    // edit changes nothing that runs now. Said by name: else it is an edit the session seems to
    // ignore (relax#33).
    if !saved.is_empty() {
        let outlined = crate::owner::call(crate::owner::Class::Program, || saved.iter().filter(|p| (*up).prog.skipped_module_of(p).is_some()).cloned().collect::<Vec<_>>());
        for path in outlined {
            let name = path.rsplit('/').next().unwrap_or(&path);
            out.lines.push(format!("{name}: loaded only as an outline (the file selection deferred its module): nothing of it runs yet, and its first use reads the file as saved"));
        }
    }
    crate::hot_failure::classified(&out.lines);
    if out.rung == Rung::Patch { crate::hot_failure::applied(out.group); }
    out
}

/// [`apply_update`] for a unit nothing has entered yet, which a restart is about to launch: no
/// value or frame of the code before the edit exists, so a type takes its new layout wherever its
/// users are known, and naming them may take as long as it does.
pub unsafe fn apply_staged(up: *mut Unit, edits: Vec<Edit>) -> Outcome {
    let staged = |on| crate::owner::call(crate::owner::Class::Program, || (*up).unentered = on);
    staged(true);
    let out = apply_update(up, edits);
    staged(false);
    out
}

/// Final module text must pass in full: no partial parse or type-check fallback.
pub(crate) unsafe fn apply_full(up: *mut Unit, edits: Vec<Edit>) -> Outcome {
    apply_mode(up, edits, &[], 0, true)
}

pub(super) unsafe fn apply_mode(up: *mut Unit, edits: Vec<Edit>, sources: &[Edit], partial: u8, module: bool) -> Outcome {
    // one transaction at a time (its back ends run off the unit)
    static PATCHING: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
    if !(&*up).hydrate.is_ready() {
        let mut out = idle_outcome(None, "the running program has no attached front end for this edit -- restart the app");
        out.files = edits.iter().map(|e| e.file).collect();
        out.rung = Rung::Restart;
        return out;
    }
    let transaction = TraceTransaction::begin(edits.len());
    let _p = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
    let _reloading = jit::Reloading::begin();
    naming_starts();
    let t0 = Instant::now();
    let changes: Vec<_> = edits.iter().map(|e| (e.path.as_str(), Some(e.src.as_slice()))).collect();
    if let Err(error) = crate::native_macros::reload(&changes, (&(*up).prog.session).runtime.profile) {
        let mut out = idle_outcome(None, &error);
        out.rung = Rung::Refuse;
        return out;
    }
    let edits: Vec<_> = edits.into_iter().filter(|e| !crate::native_macros::owns_path(&e.path)).collect();
    if edits.is_empty() { return idle_outcome(None, "no loaded source items changed"); }
    let sources: Vec<_> = sources.iter().map(|source| (source.path.as_str(), std::sync::Arc::<[u8]>::from(source.src.as_slice()))).collect();
    let files: Vec<u32> = edits.iter().map(|e| e.file).collect();
    // the included files' contents the running code read, before this transaction's parse reads
    // them again (`classify`: an item whose include moved changed); restored unless it applies
    let late = crate::sip::late_file_records();
    let base = include_base(&late);
    // an earlier transaction panicked: the program's tables may be half-way through it, and no
    // edit applies to them again -- the restart that recovery offers applies this one
    if let Some(why) = unit_suspect(up) {
        return Outcome { failure: Some(makepad_remote::hot::Outcome::Panic), kept: 0, pending: false, rung: Rung::Restart, files, lines: vec![format!("not applied to a program an earlier edit left half-made ({why}): a process restart applies it")], names: Vec::new(), changed: 0, test_changes: None, beyond: Beyond::ALL, bodies: Vec::new(), first_code: Vec::new(), group: 0, ms: [0.0; 4], undo: None, work: [0; 5], deferred: Vec::new() };
    }
    // a lean code window (Unit::code_lean) takes code only for slots that have none: the edit
    // waits for a restart, which starts with a new window
    if (*up).code_lean() {
        return Outcome { failure: None, kept: 0, pending: false, rung: Rung::Restart, files, lines: vec!["not applied: the JIT code window is lean, it takes code only for slots that have none (`inspect code` says what filled it): a process restart applies it".to_string()], names: Vec::new(), changed: 0, test_changes: None, beyond: Beyond::ALL, bodies: Vec::new(), first_code: Vec::new(), group: 0, ms: [0.0; 4], undo: None, work: [0; 5], deferred: Vec::new() };
    }
    // an internal compiler panic in the transaction refuses the edit with its message. Nothing
    // undoes what the transaction had changed of the program by then (its file versions, defs,
    // query inputs), so the unit is marked suspect: no edit applies to it again, and the
    // recovery is the next run, once the person takes the restart it offers (mark_unit_suspect).
    let r = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // takes the parse snapshots of the edits (under the unit call)
        let snap = |edits: &[Edit]| {
            let macro_table = (*up).prog.macros.clone();
            let epoch = (*up).tcx.collect_epoch.load(std::sync::atomic::Ordering::Acquire);
            // Whole-file candidates parse off the unit; partial Rust retries stay on it.
            let off_lock = partial != 2;
            let snapshots: Vec<_> = if off_lock {
                let prog = &(*up).prog;
                let mut contexts = std::collections::BTreeMap::new();
                for e in edits {
                    let krate = prog.file_crate[e.file as usize];
                    let context = contexts.entry(krate).or_insert_with(|| prog.crates[krate as usize].context.clone());
                    *context = context.edited(&e.path, e.src.clone().into());
                }
                for context in contexts.values_mut() {
                    for (path, src) in &sources { *context = context.edited(path, src.clone()); }
                }
                edits.iter().map(|e| {
                    let mut snapshot = prog.parse_snapshot(e.file, &e.path);
                    snapshot.context = contexts[&prog.file_crate[e.file as usize]].clone();
                    Some(snapshot)
                }).collect()
            } else { Vec::new() };
            (macro_table, epoch, snapshots)
        };
        let (edits, mut cur) = call_traced("lock", || {
            trace_stage("lock");
            trace_count("program_defs", (&(*up).prog.defs).len());
            trace_count("program_slots", (*up).fns.len());
            trace_count("program_files", (*up).prog.files.len());
            // A stream and the disk watcher may edit the same file. Resolve stale watcher indices
            // under the lock, before the parse snapshot and the pairing against the running version.
            let edits: Vec<Edit> = {
                let prog = &(*up).prog;
                let current = (!module).then(|| prog.current_source_file_sets(|p| edits.iter().any(|e| prog.file_paths[e.file as usize] == p)));
                // every version of the file takes the edit: each crate's copy (a --lib test root's
                // harness crate and the plain library its dev-dependencies link, M50) and each
                // module's (one file declared as two modules, relax issue 135). The other versions
                // follow the edits as given, whose outcome files stay at their positions.
                let mut twins = Vec::new();
                let mut out: Vec<Edit> = edits.into_iter().map(|mut e| {
                    if let Some((&last, others)) = current.as_ref().and_then(|c| c.get(&prog.file_paths[e.file as usize])).and_then(|f| f.split_last()) {
                        e.file = last;
                        twins.extend(others.iter().map(|&file| Edit { file, path: e.path.clone(), src: e.src.clone() }));
                    }
                    e
                }).collect();
                out.append(&mut twins);
                out
            };
            let cur = snap(&edits);
            (edits, cur)
        });
        loop {
            let (macro_table, epoch, mut snapshots) = cur;
            // Only owned snapshots are reachable here; never retain a Unit/Program reference
            // across the unlock. Lazy stubs and background/spec workers can compile meanwhile.
            trace_stage("snapshot");
            crate::program::share_import_edits(&mut snapshots, edits.iter().map(|e| e.src.as_slice()));
            let pre: Vec<Option<Result<crate::program::FileVersion, String>>> = edits.iter().zip(snapshots).map(|(e, s)| s.map(|s| s.parse(e.src.clone()))).collect();
            trace_stage("reparse");
            let mut missing = Vec::new();
            let step = call_traced("relock", || {
                trace_stage("relock");
                // Runtime module loads publish macro tables; rollback also changes the collection
                // epoch. Neither may make this snapshot stale while the parser runs off the unit.
                if std::sync::Arc::ptr_eq(&macro_table, &(*up).prog.macros) && epoch == (*up).tcx.collect_epoch.load(std::sync::atomic::Ordering::Acquire) {
                    drop(macro_table); // allow commit's Arc::make_mut to update an unshared table
                    let o = apply_candidate(up, &edits, pre, t0, partial, 8, module, &base, Some(&mut missing));
                    // (the kept closures a trait object of which may come later: late_held)
                    if missing.is_empty() { note_late(&*up); }
                    return Ok(o);
                }
                // a module load or a rollback moved the program while this parsed: parse again
                // against it. Each pass follows such a move, and loads end (the parse itself
                // moves nothing), so the edit applies once they do instead of being refused.
                Err(snap(&edits))
            });
            match step {
                Ok(outcome) if missing.is_empty() => break outcome,
                Ok(mut outcome) => {
                    // PATCHING still serializes transactions. No part of this
                    // candidate was published. A new snapshot rechecks the
                    // source, collection epoch and complete dependency set.
                    for slots in missing.chunks(Unit::POOL_BIND_BATCH) {
                        if let Err(why) = Unit::materialize_pool_slots(up, crate::owner::Class::Program, slots, &|| Ok::<_, String>(())) {
                            outcome.rung = Rung::Restart;
                            outcome.lines.push(format!("cannot bind installed pool dependencies: {why}"));
                            return outcome;
                        }
                    }
                    cur = call_traced("pool bindings", || snap(&edits));
                }
                Err(c) => cur = c,
            }
        }
    })) {
        Ok(r) => r,
        Err(p) => {
            // the message and where the compiler panicked: the report names the spot
            let msg = crate::lifeline::panic_line(&*p);
            mark_unit_suspect(up, &format!("internal compiler error applying an edit: {msg}"));
            Outcome { failure: Some(makepad_remote::hot::Outcome::Panic), kept: 0, pending: false, rung: Rung::Restart, files, lines: vec![format!("internal compiler error applying the edit: {} -- Relax bug, report it; the app runs on with its code, and a restart applies the edit", msg)], names: Vec::new(), changed: 0, test_changes: None, beyond: Beyond::ALL, bodies: Vec::new(), first_code: Vec::new(), group: 0, ms: [0.0; 4], undo: None, work: [0; 5], deferred: Vec::new() }
        }
    };
    if r.rung != Rung::Patch { crate::sip::restore_late_files(&late); }
    // a kept edit that read an included file anew (its versions' text does not show it)
    let read_anew = r.rung == Rung::Patch && (!sources.is_empty() || crate::sip::late_file_records().iter().any(|(c, n, h)| late.iter().any(|(c0, n0, h0)| c0 == c && n0 == n && h0 != h)));
    if read_anew {
        let mut g = INCLUDES_EDITED.lock().unwrap_or_else(|e| e.into_inner());
        for c in edited_crates() { if !g.contains(&c) { g.push(c); } }
    }
    crate::owner::call(crate::owner::Class::Program, || {
        (*up).reload_rir = None;
        crate::zone_alloc::kept_with(|| (&mut (*up).built_digests).clear());
        crate::gate::patch_closed(up);
        jit::close_patch();
        // (a panic's transaction left the tables half-made: its crates stay edited)
        if !matches!(r.failure, Some(makepad_remote::hot::Outcome::Panic)) { settle_edited_crates(up); }
    });
    transaction.finish(&r);
    r
}

/// Live edit transactions so far: a field-view summary context kept by one transaction is
/// used by the next only when no other transaction ran in between.
pub(super) static TRANSACTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// The field-view summaries of the program as the last patched edit left it (the
    /// transaction number it was kept by).
    pub(super) static FV_SESSION: std::cell::RefCell<Option<(u64, std::rc::Rc<crate::borrowck::field_views::SummaryCx>)>> = Default::default();
}

pub(super) fn fv_session_take(transaction: u64) -> std::rc::Rc<crate::borrowck::field_views::SummaryCx> {
    match FV_SESSION.with(|s| s.borrow_mut().take()) {
        Some((kept, cx)) if kept + 1 == transaction => cx,
        _ => crate::borrowck::field_views::SummaryCx::new(),
    }
}

pub(super) fn fv_session_keep(transaction: u64, cx: std::rc::Rc<crate::borrowck::field_views::SummaryCx>) {
    FV_SESSION.with(|s| *s.borrow_mut() = Some((transaction, cx)));
}

/// An edit's wait for the front end's write lock (its type checks and loads hold it for reading)
/// is said once it is this long, and again when it ends: else the person sees an edit that does
/// nothing (relax#33).
pub(super) const FRONT_WAIT_SAID: std::time::Duration = std::time::Duration::from_secs(1);

pub(super) fn front_wait_said(paths: &[String], waited: Option<std::time::Duration>) {
    let names: Vec<&str> = paths.iter().take(3).map(|p| p.rsplit('/').next().unwrap_or(p)).collect();
    let what = format!("{}{}", names.join(", "), if paths.len() > 3 { ", ..." } else { "" });
    match waited {
        None => {
            // the longest-held read: who the wait is for
            let held = jit::front_holders::snapshot().into_iter().min_by_key(|r| r.2).map(|(tid, site, since)| {
                format!(" (the longest read: {site} on thread {tid}, {:.1} s)", crate::clock::wall_ns().saturating_sub(since) as f64 / 1e9)
            });
            eprintln!("relax live: {what}: waits for the front end's readers to finish{}", held.unwrap_or_default());
        }
        Some(w) => eprintln!("relax live: {what}: the front end's wait ended after {:.1} s; the edit goes on", w.as_secs_f64()),
    }
}

/// Outcome::first_code of `bodies`: every slot of each body (its instances, the closures in it,
/// their twins) and the slots that inlined them, read before the edit installs any code or drops
/// an inlining record.
pub(super) fn first_code(u: &Unit, bodies: &[DefId]) -> Vec<(DefId, Option<(u64, bool)>)> {
    let mut slots: std::collections::HashMap<DefId, Vec<u32>> = bodies.iter().map(|&d| (d, Vec::new())).collect();
    if slots.is_empty() { return Vec::new(); }
    for id in 0..u.fns.len() {
        let mut base = id as u32;
        loop {
            match u.fns[base as usize].key() {
                FnKey::Inst(d, _) => {
                    if let Some(ids) = slots.get_mut(d) { ids.push(id as u32); }
                    break;
                }
                // (the sandbox's trap slot, FnKey::Sandbox(u32::MAX), every unused thunk's target,
                // has no base: no body's code)
                FnKey::Closure(_, _, p) | FnKey::Sandbox(p) | FnKey::Plain(p) | FnKey::Ctfe(p) if *p != u32::MAX => base = *p,
                _ => break,
            }
        }
    }
    bodies.iter().map(|&d| {
        let mut work = slots[&d].clone();
        let mut seen = std::collections::HashSet::new();
        let mut first: Option<(u64, bool)> = None;
        while let Some(id) = work.pop() {
            if !seen.insert(id) { continue; }
            let f = &u.fns[id as usize];
            let ns = f.first_code_ns.load(Ordering::Acquire);
            if ns != 0 && first.is_none_or(|(t, _)| ns < t) {
                first = Some((ns, f.is_first_by_call(Ordering::Acquire)));
            }
            work.extend(u.copies_of(id).iter().copied());
        }
        (d, first.map(|(ns, by_call)| (ns / 1_000_000, by_call)))
    }).collect()
}

pub(super) unsafe fn apply_locked(up: *mut Unit, edits: Vec<Edit>, pre: Vec<Option<Result<crate::program::FileVersion, String>>>, t0: Instant, partial: u8, retries: usize, module: bool, base: &IncludeBase) -> Outcome {
    // A partial retry can use only dependencies resolved before publication.
    apply_candidate(up, &edits, pre, t0, partial, retries, module, base, None)
}

pub(super) unsafe fn apply_candidate(up: *mut Unit, edits: &[Edit], pre: Vec<Option<Result<crate::program::FileVersion, String>>>, t0: Instant,
    partial: u8, retries: usize, module: bool, base: &IncludeBase, mut missing: Option<&mut Vec<u32>>) -> Outcome {
    let transaction = TRANSACTIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let u = &mut *up;
    u.fold_linked_copies();
    let olds: Vec<u32> = edits.iter().map(|e| e.file).collect();
    // the paths the new texts are parsed under: their diagnostics name them (`makepad live`'s
    // steps are other files than the ones they replace)
    let edit_paths: Vec<String> = edits.iter().map(|e| e.path.clone()).collect();
    u.flush_cache_records();
    note_edited_crates(u, &olds);
    let cache_ahead0 = jit::CACHE_AHEAD.load(std::sync::atomic::Ordering::Relaxed);
    let mut out = Outcome { failure: None, kept: 0, pending: false, rung: Rung::Refuse, files: olds.clone(), lines: Vec::new(), names: Vec::new(), changed: 0, test_changes: None, beyond: Beyond::ALL, bodies: Vec::new(), first_code: Vec::new(), group: 0, ms: [0.0; 4], undo: None, work: [0; 5], deferred: Vec::new() };
    // 1-2: parse and classify every file; nothing changes yet
    // a whole save holds back its restart-only items alone (hold_back): its texts stay at hand. A
    // live test session takes its restart at once, the whole edit with it: nothing waits there
    let hold = partial == 0 && !module && retries > 0 && !crate::harness::live::enabled();
    // a hold_back round: where each file's held running texts start
    let held_from: Vec<(u32, crate::parser::LineOrigins)> = if partial == HOLD_ROUND { std::mem::take(&mut *HELD_FROM.lock().unwrap_or_else(|e| e.into_inner())) } else { Vec::new() };
    let mut edit = classify_edit(u, edits, pre, &held_from, partial, module, base, &mut out);
    let kept = edit.kept;
    out.kept = kept.unwrap_or(0);
    trace_stage("classify");
    if !out.lines.is_empty() {
        out.ms[0] = ms(t0);
        return out;
    }
    if kept.is_some() && edit.changes.is_empty() && edit.static_type_defs.is_empty() && edit.restart.is_empty()
        && edit.versions.iter().all(|(_, p)| p.added.is_empty() && p.removed.is_empty() && p.removed_uses.is_empty()) {
        out.rung = Rung::Patch;
        out.lines.push(format!("incomplete: {} item(s) kept at their running version", kept.unwrap()));
        out.ms[0] = ms(t0);
        return out;
    }
    let installs = match pool_linked(u) {
        Ok(linked) => linked,
        Err(why) => {
            out.lines.push(why.into());
            out.rung = Rung::Restart;
            out.ms[0] = ms(t0);
            return out;
        }
    };
    let pool = installs != 0;
    let bridge = u.hydrate.pool_bridge().cloned();
    let source = pool_source(u);
    let mut structural = Vec::new();
    if bridge.is_some() {
        if source.is_none() {
            out.rung = Rung::Restart;
            out.lines.push("pool source changed while preparing edit".into());
            return out;
        }
        let mut defs: Vec<_> = edit.changes.iter().filter_map(|c| match *c {
            Change::Body(d) | Change::Const(d) | Change::StaticInit(d) | Change::Layout(d) | Change::Vis(d) => Some(d),
            Change::Macro(_) => None,
        }).collect();
        let mut names = edit.changes.iter().any(|c| matches!(c, Change::Vis(_)));
        let mut impls = false;
        for (v, plan) in &edit.versions {
            defs.extend(&plan.removed);
            names |= !plan.removed.is_empty() || !plan.added.is_empty() || !plan.removed_uses.is_empty();
            impls |= plan.removed.iter().any(|&d| matches!(u.prog.def(d).kind, DefKind::Impl | DefKind::Trait))
                || plan.added.iter().any(|&(i, _)| matches!(v.pf.ast.items[i as usize].kind, crate::ast::ItemKind::Impl(_) | crate::ast::ItemKind::Trait(_)));
        }
        if impls {
            // New impls have no previous identity. Include the declaration
            // of each trait from the changed crate, including negative reads.
            defs.extend(u.prog.defs.iter().enumerate().filter(|(_, d)| d.kind == DefKind::Trait && olds.contains(&d.file))
                .map(|(i, _)| DefId(i as u32)));
        }
        let layout = edit.changes.iter().any(|c| matches!(c, Change::Layout(_)));
        // (its host launches the app again with the edit, which checks all of it: nothing is built here)
        let unread = edit.changes.iter().find_map(|c| match *c {
            Change::Layout(d) if fresh_layout_struct(u, d, &edit.versions) => unread_threads(u, d),
            _ => None,
        });
        if let Some(why) = unread {
            out.rung = Rung::Restart;
            out.lines.push(why);
            out.ms[0] = ms(t0);
            return out;
        }
        match pool_bind_affected(u, &olds, &defs, names, impls, layout) {
            Ok(PoolBindings::Bound(roots)) => structural = roots,
            Ok(PoolBindings::NeedSlots(slots)) => {
                if let Some(missing) = missing.as_deref_mut() {
                    *missing = slots;
                    return out;
                }
                edit.restart.push("unbound pool dependencies during partial edit".into());
            }
            Err(why) => edit.restart.push(why.into()),
        }
    }
    let keys = validate_restarts(up, &mut edit, pool, base);
    if !edit.restart.is_empty() {
        let mut why = None;
        if hold {
            match hold_back(up, edits, &edit.restart, t0, retries, base, missing) {
                Ok(r) => return r,
                Err(w) => why = w,
            }
        }
        out.rung = Rung::Restart;
        out.lines = edit.restart;
        out.lines.extend(why);
        out.ms[0] = ms(t0);
        return out;
    }
    {
        let Edited { versions, changes, .. } = &edit;
        out.bodies = changes.iter().filter_map(|c| match c { Change::Body(d) => Some(*d), _ => None }).collect();
        out.first_code = first_code(u, &out.bodies);
        out.beyond = Beyond {
            values: changes.iter().any(|c| matches!(c, Change::Const(_) | Change::StaticInit(_))),
            layouts: changes.iter().any(|c| matches!(c, Change::Layout(_))),
            items: versions.iter().any(|(_, p)| !p.added.is_empty() || !p.removed.is_empty() || !p.removed_uses.is_empty()),
            declarations: changes.iter().any(|c| matches!(c, Change::Macro(_) | Change::Vis(_))) || versions.iter().any(|(_, p)| p.attributes_changed),
        };
        if changes.iter().all(|c| matches!(c, Change::Body(_))) && versions.iter().all(|(_, p)|
            p.added.is_empty() && p.removed.is_empty() && p.removed_uses.is_empty() && !p.attributes_changed) {
            out.test_changes = Some(out.bodies.clone());
        }
    }
    let mut reached = analyze(up, &mut edit, base, &mut out);
    if !edit.restart.is_empty() {
        out.rung = Rung::Restart;
        out.lines = std::mem::take(&mut reached.layout.late_restart);
        out.lines.extend(edit.restart);
        out.ms[0] = ms(t0);
        return out;
    }
    if !reached.moving.is_empty() {
        out.test_changes = None;
        out.beyond.layouts = true;
    }
    let u = &mut *up;
    let (versions, changes) = (&edit.versions, &edit.changes);
    // (the code of the files given new versions is rebuilt against the edit: never from the disk cache)
    note_edited_crates(u, &versions.iter().map(|(v, _)| v.old).filter(|f| !olds.contains(f)).collect::<Vec<u32>>());
    let const_defs: Vec<DefId> = changes.iter().filter_map(|c| if let Change::Const(d) = c { Some(*d) } else { None }).collect();
    let static_defs: Vec<DefId> = changes.iter().filter_map(|c| if let Change::StaticInit(d) = c { Some(*d) } else { None }).collect();
    trace_count("changed_consts", const_defs.len());
    trace_count("changed_statics", static_defs.len());
    out.changed += changes.len();
    let fresh_consts = std::mem::take(&mut reached.fresh_consts);
    let Some(mut consts_hit) = dependent_consts(u, &const_defs, fresh_consts, &reached.visible_crates, &reached.layout.late_restart, t0, &mut out) else { return out };
    let old_files: Vec<u32> = versions.iter().map(|(v, _)| v.old).collect();
    let mut ident_defs = reached.body_defs.clone();
    ident_defs.extend(&consts_hit);
    ident_defs.extend(&reached.layout_defs);
    for (_, plan) in versions { ident_defs.extend(&plan.removed); }
    let identities = u.ident_callees_for(&ident_defs, &old_files);
    let pool_roots = if pool {
        ident_defs.extend(&static_defs);
        ident_defs.extend(&edit.static_type_defs);
        structural.extend(pool_readers(u, &old_files, &ident_defs, &reached.visible_crates));
        structural.sort_unstable();
        structural.dedup();
        structural
    } else { Vec::new() };
    let mut rebuild = select_slots(u, &reached.body_defs, &consts_hit, &reached.layout_defs, &identities, &pool_roots);
    trace_count("selected_slots", rebuild.slots.len() + rebuild.fresh.len());
    trace_stage("dependencies");
    // an armed real-time root's code is not replaced under it: the edit waits for the disarm
    // (realtime_disarmed retries it), nothing of it is installed now
    if let Some(line) = jit::realtime_frozen(u, &rebuild.slots.iter().chain(rebuild.fresh.iter()).copied().collect::<Vec<u32>>()) {
        out.rung = Rung::Refuse;
        out.lines.push(line);
        return out;
    }
    // Settle can evict a current closure owner's typeck result. Restore it before its
    // source version is replaced, including owners of already compiled closures: O3
    // and closure matching may need those old bodies long after this edit.
    trace_sub("realtime_frozen");
    if let Err(e) = jit::preserve_closure_bodies(up, &old_files) {
        out.rung = Rung::Refuse;
        out.lines.push(e);
        return out;
    }
    // 3: closures (and coroutine bodies) of the slots about to be rebuilt that were never
    // compiled stay lazy: a stored value of one runs the version that made it, lowered on its
    // first call from that version's checked body, which preserve_closure_bodies (above) has
    // made sure exists and put_body keeps in old_bodies once the new version is checked.
    // (They were compiled here eagerly: ~1.4 s on the first edit of an app's handle_event.)
    trace_stage("freeze");
    let (running_discriminants, discr_restart) = computed_by_changed_code(up, &edit.versions, &reached, &static_defs, &mut consts_hit);
    trace_sub("gp_const_code");
    if !discr_restart.is_empty() {
        out.rung = Rung::Restart;
        out.lines = std::mem::take(&mut reached.layout.late_restart);
        out.lines.extend(discr_restart);
        out.ms[0] = ms(t0);
        return out;
    }
    // 4: commit the versions; check
    let (mut tables, before) = prepare_commit(up, transaction, &edit, &reached, &const_defs, &static_defs, &held_from, retries, t0, &mut out);
    let mut found = Findings { layout_restart: std::mem::take(&mut reached.layout.late_restart), ..Default::default() };
    trace_stage("gate_prepare");
    let Edited { versions, static_type_defs, .. } = edit;
    if !commit_versions(up, versions, &static_type_defs, &static_defs, &consts_hit, &reached, &running_discriminants, &before, &mut tables, &mut found, &edit_paths, &mut out) {
        return out;
    }
    let u = &mut *up;
    let added_impls: Vec<DefId> = tables.added_defs.iter().copied().filter(|d| u.prog.def(*d).kind == DefKind::Impl).collect();
    let removed = &reached.removed;
    rebuild_fresh_users(u, &reached.fresh_held, &removed.removed_all, &reached.body_defs, &mut rebuild);
    rebuild_drop_impls(u, &added_impls, &reached, &mut rebuild);
    rebuild_replaced_impls(u, &added_impls, removed, &mut rebuild);
    trace_sub("drop_glue");
    edit_errors(u, &olds, edit_paths, &tables, &mut found);
    refuse_copy_to_drop(u, &added_impls, &removed.gone_impls, &mut found);
    refuse_readded_impls(u, &added_impls, &removed.removed_all, &mut found);
    let (retarget, homes) = retarget_overrides(u, &added_impls, &removed.removed_all, &reached.edited_traits, &tables.added_defs, &before.gone_overrides, &mut rebuild, &mut found);
    let rekeyed = rekey_const_readers(up, &keys, &mut rebuild, &mut found);
    let u = &mut *up;
    skip_superseded(u, &removed.removed_all, &mut rebuild);
    trace_sub("consts_errs");
    trace_stage("commit_collect");
    trace_bodies(&u.prog, &reached.body_defs);
    // (the names the checks below look up in modules the file selection deferred: a refusal's
    // `deferred`)
    let miss_mark = crate::program::missing_mark();
    let pure_body = out.test_changes.is_some() && tables.saved_adts.is_empty()
        && added_impls.is_empty() && removed.gone_impls.is_empty();
    expand_aliases(up, &mut rebuild, &retarget, &reached, pure_body);
    trace_sub("aliases");
    let freeze: Vec<_> = rebuild.slots.iter().chain(&rebuild.fresh).copied()
        .chain(retarget.iter().map(|&(s, _)| s)).collect();
    if let Some(line) = jit::realtime_frozen(u, &freeze) { found.errs.push(line); }
    let effects_before = effects::session(u, &tables).filter(|_| pure_body && consts_hit.is_empty() && tables.added_defs.is_empty()
        && effects::others_stand(u, &reached.body_defs, &tables.news));
    let (checked_bodies, effects_search) = typecheck_candidate(u, &const_defs, &reached.body_defs, &tables, &before, effects_before.as_deref(), &mut found);
    check_sandbox_and_modules(up, &olds, module, &checked_bodies, &tables.added_defs, &mut found);
    trace_sub("sandbox");
    trace_stage("typecheck");
    borrow_gate(up, &const_defs, &reached, &tables, &before, &checked_bodies, &mut found, &mut out);
    let t2 = Instant::now();
    out.ms[1] = (t2 - before.t1).as_secs_f64() * 1e3;
    trace_stage("gandalf");
    // 5: compile everything; nothing is installed until all of it built
    let mut staged = stage_build(up, &reached, &consts_hit, &keys, &tables, &rebuild, &retarget, &mut found);
    staged.retarget = retarget;
    staged.homes = homes;
    if found.errs.is_empty() {
        rebind_closures(up, &olds, &tables, &rebuild, &mut staged, &mut out);
    }
    if found.errs.is_empty() {
        rebind_suspended(up, &tables, &rebuild, &mut staged, &mut out);
    }
    // a rebound poll fn's slot runs the new body too
    rebuild.flagged.extend(staged.rebind.iter().map(|&(o, _)| o));
    // The code holding a copy of a version this patch rebinds (its body inline: code
    // built above, before the pairing, may have taken it in again) is built again now, calling
    // the version, which is never inlined again (patched: its forwarder runs the new one):
    // rebound_hosts.
    if found.errs.is_empty() && !staged.rebind.is_empty() {
        rebuild_rebound_hosts(up, &mut rebuild, &mut staged, &mut found);
        if let Some(line) = jit::realtime_frozen(&*up, &staged.rebuilt_hosts) { found.errs.push(line); }
    }
    trace_count("compiled_slots", staged.staged.len() + staged.pre.len());
    trace_stage("compile");
    let t3 = Instant::now();
    out.ms[2] = (t3 - t2).as_secs_f64() * 1e3;
    // Staging releases the owner. A new linked host was outside our walk.
    if found.errs.is_empty() && pool_linked(&mut *up) != Ok(installs) {
        found.errs.push("pool code linked during the edit -- restart the app".into());
        found.as_restart = true;
    }
    let pause = pause_for_layout(up, &reached, &tables, &rebuild, &staged, &mut found);
    // Source ownership and final dispatch publication are one decision.
    // A competing writer cannot wait on the owner while we hold its fence.
    let mut publication = None;
    if found.errs.is_empty() {
        if let Some(b) = &bridge {
            match b.boot.current.try_write() {
                Ok(fence) if Some(*fence) == source => publication = Some(fence),
                _ => {
                    found.errs.push("pool source moved during edit -- restart the app".into());
                    found.as_restart = true;
                }
            }
        }
    }
    if !found.errs.is_empty() {
        rollback_refused(up, &consts_hit, &added_impls, &reached.visible_crates, rekeyed, &mut tables, &rebuild, &mut staged, &pause, &mut out);
        return report_refusal(up, edits, out, kept, tables.retry_sources, &pause.breaking, pause.frame_restart, miss_mark, hold, t0, retries, module, base, found.errs, found.as_restart, missing);
    }
    // 6: install, one patch group
    relax_base::test_point!("patch-built");
    let field_counts = (reached.layout.field_named, reached.layout.field_deps);
    commit_patch(up, &olds, &const_defs, consts_hit, &reached, &added_impls, field_counts, kept, rekeyed, cache_ahead0, transaction, tables, before.fv_cx, &rebuild, staged, pause, t3, &mut out);
    if let Some(mut fence) = publication {
        if out.rung == Rung::Patch { publish_pool_source(&*up, &mut fence); }
    }
    if out.rung == Rung::Patch { effects::keep(&*up, effects_search); }
    out
}


/// The path an unresolved name's error names: a `use` (E0432), or a value, function, type or
/// crate (E0425), as the resolver and the type checker print them. An E0425 names the last
/// segment and its scope apart (rustc_resolve late/diagnostics.rs make_base_error:
/// "cannot find value `x` in module `a::b`"); the path is the scope's path and the name.
pub(super) fn unresolved_path(e: &str) -> Option<std::borrow::Cow<'_, str>> {
    const HEADS: [&str; 7] = ["E0432: unresolved import `", "E0425: cannot find value `", "E0425: cannot find type `", "E0425: cannot find function `",
        "E0425: cannot find function, tuple struct or tuple variant `", "E0425: cannot find external crate `", "E0425: cannot find crate `"];
    let (head, at) = HEADS.iter().find_map(|h| e.find(h).map(|i| (*h, i + h.len())))?;
    let name = &e[at..at + e[at..].find('`')?];
    if head.starts_with("E0432") {
        return Some(name.into());
    }
    // ` in this scope`, ` in the crate root`, ` in the list of imported crates`: the name alone;
    // ` in module `a::b``, ` in crate `k``, ` in `a::b`` (a prefix that is no module; also
    // enum and trait): the prefix's path, then the name
    let scope = e[at + name.len() + 1..].strip_prefix(" in ")?;
    let scope = ["module ", "crate ", "enum ", "trait "].iter().find_map(|d| scope.strip_prefix(d)).unwrap_or(scope);
    let Some(prefix) = scope.strip_prefix('`') else { return Some(name.into()) };
    Some(format!("{}::{name}", &prefix[..prefix.find('`')?]).into())
}

/// The type whose item an E0599 does not find (`no method named `m` found for `&T``, `no function
/// or associated item named `f` found for enum `T<u8>``): its name, without references or
/// generic arguments, as the type checker prints it.
pub(super) fn missing_item_owner(e: &str) -> Option<&str> {
    const FOR: &str = "` found for ";
    let at = e.find("E0599: no ")?;
    let rest = &e[at..];
    let rest = &rest[rest.find(FOR)? + FOR.len()..];
    let open = rest.find('`')?;
    if !matches!(rest[..open].trim_end(), "" | "enum" | "struct" | "union") {
        return None;
    }
    let ty = &rest[open + 1..];
    let mut ty = &ty[..ty.find('`')?];
    while let Some(t) = ty.strip_prefix('&') {
        ty = t.strip_prefix("mut ").unwrap_or(t);
    }
    let ty = &ty[..ty.find('<').unwrap_or(ty.len())];
    Some(ty.rsplit("::").next().unwrap_or(ty))
}

/// The provided crate that defines the struct, enum or union named `name`: None when no type of
/// that name is a provided crate's, or one of another crate has it too (which one the error means
/// is not known then).
pub(super) fn provided_type_crate(prog: &Program, name: &str) -> Option<String> {
    let mut krate = None;
    for (i, d) in prog.defs.iter().enumerate() {
        if !matches!(d.kind, DefKind::Struct | DefKind::Enum | DefKind::Union) || prog.name(DefId(i as u32)) != name {
            continue;
        }
        let k = prog.syms.str(prog.crates[d.krate as usize].name);
        if !crate::provided::registered(k) || krate.as_deref().is_some_and(|c: &str| c != k) {
            return None;
        }
        krate = Some(k.to_string());
    }
    krate
}

/// `errs`, said as the restart rung's lines, when every one is a path into a provided crate that
/// does not resolve, a name such a path would have bound (a `use` of its re-export, a call
/// through that), or an item a provided crate's type lacks (E0599: a new variant, associated fn
/// or method of it): None when any is another error.
pub(super) fn provided_lacks(prog: &Program, errs: &[String]) -> Option<Vec<String>> {
    let last = |p: &str| p.rsplit("::").next().unwrap_or(p).to_string();
    let lacked: Vec<(String, String)> = errs.iter().filter_map(|e| unresolved_path(e)).filter_map(|p| {
        let (krate, rest) = p.trim_start_matches("::").split_once("::")?;
        (!rest.is_empty() && crate::provided::registered(krate)).then(|| (last(&p), krate.to_string()))
    }).collect();
    errs.iter().map(|e| {
        let krate = match missing_item_owner(e) {
            Some(owner) => provided_type_crate(prog, owner)?,
            None => {
                let name = last(&unresolved_path(e)?);
                lacked.iter().find(|(n, _)| *n == name)?.1.clone()
            }
        };
        Some(format!("{e} -- `{krate}` is built into {tool}, and this one lacks it: needs the rebuilt {tool}: restart to apply", tool = crate::tool_name()))
    }).collect()
}

/// Whether a refusal's lines hold a failure of makepad itself, not of the edit.
pub(super) fn internal_failure(lines: &[String]) -> bool {
    lines.iter().any(|l| l.contains("internal compiler error") || l.lines().any(|l| l.trim_start().starts_with("internal:")))
}
