//! Relax's borrow checker (plans/relax-borrowck.md): rustc's move / initialization / borrow
//! rules on a MIR-like IR (BIR) built from typeck::Body, run lazily.

pub mod driver;
pub mod fast_path;
pub mod borrowck_errors;
pub mod check;
pub mod diagnostics;
pub mod field_views;
pub mod mir_nll;
pub mod polonius;
pub mod root_cx;
#[cfg(test)]
mod check_tests;
mod used_muts;
pub use check::mir_borrowck;
pub mod borrow_set;
pub mod dataflow;
#[cfg(test)]
mod dataflow_tests;
pub mod def_use;
pub mod path_utils;
pub mod place_ext;
pub mod places_conflict;
pub mod prefixes;
#[cfg(test)]
mod places_tests;
pub mod body;
pub mod lazy;
pub mod event;
pub mod universal_regions;
pub mod region_infer;
pub mod constraints;
pub mod handle_placeholders;
pub mod implied_bounds;
pub mod type_check;
pub mod infer_ctxt;
pub mod renumber;

use crate::program::Program;
use crate::tcx::Tcx;
use crate::typeck::Body;

pub struct Verdict {
    /// Structured diagnostics shared by checker consumers.
    pub errors: Vec<event::BorrowError>,
    /// bodies (fn + closures) a failure inside the borrow check left unchecked, with why: a MIR bug, an
    /// internal error, a type op that failed with no error to explain it (the check reports each as an
    /// internal error: rustc's delayed bug)
    pub unchecked: Vec<String>,
    /// bodies holding a construct the MIR builder does not express (inline asm, custom MIR, C-variadic, ..),
    /// with which: not borrow-checked, a known gap the check names
    pub unsupported: Vec<String>,
    /// relaxed crates: conflicts accepted only with field views (rustc would reject them)
    pub fv_only: Vec<event::BorrowError>,
    /// the field borrows (MIR spans and places) the export to rustc rewrites (field_views::edit)
    pub fv_records: Vec<field_views::FvRecordRaw>,
    /// conflicts accepted by Polonius / disjoint indices, with their export facts (field_views::edit)
    pub relaxed_records: Vec<field_views::RelaxedRecord>,
    pub bodies: usize,
}

/// Mode from RELAX_BORROWCK: "off" disables the checker.
pub fn enabled(options: &crate::options::Options) -> bool {
    options.borrowck != crate::options::Borrowck::Off
}

/// The identity args of a generic fn (its own params): a polymorphic check.
pub fn identity_args(tcx: &Tcx, prog: &Program, def: crate::program::DefId) -> Option<Vec<crate::types::TyId>> {
    Some(tcx.fn_sig(prog, def)?.generic_indices().identity_types_consts(&tcx.tys))
}

/// Completed checks release their body-owned caches before acknowledging settlement.
pub fn settle() -> std::sync::mpsc::Receiver<u64> {
    lazy::settle()
}

/// Each body's environment owns its dependent type-query caches.
pub fn check_body(cx: &crate::tcx::EvalCx<'_>, prog: &Program, tcx: &Tcx, body: &Body) -> Verdict {
    check_body_in(cx, prog, tcx, body, None)
}

/// `check_body` with the callee summaries of a caller's summary context. The one entry every
/// caller reaches: see driver.rs.
pub fn check_body_in(cx: &crate::tcx::EvalCx<'_>, prog: &Program, tcx: &Tcx, body: &Body, fv_cx: Option<&std::rc::Rc<field_views::SummaryCx>>) -> Verdict {
    crate::preempt::point();
    let _cost_borrowck = relax_codegen::fncost::phase(2);
    let checkpoint = tcx.dcx.checkpoint();
    let mut result = driver::check_root(cx, prog, tcx, body, fv_cx);
    if !result.errors.is_empty() || !body.errors.is_empty() { tcx.dcx.note_reported_error(); }
    let crate::infer::diagnostics::Taken { errors, warnings, drained } = tcx.dcx.take_since(checkpoint);
    let push = |result: &mut Verdict, cause: crate::next_solver::fulfill::ObligationCause, message: String| {
        let owner = if cause.body_id == crate::program::NO_DEF { body.def } else { cause.body_id };
        let mut diagnostic = diagnostics::Diag::new("", crate::mir::Span { file: prog.def(owner).file, lo: cause.span, hi: cause.span }, message);
        diagnostic.labels.push((diagnostic.span, String::new(), true));
        result.errors.push(diagnostics::capture(prog, owner, &diagnostic));
    };
    for error in errors { push(&mut result, error.cause, error.message); }
    // the session's drain took this check's only error: it is still not clean
    if let (true, Some(d)) = (result.errors.is_empty(), drained) {
        let owner = if d.cause.body_id == crate::program::NO_DEF { body.def } else { d.cause.body_id };
        let message = crate::typeck::previous_errors_summary(prog, prog.def(owner).file, &d, crate::infer::diagnostics::Untaken::Delivered);
        push(&mut result, d.cause, message);
    }
    for warning in warnings { eprintln!("warning: {}", warning.message); }
    result
}

/// An anonymous constant that is a body owner of its own (typeck-audit 1.27) is const-checked
/// alone: rustc_const_eval check_consts on its MIR.
pub fn check_anon_const(cx: &crate::tcx::EvalCx<'_>, prog: &Program, tcx: &Tcx, body: &Body, expr: crate::ast::ExprId) -> Vec<event::BorrowError> {
    driver::check_anon_const(cx, prog, tcx, body, expr)
}

/// RELAX_BORROWCK=moves: only the move / initialization checks (no regions).
pub fn regions_enabled(options: &crate::options::Options) -> bool {
    options.borrowck != crate::options::Borrowck::Moves
}

/// `RELAX_BORROWCK_ALL=1 makepad check <pkg>`: type-check and borrow-check every fn with a body
/// in every crate of the graph except Relax's std (generic ones polymorphically); prints the
/// diagnostics and a summary. The makepad false-positive gate.
pub fn check_all(prog: &Program, tcx: &Tcx, with_std: bool) -> usize {
    let options = &prog.session.clone().options;
    let skip_generic = options.borrowck_all == crate::options::BorrowckAll::Nongeneric;
    use crate::program::DefKind;
    let std_crates: Vec<u32> = ["core", "alloc", "std"].iter().filter_map(|n| prog.crates.iter().position(|c| prog.syms.str(c.name) == *n).map(|i| i as u32)).collect();
    let mut n_fns = 0usize;
    let mut n_typeck_fail = 0usize;
    let mut n_bodies = 0usize;
    let mut errors = 0usize;
    let mut unchecked: std::collections::BTreeMap<String, usize> = Default::default();
    let mut unchecked_ex: std::collections::BTreeMap<String, String> = Default::default();
    let t0 = relax_session::clock::cpu_ns();
    let mut bck_ns = 0u64;
    let only = options.borrowck_only.clone();
    for owner in body::owners(prog) {
        let def = owner.owner;
        let d = prog.def(def);
        if !with_std && std_crates.contains(&d.krate) { continue; }
        if let Some(o) = &only {
            if !prog.def_path(def).contains(o.as_str()) {
                continue;
            }
        }
        n_fns += 1;
        let args = owner.identity_args(prog, tcx);
        if skip_generic && (!args.is_empty() || prog.def(d.parent).kind == DefKind::Trait) {
            continue;
        }
        // rustc_borrowck/src/lib.rs:115 and root_cx.rs: bodies are checked with
        // identity arguments and their analysis predicates, before codegen's
        // instantiate_mir_and_normalize_erasing_regions.
        let body = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tcx.typeck(prog, def)));
        let body = match body {
            Ok(b) if b.errors.is_empty() => b,
            r => {
                if std::env::var_os("RELAX_BORROWCK_TYFAIL").is_some() {
                    match &r {
                        Ok(b) => eprintln!("relax borrowck: typeck failed polymorphically: {}: {}", prog.def_path(def), b.errors.first().map(|e| e.as_str()).unwrap_or("")),
                        Err(_) => eprintln!("relax borrowck: typeck panicked polymorphically: {}", prog.def_path(def)),
                    }
                }
                n_typeck_fail += 1;
                continue;
            }
        };
        let c0 = relax_session::clock::cpu_ns();
        let v = check_body(&crate::tcx::EvalCx::new(prog, &tcx, crate::tcx::TypingEnv::fully_monomorphized(&prog), &crate::tcx::EvalState::new()), prog, tcx, &body);
        note_verdict(&v);
        bck_ns += relax_session::clock::cpu_ns() - c0;
        n_bodies += v.bodies;
        for u in v.unchecked.iter().chain(&v.unsupported) {
            let why = u.rsplit(": ").next().unwrap_or("").to_string();
            *unchecked.entry(why.clone()).or_insert(0) += 1;
            unchecked_ex.entry(why).or_insert_with(|| u.clone());
        }
        for e in &v.errors {
            println!("{}", e.render());
        }
        errors += v.errors.len();
    }
    if options.verbose {
        eprintln!("relax borrowck: {} owners ({} failed typeck polymorphically), {} bodies, {} errors; borrowck cpu {:.1} ms, total {:.1} ms", n_fns, n_typeck_fail, n_bodies, errors, bck_ns as f64 / 1e6, (relax_session::clock::cpu_ns() - t0) as f64 / 1e6);
        for (k, n) in &unchecked {
            eprintln!("relax borrowck: unchecked {:>6}  {}   e.g. {}", n, k, unchecked_ex.get(k).map_or("", |s| s.as_str()));
        }
    }
    if fast_path::stats_enabled() { eprintln!("{}", fast_path::format_stats()); }
    if fast_path::verify_enabled() {
        eprintln!("{}", fast_path::verify_summary());
        errors += fast_path::FAST_PATH_VERIFY_FAILS.load(std::sync::atomic::Ordering::Relaxed) as usize;
    }
    finish_check(prog);
    errors
}

pub fn clear_verdict_notes() {
    FV_ONLY.lock().unwrap_or_else(|e| e.into_inner()).clear();
    FV_RECORDS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    RELAXED_RECORDS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

static FV_ONLY: relax_session::sync::Mutex<Vec<event::BorrowError>> = relax_session::sync::Mutex::new(Vec::new());
static FV_RECORDS: relax_session::sync::Mutex<Vec<field_views::FvRecordRaw>> = relax_session::sync::Mutex::new(Vec::new());
static RELAXED_RECORDS: relax_session::sync::Mutex<Vec<field_views::RelaxedRecord>> = relax_session::sync::Mutex::new(Vec::new());

/// `makepad check`: remember a verdict's field-view-only acceptances (relaxed crates).
pub fn note_verdict(v: &Verdict) {
    if !crate::body_facts::record(|f| {
        f.fv_only.extend(v.fv_only.iter().cloned());
        f.fv_records.extend(v.fv_records.iter().cloned());
        f.relaxed_records.extend(v.relaxed_records.iter().cloned());
    }) {
        FV_ONLY.lock().unwrap_or_else(|e| e.into_inner()).extend(v.fv_only.iter().cloned());
        FV_RECORDS.lock().unwrap_or_else(|e| e.into_inner()).extend(v.fv_records.iter().cloned());
        RELAXED_RECORDS.lock().unwrap_or_else(|e| e.into_inner()).extend(v.relaxed_records.iter().cloned());
    }
}

/// Publishes one owner's acceptance notes before the check reports or exports relaxed code.
pub(crate) fn merge_verdict_notes(fv_only: Vec<event::BorrowError>, fv_records: Vec<field_views::FvRecordRaw>, relaxed_records: Vec<field_views::RelaxedRecord>) {
    if !fv_only.is_empty() { FV_ONLY.lock().unwrap_or_else(|e| e.into_inner()).extend(fv_only); }
    if !fv_records.is_empty() { FV_RECORDS.lock().unwrap_or_else(|e| e.into_inner()).extend(fv_records); }
    if !relaxed_records.is_empty() { RELAXED_RECORDS.lock().unwrap_or_else(|e| e.into_inner()).extend(relaxed_records); }
}

/// Whether the check's bodies accepted anything only relaxed Rust allows (field views, Polonius,
/// disjoint indices: what `finish_check` reports): such a check's verdicts are not stored
/// (check_reuse.rs: its report is the whole check's).
pub fn relaxed_pending() -> bool {
    !FV_ONLY.lock().unwrap_or_else(|e| e.into_inner()).is_empty() || !RELAXED_RECORDS.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// End of `makepad check`: the "accepted only with field views" report (what rustc would reject)
/// and, with RELAX_FV_EXPORT=<dir>, the rewritten sources for rustc.
pub fn finish_check(prog: &Program) {
    let fvo = std::mem::take(&mut *FV_ONLY.lock().unwrap_or_else(|e| e.into_inner()));
    let recs = std::mem::take(&mut *FV_RECORDS.lock().unwrap_or_else(|e| e.into_inner()));
    // Polonius / disjoint-index acceptances: one relaxed note each (`--strict-report`), with the
    // structured edits `makepad fix --to-strict` applies when a rewrite is known.
    let relaxed = std::mem::take(&mut *RELAXED_RECORDS.lock().unwrap_or_else(|e| e.into_inner()));
    for n in field_views::edit::plan_relaxed(prog, &relaxed) { crate::relaxed::note(n); }
    if !fvo.is_empty() {
        eprintln!("relax check: {} conflict(s) accepted only in relaxed Rust (field views, extended two-phase borrows, Polonius, disjoint indices; rustc would reject them):", fvo.len());
        // The body phase's list comes in owner order (body_facts::merge).
        for d in &fvo {
            eprintln!("{}", d.render());
        }
    }
    if let Ok(dir) = std::env::var("RELAX_FV_EXPORT") {
        for r in field_views::edit::plan(prog, &recs) {
            let path = &prog.file_paths[r.file as usize];
            let rel = path.trim_start_matches('/');
            let out = std::path::Path::new(&dir).join(rel);
            if let Some(p) = out.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            let pf = &prog.files[r.file as usize];
            let _ = std::fs::write(&out, crate::relaxed::apply(&pf.src[..pf.src_len as usize], &r.edits).0);
            for a in &r.applied {
                eprintln!("relax fv-export: {}", a);
            }
            for s in &r.skipped {
                eprintln!("relax fv-export: skipped {}", s);
            }
            eprintln!("relax fv-export: wrote {}", out.display());
        }
    }
}

/// Field-view summaries of fn instances (for live patches: before / after an edit).
pub fn summaries_of(prog: &Program, tcx: &Tcx, insts: &[(crate::program::DefId, Vec<crate::types::TyId>)]) -> Vec<Vec<field_views::Summary>> {
    summaries_with(prog, tcx, insts, None)
}

/// `summaries_of` in a caller's summary context (the live edit session's, `field_views::SummaryCx`).
pub fn summaries_with(prog: &Program, tcx: &Tcx, insts: &[(crate::program::DefId, Vec<crate::types::TyId>)], fv_cx: Option<&std::rc::Rc<field_views::SummaryCx>>) -> Vec<Vec<field_views::Summary>> {
    field_views::summaries_with(prog, tcx, &driver::MirBodies::new(prog, tcx), insts, fv_cx)
}

/// "mut {self.n}, ref {self.items}" for a summary of param `k` of `d`.
pub fn describe_summary(prog: &Program, tcx: &Tcx, d: crate::program::DefId, k: usize, s: &field_views::Summary) -> String {
    field_views::describe_summary(prog, tcx, d, k, s)
}

#[cfg(test)]
mod settle_tests {
    use super::*;

    #[test]
    fn settle_acknowledges_without_a_background_worker() {
        assert_eq!(settle().recv().unwrap(), 0);
    }
}

#[cfg(test)]
mod implied_bounds_tests;
#[cfg(test)]
mod type_check_tests;
#[cfg(test)]
mod root_cx_tests;
#[cfg(test)]
pub(crate) mod mir_source_tests;
#[cfg(test)]
mod lint_scope_tests;

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    fast_path::reset_statics();
    event::reset_statics();
    lazy::reset_statics();
    reset(&FV_ONLY, relax_session::sync::Mutex::new(Vec::new()));
    reset(&FV_RECORDS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&RELAXED_RECORDS, relax_session::sync::Mutex::new(Vec::new()));
}
