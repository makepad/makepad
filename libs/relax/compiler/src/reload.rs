//! Gandalf, Relax's lazy borrow checker (scheduling). Named by Kevin Boos.
//!
//! Hot reload: an edit of one or more source files applied as ONE all-or-nothing transaction.
//!
//! 1. Parse every edited file as a new version (nothing the running program reads changes).
//! 2. Classify each item against the running version: body edits (class B), const value
//!    edits (B, with the readers recompiled) and initializer edits of statics not placed yet
//!    apply, as do supported layout, macro and visibility edits. Types are laid out as rustc lays
//!    them: a field renamed applies, a type no running value of is left takes its new layout,
//!    and an enum's added variant takes a free tag where one passes the check. Unsupported edits
//!    offer a restart with a reason; the app keeps running until `session relaunch` is requested.
//!    The landing check also offers a restart when old code remains on a thread's stack.
//! 3. Freeze: closures of the functions about to be rebuilt that were never compiled are
//!    compiled now, from the version their stored values were made by.
//! 4. Commit the versions (each a new file index: old code, closure and coroutine types and
//!    checked bodies keep meaning the old text), type-check every changed body (never-called
//!    fns and generic bodies included) and every live instance, borrow-check.
//! 5. Compile everything (changed slots, const readers, the callers that inlined them) and
//!    a bounded set of slots created by the edit. Previously cold callees and overflow are
//!    queued after install and can still compile lazily on first call.
//! 6. Only if all of that succeeded: install, one patch group. Otherwise nothing is installed,
//!    the versions are reverted, and the errors are returned.
//! The owner thread holds for the whole transaction (compiling off the unit is the next step).

use crate::lang_items::LangItem;
use crate::jit::{self, FnKey, Unit};
use crate::program::{DefId, DefKind, Program};
use crate::types::TyId;
use std::time::Instant;
use std::sync::atomic::Ordering;
#[path = "reload_watch.rs"]
pub(crate) mod watch_events;

// The transaction and the live driver, by concern (src/reload/).
mod tracing;
mod consts;
mod undo;
mod diff;
mod holding;
mod classifier;
mod includes;
mod layouts;
mod edited;
mod stored;
mod raw_writes;
mod closures;
mod transaction;
mod landing;
mod domain_inputs;
mod patched;
mod restart;
mod session_log;
mod streams;
mod driver;
mod watcher;

use tracing::*;
use consts::*;
use undo::*;
use diff::*;
use holding::*;
use classifier::*;
use includes::*;
use layouts::*;
use edited::*;
use stored::*;
use raw_writes::*;
use closures::*;
use transaction::*;
use landing::*;
use domain_inputs::*;
use patched::*;
use restart::*;
use session_log::*;
use streams::*;
use driver::*;
use watcher::*;
pub use undo::RollbackRestart;
pub use transaction::{apply, apply_staged, apply_with_sources, apply_update};
pub use domain_inputs::{HELD_NO_RUN, inputs_wake, domain_stopping, sources_changed, __relax_live_edit_enabled, __relax_on_patch};
pub use patched::{patches_installed, __relax_patched_files, restart_keeps_state, restart_with_state, __relax_restart_supported, __relax_restart_requested, __relax_restart_reason, __relax_restored_state, __relax_restart_saved_ms, __relax_hot_load_failed, __relax_restart_now, observations_verified};
pub use restart::{restart_run, recover_hot_failure, set_restart_begins, set_before_exec, CRASHED_SOURCES_CHANGED, offer_restart_after_crash, relaunch_pending, relaunch_process, inspect_asker, relaunch_asked, restart_pending, restart_pending_since, loaded_heads};
pub use session_log::{__relax_live_log};
pub use streams::{restart_symbol, apply_stream, __relax_live_stream};
pub use driver::{start_watcher, watches};
pub(crate) use tracing::{reload_trace, live_trace, trace_input, trace_sub, trace_count, gandalf_app_roots};
pub(crate) use diff::{Change, Plan, complete_prefix, first_tok_at, fn_body_span, hash_tokens};
pub(crate) use holding::{HELD, held_items};
#[cfg(test)]
pub(crate) use holding::NOT_HELD;
#[cfg(test)]
pub(crate) use edited::gandalf_keeps;
pub(crate) use classifier::{pair_items, classify};
pub(crate) use includes::{ExpIncludes, IncludeBase, include_edits, include_unmatched};
pub(crate) use edited::{edited_crates, save_seen, program_edits, crates_seeing_edit, gandalf_carries};
#[cfg(all(test, unix))]
pub(crate) use stored::bind_installed;
pub(crate) use stored::{retired_text, over_retired, may_hold_code, lowered_now, UNLOWERED_PARENTS, slot_shown};
pub(crate) use closures::{made_late, late_held, compile_reachable, compile_reachable_from, module_own};
pub(crate) use transaction::{apply_full};
#[cfg(test)]
pub(crate) use transaction::{effect_bodies_made, refuse_over};
pub(crate) use landing::{mark_unit_suspect, unit_suspect, forget_suspect, realtime_disarmed, set_pinned, pinned, hold_landing, take_landing, release_landing, landing_held, held_back};
pub(crate) use domain_inputs::{domain_loaded, watch_kick, DockGate};
pub(crate) use patched::{told_resources, UNVERIFIED_PATCHES, unverified_why, PendingPatch, settle_verdicts};
pub(crate) use restart::{needs_landing_check, running_old_code, update_failed_at_call, recover_compile_ice, restart_begins, next_run_env, carry_restore, offer_restart, RESTART_CONFIRMED, check_failed_pending, patch_verified_event, patch_refused_event};
#[cfg(unix)]
pub(crate) use restart::{hand_over, hand_back, NATIVE_RECEIPTS, restart_state_file};
// (restart_parent.rs's Unix request, and the Unix tests)
#[cfg(any(target_os = "macos", target_os = "linux", all(test, unix)))]
pub(crate) use restart::write_new_private;
pub(crate) use session_log::{live_log_file, live_log, session_summary};
pub(crate) use streams::{apply_module_stream, finish_module_stream, forget_module_stream, hold_module_stream, module_stream_settled};
pub(crate) use driver::{input_paths, outside_packages, relax_vfs_note, read_by_program, own_source_file, live_edit_reaches};
pub(crate) use watcher::{note_watching, stamp};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rung {
    /// errors in the edit: nothing changed
    Refuse,
    /// installed as a patch group
    Patch,
    /// the edit needs a (state-preserving) restart; the running code is unchanged
    Restart,
}

impl Rung {
    pub fn name(self) -> &'static str {
        match self {
            Rung::Refuse => "refuse",
            Rung::Patch => "patch",
            Rung::Restart => "restart",
        }
    }
}

/// One edited file.
pub struct Edit {
    /// The running version's file index. `apply_update` also accepts u32::MAX
    /// for an unloaded source snapshot accompanying its edited module parent.
    pub file: u32,
    pub path: String,
    pub src: Vec<u8>,
}

/// What an installed edit changed besides fn bodies, for the program (std::relax::Changed): what
/// it built from code at run time it builds again by it (makepad's designs: an edit of a design's
/// text, or of a value it may read, reloads it; one of a layout or an item alone keeps what code
/// set).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Beyond {
    /// a const's or a static's value
    pub values: bool,
    /// a type's layout: a field added, removed or retyped, values moved to a new layout
    pub layouts: bool,
    /// an item added or removed
    pub items: bool,
    /// how items are declared: an attribute, a `macro_rules!`, a visibility
    pub declarations: bool,
}

impl Beyond {
    /// what an edit no classification saw may have changed: everything
    pub const ALL: Beyond = Beyond { values: true, layouts: true, items: true, declarations: true };

    fn kinds(self) -> [bool; 4] {
        [self.values, self.layouts, self.items, self.declarations]
    }
}

pub struct Outcome {
    pub rung: Rung,
    /// A compiler panic is a failed hot load even though a fresh load can take it.
    pub failure: Option<makepad_remote::hot::Outcome>,
    /// Number of authored items retained by partial composition.
    pub kept: usize,
    pub pending: bool,
    /// per edit: the file index now running for that path (the new version when applied)
    pub files: Vec<u32>,
    /// errors (refuse), reasons (restart), notes: what was kept and what was not (patch)
    pub lines: Vec<String>,
    /// installed functions
    pub names: Vec<String>,
    /// changed items (functions, consts, statics)
    pub changed: usize,
    /// Body definitions, including uninstantiated fns; None requires a full test run.
    pub test_changes: Option<Vec<DefId>>,
    /// what the edit changed besides fn bodies (std::relax::patched); ALL where it was not
    /// classified
    pub beyond: Beyond,
    /// the body owners whose bodies the edit changed (a test session lints them: test_edit)
    pub bodies: Vec<DefId>,
    /// per changed body (`bodies`), before this edit installed anything: the earliest time one of
    /// its slots or of the slots that inlined them (transitively) had code (Unix ms, jit.rs
    /// FnEntry::first_code_ns) and whether that code came with a call; None: no code yet
    pub first_code: Vec<(DefId, Option<(u64, bool)>)>,
    pub group: u32,
    /// ms: parse + classify, check, compile, install
    pub ms: [f64; 4],
    /// what rollback() needs to undo this patch group
    pub undo: Option<Undo>,
    /// scoreboard: [slots rebuilt (code that existed and was replaced), functions prepared ahead
    /// (compiled synchronously for the edit), of those taken from the disk cache, fns naming
    /// a removed/renamed field, of those the ones that use it]
    pub work: [usize; 5],
    /// a refused edit: the modules the file selection deferred whose outlines declare names its
    /// bodies did not resolve (apply_update loads them and applies the edit again)
    pub deferred: Vec<u32>,
}

/// A const's value an edit took out, and what it was computed from.
type SavedConst = ((DefId, Vec<TyId>), u64, jit::ConstOrigin);

/// The program state and dependencies to restore with an installed patch group's old code.
pub struct Undo {
    pub group: u32,
    /// (running file index before, after) per edited file
    pub versions: Vec<(u32, u32)>,
    pairs: Vec<Vec<(u32, u32)>>,
    added: Vec<DefId>,
    removed: Vec<DefId>,
    consts: Vec<SavedConst>,
    consts_hit: Vec<DefId>,
    adts: Vec<(DefId, crate::tcx::AdtT)>,
    variants: Vec<(DefId, Vec<DefId>)>,
    const_failed: Vec<(DefId, Vec<TyId>)>,
    full_inputs: bool,
    /// a const edit moved the code keys: they follow the rollback's text
    rekeyed: bool,
    // Lead decision 52 (R1): the crates a declaration publication reached (None: all).
    scope: Option<Vec<bool>>,
    /// the imports the edit unbound (its removed `use` items) or resolved again (theirs had gone)
    uses: Vec<crate::program::UseUndo>,
    /// the items of the traits the edit changed, in their order before it
    traits: Vec<(usize, Vec<DefId>)>,
    /// the fns the edit declared again (a type their signature names moved)
    redeclared: Vec<DefId>,
    /// Reverse inline edges removed when rebuilding the group and rebinding its closures.
    copies_before: Vec<(u32, Vec<u32>)>,
    /// SPCS: (alias, the exemplar whose code it ran) of the aliases the patch built their own
    /// code: a rollback makes them aliases again while that exemplar's code may still run
    pub detached_aliases: Vec<(u32, u32)>,
    /// SPCS: the slots the patch made that became aliases (of code it may have built): a
    /// rollback detaches them
    pub attached_aliases: Vec<u32>,
    /// the coroutines' poll functions first lowered by the edit
    coros: Vec<u32>,
}

/// Return a published group to its previous program and installed bodies.
///
/// # Safety
/// The caller pins the running unit and supplies its own undo record.
pub unsafe fn rollback(up: *mut Unit, undo: Undo, why: &str) -> Result<Vec<String>, RollbackRestart> {
    if (&*up).hydrate.pool_bridge().is_none() {
        return undo::rollback(up, undo, why);
    }
    crate::owner::call(crate::owner::Class::Program, || {
        let names = undo::rollback(up, undo, why)?;
        // A reverted declaration must disappear from the projected solver
        // before any further compilation on the owner.
        let _front = jit::front_write();
        (*up).advance_pool_types();
        Ok(names)
    })
}

fn ms(t0: Instant) -> f64 {
    t0.elapsed().as_secs_f64() * 1e3
}

// ------------------------------------------------------------------ the live driver in apps

/// `makepad run` of a working tree: a watcher thread polls the program's own source files (not
/// std's, not registry/git dependencies) and applies each settled save as one transaction.
/// Body-class patches are type-safe to install while the program runs (hotreload.md §9.2), so
/// they apply at once; other edits print their rung and reason. Every outcome is one line on
/// stderr ("relax live: ...").
#[path = "reload_inputs.rs"]
mod inputs;
#[path = "reload_git.rs"]
mod git;
pub use inputs::{Inputs, PendingInputs};
#[path = "reload_host.rs"]
pub mod host;
pub use host::{set_loader_package, snapshot_loader};

// ------------------------------------------------------------------ the warm test server's look

/// What one look of [`TestSync`] did.
#[cfg(unix)]
pub(crate) enum TestStep {
    /// the program runs what the files say
    Same,
    /// patched and borrow-checked: the fns whose bodies changed. `everything`: why their recorded
    /// reach does not say which tests they reach
    Patched { changed: Vec<DefId>, everything: Option<String>, items: usize, ms: f64 },
    /// the edit does not compile: its errors, but those printed already. `broken`: why the program
    /// takes no further edit
    Refused { errors: Vec<String>, broken: Option<String> },
    /// only a fresh process runs these files as `makepad test` does
    Restart(String),
}

/// A warm test server's sources (test_serve.rs), compared with the program on request and between
/// its runs: the watcher's transaction without its thread. Every look stamps every file, so a save
/// made right before a request is in it. A stamp is recorded only where the file holds the running text.
#[cfg(unix)]
pub(crate) struct TestSync {
    inputs: Inputs,
    std_dir: String,
    /// (path, running file index, the stamp its running text had)
    files: Vec<WatchFile>,
    /// what the build scripts read: files, or folders with all in them, and whether the script
    /// makes nothing but its crates' source stamp of it
    script_roots: Vec<(String, bool)>,
    scripts: std::collections::BTreeMap<String, (inputs::Stamp, bool)>,
    /// what the tests read as they ran
    reads: std::collections::HashMap<String, inputs::Stamp>,
    since: std::time::SystemTime,
    loads: u64,
    late: u64,
}

/// A write within the clock tick of an earlier one leaves its stamp as it was: a stamp this fresh
/// is not recorded, and the next look compares the text.
#[cfg(unix)]
const STAMP_SETTLED: std::time::Duration = std::time::Duration::from_secs(1);

/// The files a build script's `rerun-if-changed` of `path` covers.
#[cfg(unix)]
fn script_files(path: &str, stamped: bool, out: &mut std::collections::BTreeMap<String, (inputs::Stamp, bool)>) {
    let Ok(entries) = std::fs::read_dir(path) else {
        let only = out.get(path).is_none_or(|f| f.1) && stamped;
        out.insert(path.to_string(), (stamp(path), only));
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        // (a link to a folder is not followed: it may lead back here)
        if name == "target" || name.to_string_lossy().starts_with('.') || e.file_type().is_ok_and(|t| t.is_symlink()) && e.path().is_dir() { continue; }
        script_files(&e.path().to_string_lossy(), stamped, out);
    }
}

#[cfg(unix)]
impl TestSync {
    /// `scripts`: the paths the graph's build scripts read (`script_roots`); `since`: when the
    /// process started.
    pub(crate) unsafe fn new(up: *mut Unit, mut inputs: Inputs, scripts: Vec<(String, bool)>, since: std::time::SystemTime) -> TestSync {
        // (no watcher will answer for this session's inputs)
        watch_gone();
        let std_dir = std::env::var("RELAX_STD").unwrap_or_default();
        let mut files = build_watch_files(up, &mut inputs, &std_dir);
        // (a save in the clock tick of the text the program read: a source's next look compares)
        for f in files.iter_mut().filter(|f| f.1 != u32::MAX && matches!(inputs.paths.get(&f.0).map(|p| &p.1), Some(inputs::Kind::Source) | None)) {
            if f.2.is_some_and(|st| st.0.checked_add(STAMP_SETTLED).is_none_or(|settled| settled > since)) { f.2 = DEFERRED_INVALID_STAMP; }
        }
        let mut s = TestSync { inputs, std_dir, files, scripts: Default::default(), script_roots: scripts, reads: Default::default(), since,
            loads: jit::DEFERRED_LOADS.load(Ordering::Relaxed), late: u64::MAX };
        for path in crate::native_macros::paths() { s.add_input(path); }
        for (root, stamped) in &s.script_roots { script_files(root, *stamped, &mut s.scripts); }
        for (st, _) in s.scripts.values_mut() { if st.is_some_and(|st| st.0 >= since) { *st = DEFERRED_INVALID_STAMP; } }
        s.add_included();
        s
    }

    /// An input that is no source of the program: one written since the process started may not be
    /// what it read.
    fn add_input(&mut self, path: String) {
        if self.files.iter().any(|f| f.0 == path) { return; }
        let st = stamp(&path);
        self.files.push((path, u32::MAX, if st.is_some_and(|st| st.0 < self.since) { st } else { DEFERRED_INVALID_STAMP }));
    }

    fn add_included(&mut self) {
        let late = crate::sip::late_count();
        if std::mem::replace(&mut self.late, late) == late { return; }
        for path in included_files(&self.std_dir) { self.add_input(path); }
    }

    /// The file versions the program runs now, and the files it loaded since the last look.
    unsafe fn refresh(&mut self, up: *mut Unit) {
        let mut loaded = crate::owner::call(crate::owner::Class::Program, || (&*up).prog.current_source_files(|p| own_source(p, &self.std_dir)));
        for f in &mut self.files { f.1 = loaded.remove(&f.0).unwrap_or(u32::MAX); }
        self.files.extend(loaded.into_iter().filter(|(p, _)| crate::vfs::is_file(p)).map(|(p, file)| (p, file, DEFERRED_INVALID_STAMP)));
    }

    /// Brings the program to what the files say now. No program thread runs.
    pub(crate) unsafe fn step(&mut self, up: *mut Unit) -> TestStep {
        use inputs::Kind;
        let started = Instant::now();
        let loads = jit::DEFERRED_LOADS.load(Ordering::Relaxed);
        if std::mem::replace(&mut self.loads, loads) != loads { self.refresh(up); }
        self.add_included();
        let mut scripts = Default::default();
        for (root, stamped) in &self.script_roots { script_files(root, *stamped, &mut scripts); }
        if scripts != self.scripts {
            // A source stamp (libs/relax/self_stamp.rs) names the build's sources and tells no
            // test what a body does: a patch keeps the one the program was built with, as live
            // editing does.
            let sources: std::collections::HashSet<&str> = self.files.iter().filter(|f| f.1 != u32::MAX).map(|f| f.0.as_str()).collect();
            let moved = scripts.iter().find(|(p, st)| self.scripts.get(*p) != Some(st) && !(st.1 && sources.contains(p.as_str())))
                .or_else(|| self.scripts.iter().find(|(p, _)| !scripts.contains_key(*p)));
            if let Some((path, _)) = moved { return TestStep::Restart(format!("{}: a build script reads it", short_path(path))); }
        }
        let included: std::collections::HashSet<String> = included_files(&self.std_dir).into_iter().collect();
        let mut edits = Vec::new();
        let mut graph = false;
        for f in &mut self.files {
            let now = stamp(&f.0);
            if now == f.2 { continue; }
            let what = short_path(&f.0);
            match self.inputs.paths.get(&f.0).map(|p| &p.1) {
                // a package's own folder may have got a build.rs or another target
                Some(Kind::SourceDirectory(package)) => { graph |= *package == f.0; f.2 = now; continue; }
                Some(Kind::Manifest) if f.0.ends_with("Cargo.lock") => { graph = true; f.2 = now; continue; }
                Some(Kind::Manifest) => return TestStep::Restart(format!("{what} changed")),
                Some(Kind::Build) => return TestStep::Restart(format!("{what}: a build script changed")),
                Some(Kind::Provided | Kind::Std | Kind::Runner) => return TestStep::Restart(format!("{what}: part of the compiler or std")),
                Some(Kind::Source) | None => {}
            }
            if included.contains(&f.0) { return TestStep::Restart(format!("{what}: the program includes it")); }
            if crate::native_macros::owns_path(&f.0) { return TestStep::Restart(format!("{what}: a proc macro's source")); }
            let settled = |st: inputs::Stamp| if st.is_some_and(|st| st.0.elapsed().is_ok_and(|age| age >= STAMP_SETTLED)) { st } else { DEFERRED_INVALID_STAMP };
            if f.1 == u32::MAX {
                if crate::owner::call(crate::owner::Class::Program, || (&*up).prog.skipped_module_of(&f.0).is_some()) {
                    return TestStep::Restart(format!("{what}: its module is not loaded yet"));
                }
                f.2 = now;
                continue;
            }
            let Ok(src) = crate::vfs::read(&f.0) else { return TestStep::Restart(format!("{what} is gone")) };
            let same = crate::owner::call(crate::owner::Class::Program, || {
                let pf = &(&*up).prog.files[f.1 as usize];
                pf.src[..pf.src_len as usize] == src[..]
            });
            if same { f.2 = settled(now); } else { edits.push(Edit { file: f.1, path: f.0.clone(), src }); }
        }
        if graph && self.inputs.graph_moved(&(&*up).prog.session) { return TestStep::Restart("the Cargo graph changed".into()); }
        if edits.is_empty() { return TestStep::Same; }
        let what = edits.iter().map(|e| short_path(&e.path)).collect::<Vec<_>>().join(", ");
        let mut o = apply_update(up, edits);
        let step = self.settle(up, &what, &mut o, started);
        self.refresh(up);
        step
    }

    unsafe fn settle(&mut self, up: *mut Unit, what: &str, o: &mut Outcome, started: Instant) -> TestStep {
        let first = |o: &Outcome| o.lines.first().and_then(|l| l.lines().next()).unwrap_or("not a change of fn bodies alone").to_string();
        if o.rung == Rung::Restart || o.failure.is_some() || internal_failure(&o.lines) { return TestStep::Restart(format!("{what}: {}", first(o))); }
        if o.rung == Rung::Refuse {
            // what live editing alone refuses is a fresh build's to judge
            if !o.lines.iter().any(|l| l.contains("error")) { return TestStep::Restart(format!("{what}: {}", first(o))); }
            return TestStep::Refused { errors: std::mem::take(&mut o.lines), broken: None };
        }
        let Some(changed) = o.test_changes.clone().filter(|_| o.kept == 0 && !o.pending && held_items(o).is_empty()) else {
            return TestStep::Restart(format!("{what}: {}", first(o)));
        };
        let read = crate::owner::call(crate::owner::Class::Program, || patched_bodies(&*up, &changed));
        let everything = match read {
            Ok(everything) => everything,
            Err(why) => return TestStep::Restart(format!("{what}: {why}")),
        };
        let check = crate::owner::call(crate::owner::Class::Program, || crate::check::live_lints(&(*up).prog, &(*up).tcx, &o.bodies));
        let (mut errors, warnings): (Vec<String>, Vec<String>) = check.lints.into_iter().partition(|l| l.trim_start().starts_with("error"));
        for w in warnings { std::eprintln!("{w}"); }
        errors.extend(check.borrows.into_iter().map(|(_, e)| e));
        let Some(undo) = o.undo.take() else {
            // (nothing was installed: a comment, a fn no build holds)
            let broken = (!errors.is_empty()).then(|| "the refused text could not be taken back".to_string());
            return if errors.is_empty() { TestStep::Patched { items: changed.len(), changed, everything, ms: ms(started) } } else { TestStep::Refused { errors, broken } };
        };
        if !errors.is_empty() {
            let broken = rollback(up, undo, "the borrow checker rejected it").err().map(|r| r.why);
            return TestStep::Refused { errors, broken };
        }
        // SPEC-V: the slots it installed wait for the checker's verdict before a test runs them
        let ids = crate::owner::call(crate::owner::Class::Program, || unverified_patch(up, o.group));
        if !ids.is_empty() {
            let mut undos = vec![undo];
            UNVERIFIED_PATCHES.fetch_add(1, Ordering::AcqRel);
            let mut pending = vec![PendingPatch { group: o.group, what: what.to_string(), ids: ids.clone(), event_seq: crate::inspect::events::last_seq(), installed: Instant::now(), asked: Vec::new(), held: Vec::new() }];
            while !pending.is_empty() {
                if !settle_verdicts(up, &mut pending, &mut undos).is_empty() { return TestStep::Refused { errors: Vec::new(), broken: None }; }
                if !pending.is_empty() { std::thread::sleep(std::time::Duration::from_millis(1)); }
            }
            // (a rejected group whose rollback was refused names no version either)
            let rejected = crate::owner::call(crate::owner::Class::Program, || ids.iter().any(|&id| {
                // (a twin is its base's body, as in settle_verdicts)
                let of = match *(&*up).fns[id as usize].key() { FnKey::Plain(b) | FnKey::Ctfe(b) => b, _ => id };
                matches!((&*up).verdict_state(of), crate::jit::Verdict::Failed(_))
            }));
            if rejected { return TestStep::Refused { errors: Vec::new(), broken: Some("a rejected patch could not be taken back".into()) }; }
        }
        TestStep::Patched { items: changed.len(), changed, everything, ms: ms(started) }
    }

    /// Stamps what the program read so far (its std's own look: fixtures, listed folders), after a
    /// run that began at `began`. A file written since is taken as changed.
    pub(crate) fn note_reads(&mut self, began: std::time::SystemTime) {
        let target = crate::resolve::target_dir(&crate::run::workspace_dir()).map(std::path::PathBuf::from).ok();
        let temp = std::env::temp_dir();
        let g = PROGRAM_READS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(r) = g.as_ref() else { return };
        for path in r.paths.keys().chain(r.dirs.keys()) {
            let p = std::path::Path::new(path);
            if target.as_ref().is_some_and(|t| p.starts_with(t)) || p.starts_with(&temp) || ["/proc", "/sys", "/dev"].iter().any(|d| p.starts_with(d)) { continue; }
            let st = stamp(path);
            self.reads.insert(path.clone(), if st.is_some_and(|st| st.0 >= began) { DEFERRED_INVALID_STAMP } else { st });
        }
    }

    /// A file or folder the tests read that changed since.
    pub(crate) fn read_moved(&self) -> Option<String> {
        self.reads.iter().find(|(p, st)| stamp(p) != **st).map(|(p, _)| short_path(p))
    }
}

#[cfg(unix)]
fn short_path(path: &str) -> String {
    let mut parts: Vec<&str> = path.rsplit('/').take(2).collect();
    parts.reverse();
    parts.join("/")
}

/// Whether the reach recorded before a patch of the bodies `changed` says which tests they reach:
/// Ok(Some(why)) where every test may, Err(why) where only a fresh build is `makepad test`'s.
#[cfg(unix)]
unsafe fn patched_bodies(u: &Unit, changed: &[DefId]) -> Result<Option<String>, String> {
    use relax_types::lint::{level, Level};
    let prog = &u.prog;
    let mut everything = None;
    for &d in changed {
        let def = prog.def(d);
        let f = &prog.files[def.file as usize];
        let it = f.ast.item(def.item);
        let crate::ast::ItemKind::Fn(sig, ..) = it.kind else { return Err(format!("`{}` is no fn", prog.def_path(d))) };
        // (a value it computed at compile time may be anywhere)
        if f.ast.fn_sig(sig).konst { return Err(format!("`{}` is a const fn", prog.def_path(d))); }
        // An edit moves these lints anywhere in the crate; denied, they fail its build.
        let root = prog.mods[prog.crates[def.krate as usize].root_mod as usize].def;
        for lint in [&relax_types::lint_dead::DEAD_CODE, &relax_types::lint_imports::UNUSED_IMPORTS, &relax_types::lint_early::UNUSED_MACROS] {
            if [root, d].iter().any(|&at| level(prog, at, lint) >= Level::Deny) {
                return Err(format!("the crate denies `{}`, which its whole check finds", lint.name));
            }
        }
        // Items in a body are reached as definitions of their own.
        let text = String::from_utf8_lossy(&f.src[it.lo as usize..it.hi as usize]);
        let body = text.split_once('{').map_or("", |b| b.1);
        let words = |w: &str| body.match_indices(w).any(|(at, _)| {
            let edge = |c: Option<char>| !c.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '\'');
            edge(body[..at].chars().next_back()) && edge(body[at + w.len()..].chars().next())
        });
        if ["static", "thread_local"].into_iter().any(words) { return Err(format!("`{}` holds a static", prog.def_path(d))); }
        if ["fn", "impl", "trait", "macro_rules"].into_iter().any(words) { everything = Some(format!("`{}` holds items of its own", prog.def_path(d))); }
    }
    Ok(everything)
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    host::reset_statics();
    edited::reset_statics();
    landing::reset_statics();
    restart::reset_statics();
    stored::reset_statics();
    driver::reset_statics();
    domain_inputs::reset_statics();
    patched::reset_statics();
    closures::reset_statics();
    holding::reset_statics();
    streams::reset_statics();
}
