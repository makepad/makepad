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
pub use transaction::{apply, apply_with_sources, apply_update};
pub use domain_inputs::{HELD_NO_RUN, inputs_wake, domain_stopping, sources_changed, __relax_live_edit_enabled, __relax_on_patch};
pub use patched::{patches_installed, __relax_patched_files, restart_keeps_state, restart_with_state, __relax_restart_supported, __relax_restart_requested, __relax_restart_reason, __relax_restored_state, __relax_restart_saved_ms, __relax_hot_load_failed, __relax_restart_now, observations_verified};
pub use restart::{restart_run, recover_hot_failure, set_restart_begins, set_before_exec, CRASHED_SOURCES_CHANGED, offer_restart_after_crash, relaunch_pending, relaunch_process, inspect_asker, relaunch_asked, restart_pending, restart_pending_since, loaded_heads};
pub use session_log::{__relax_live_log};
pub use streams::{restart_symbol, apply_stream, __relax_live_stream};
pub use driver::{start_watcher, watches};
pub(crate) use tracing::{reload_trace, live_trace, trace_input, trace_sub, trace_count, gandalf_app_roots};
pub(crate) use diff::{Change, Plan, complete_prefix, first_tok_at, hash_tokens};
pub(crate) use holding::{HELD, held_items};
#[cfg(test)]
pub(crate) use holding::NOT_HELD;
#[cfg(test)]
pub(crate) use edited::gandalf_keeps;
pub(crate) use classifier::{pair_items, classify};
pub(crate) use includes::{ExpIncludes, IncludeBase, include_edits, include_unmatched};
pub(crate) use edited::{edited_crates, save_seen, program_edits, crates_seeing_edit, gandalf_carries};
pub(crate) use stored::{retired_text, over_retired, may_hold_code, lowered_now, UNLOWERED_PARENTS, slot_shown};
pub(crate) use closures::{made_late, late_held, compile_reachable, compile_reachable_from, module_own};
pub(crate) use transaction::{apply_full};
pub(crate) use landing::{mark_unit_suspect, unit_suspect, realtime_disarmed, set_pinned, pinned, hold_landing, take_landing, release_landing, landing_held};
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
pub(crate) use watcher::{stamp};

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

/// The program state and dependencies to restore with an installed patch group's old code.
pub struct Undo {
    pub group: u32,
    /// (running file index before, after) per edited file
    pub versions: Vec<(u32, u32)>,
    pairs: Vec<Vec<(u32, u32)>>,
    added: Vec<DefId>,
    removed: Vec<DefId>,
    consts: Vec<((DefId, Vec<TyId>), u64)>,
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
