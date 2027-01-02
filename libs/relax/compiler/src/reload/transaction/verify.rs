//! The candidate program's checks, while a refusal can still install nothing: types,
//! contracts, the sandbox's rules and the borrow checker.

use super::*;

/// Type-checks every changed body and live instance. Returns the checked bodies and the search
/// the effect directives made.
pub(super) fn typecheck_candidate(u: &mut Unit, const_defs: &[DefId], body_defs: &[DefId], tables: &Tables, before: &BeforeCommit, effects_before: Option<&EffectsSession>, found: &mut Findings) -> (Vec<crate::typeck::Body>, Option<effects::EffectsSearch>) {
    let Tables { added_defs, .. } = tables;
    let BeforeCommit { held_defs, .. } = before;
    let Findings { errs, real, as_restart, types_unapplied, .. } = found;
    let mut checked_bodies = Vec::new();
    let mut effects_search = None;
    {
        let mut todo: Vec<(DefId, Vec<TyId>)> = Vec::new();
        let added_code: Vec<DefId> = added_defs.iter().copied().filter(|d| matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::AssocConst | DefKind::Static)).collect();
        for d in body_defs.iter().chain(const_defs.iter()).chain(added_code.iter()).chain(held_defs.iter()) {
            // a sandboxed module's consts, statics and associated consts too: the refusal below
            // reads their bodies (they have no fn signature for identity_args)
            let a = if crate::sandbox::is_sandboxed_crate_key(&u.sandbox, &u.prog, &FnKey::Inst(*d, Vec::new())) {
                crate::modules::owner_identity_args(&u.prog, &u.tcx, *d)
            } else {
                crate::borrowck::identity_args(&u.tcx, &u.prog, *d)
            };
            if let Some(a) = a {
                todo.push((*d, a));
            }
        }
        for id in u.slots_of_defs(body_defs.iter().chain(const_defs.iter()).copied()) {
            trace_count("slot_visits", 1);
            if let FnKey::Inst(d, a) = u.fns[id as usize].key() {
                if !a.is_empty() { todo.push((*d, a.clone())); }
            }
        }
        let mut uniq: Vec<(DefId, Vec<TyId>)> = Vec::new();
        for t in todo {
            if !uniq.contains(&t) {
                uniq.push(t);
            }
        }
        // (checked when a restart is also needed: their errors refuse the edit, and the restart
        // would stop at them -- unless a type of the edit kept its running definition)
        if *as_restart && *types_unapplied {
            uniq.clear();
        }
        trace_count("typecheck_items", uniq.len());
        let mut mir_checked: Vec<DefId> = Vec::new();
        for (d, a) in uniq {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::typeck::checked_body(&crate::tcx::EvalCx::new(&u.prog, &u.tcx, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), &crate::tcx::EvalState::new()), &u.prog, &u.tcx, d, &a)));
            match r {
                Ok(b) => {
                    let mut found = b.errors.to_vec();
                    // the MIR-phase checks of `makepad check` (and the app check at boot) on the
                    // body's own text, once per item: those of its instances are the same
                    if found.is_empty() && !mir_checked.contains(&d) {
                        mir_checked.push(d);
                        found = mir_phase_errors(&u.prog, &u.tcx, d);
                    }
                    for e in found {
                        if !real.contains(&e) { real.push(e.clone()); }
                        if !errs.contains(&e) { errs.push(e); }
                    }
                    // kept for the sandbox check and the borrow gate (which would type-check
                    // the same body again)
                    checked_bodies.push(b);
                }
                // (not the text's error: where a restart is needed, the restart builds it anew)
                Err(p) => errs.push(format!("internal compiler error type-checking {} ({}) -- Relax bug, report it", u.prog.def_path(d), crate::lifeline::panic_line(&*p))),
            }
        }
    }
    trace_sub("bodies");
    let effects = relax_front::item_hints::has_effects(&u.prog);
    let contracts = relax_front::item_hints::has_contracts(&u.prog);
    if errs.is_empty() && !(*as_restart && *types_unapplied) && (effects || contracts) {
        let mut summaries = crate::fxhash::HashMap::default();
        for b in &checked_bodies {
            if !matches!(u.prog.def(b.def).kind, DefKind::Fn | DefKind::AssocFn) { continue; }
            if !contracts && !b.args.is_empty() { continue; }
            // Prove the candidate's identity body once, including its closures.
            // A live instance alone cannot establish a generic contract.
            summaries.entry(b.def).or_insert_with(|| {
                let identity = contracts.then(|| u.tcx.typeck(&u.prog, b.def));
                let (summary, mut proof) = relax_types::effects::summarize_with_contracts(&u.prog, &u.tcx, identity.as_deref().unwrap_or(b));
                proof.finish(&u.prog, b.def);
                for diag in proof.diagnostics {
                    let mut line = format!("{}:{}:{}: {}: {}", diag.file, diag.line, diag.col, diag.code, diag.message);
                    for note in diag.notes { line.push_str(&format!("\nnote: {note}")); }
                    if let Some(help) = diag.suggestion { line.push_str(&format!("\nhelp: {}", help.message)); }
                    real.push(line.clone());
                    errs.push(line);
                }
                std::sync::Arc::new(summary)
            });
        }
        // A changed leaf can invalidate an unchanged callback, even when
        // neither has been compiled into a slot yet.
        if effects && errs.is_empty() {
            let (errors, search) = effects::search(u, summaries, effects_before, &tables.news);
            effects_search = Some(search);
            real.extend(errors.iter().cloned());
            errs.extend(errors);
        }
        trace_sub("effects");
    }
    (checked_bodies, effects_search)
}

#[cfg(test)]
#[test]
fn contracts_refuse_an_edit_that_breaks_a_precondition() {
    isolated_test!(contracts_refuse_an_edit_that_breaks_a_precondition);
    crate::borrowck::lazy::disable_gandalf();
    let old = r#"#![no_std]
        #[relax::requires(i < 8)]
        fn slot(i: usize) -> usize { i }
        pub fn caller() -> usize { slot(7) }
    "#;
    let (mut unit, _) = crate::jit::tests::unit_of("contract_reload", old, &["caller"], true);
    let file = unit.prog.defs.iter().find(|d| d.kind == DefKind::Fn).unwrap().file;
    let path = unit.prog.file_paths[file as usize].clone();
    let src = old.replace("slot(7)", "slot(8)").into_bytes();
    // SAFETY: this test is the sole owner of the idle unit.
    let outcome = unsafe { apply(&mut *unit, vec![Edit { file, path, src }]) };
    assert_eq!(outcome.rung, Rung::Refuse, "{:?}", outcome.lines);
    assert!(outcome.lines.iter().any(|l| l.contains("E9003") && l.contains("slot")), "{:?}", outcome.lines);
}

#[cfg(test)]
#[test]
fn effects_refuse_a_leaf_edit_before_patching_its_caller() {
    isolated_test!(effects_refuse_a_leaf_edit_before_patching_its_caller);
    crate::borrowck::lazy::disable_gandalf();
    let old = "#![no_std]\n#[makepad::bounded_loop] pub fn callback() { leaf(); }\nfn leaf() {}\n";
    let (mut unit, _) = crate::jit::tests::unit_of("effect_reload", old, &["callback"], true);
    let file = unit.prog.defs.iter().find(|d| d.kind == DefKind::Fn).unwrap().file;
    let path = unit.prog.file_paths[file as usize].clone();
    let src = old.replace("fn leaf() {}", "fn leaf() { loop {} }").into_bytes();
    // SAFETY: this test is the sole owner of the idle unit.
    let outcome = unsafe { apply(&mut *unit, vec![Edit { file, path, src }]) };
    assert_eq!(outcome.rung, Rung::Refuse, "{:?}", outcome.lines);
    assert!(outcome.lines.join("\n").contains("callback -> leaf -> unproven loop"), "{:?}", outcome.lines);
}

/// The sandbox's and a module's own rules, and what a host-provided crate lacks.
pub(super) unsafe fn check_sandbox_and_modules(up: *mut Unit, olds: &[u32], module: bool, checked_bodies: &[crate::typeck::Body], added_defs: &[DefId], found: &mut Findings) {
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let u = &mut *up;
    let Findings { errs, real, as_restart, .. } = found;
    if !options.sandbox_nocheck {
        let mut checked = Vec::new();
        for &file in olds.iter() {
            let krate = u.prog.file_crate[file as usize];
            if !checked.contains(&krate) && crate::sandbox::is_sandboxed_crate_key(&u.sandbox, &u.prog, &FnKey::Closure(file, 0, 0)) {
                checked.push(krate);
                let bodies: Vec<_> = checked_bodies.iter().filter(|b| u.prog.file_crate[b.file as usize] == krate
                    && crate::sandbox::is_sandboxed_crate_key(&u.sandbox, &u.prog, &FnKey::Inst(b.def, b.args.to_vec()))).collect();
                let mut e = crate::modules::sandbox_check(&u.prog, &u.tcx, krate, &bodies);
                // and the const check of its const-context bodies, before any of them runs
                if e.is_empty() {
                    for b in bodies.iter().filter(|b| matches!(u.prog.def(b.def).kind, DefKind::Const | DefKind::Static | DefKind::AssocConst)) {
                        for x in crate::modules::const_body_refusal(&u.prog, &u.tcx, b.def, &b.args.to_vec()) {
                            if !e.contains(&x) { e.push(x); }
                        }
                    }
                }
                real.extend(e.iter().cloned());
                errs.extend(e);
            }
        }
    }
    if module {
        for &file in olds.iter() {
            let e = crate::modules::check_orphans(u, u.prog.file_crate[file as usize], &added_defs);
            real.extend(e.iter().cloned());
            errs.extend(e);
        }
    }
    // What a crate the host provides lacks: its items are this makepad's own, and its changed
    // sources wait for the rebuilt makepad, so no patch adds them -- the restart into that
    // makepad applies the edit (the held items wait for it, the rest patches now). Only while
    // makepad's own inputs have changed (host::inputs_changed: seen, whether or not this process
    // can build makepad, until a rebuild shows them unchanged): with none, no makepad has them and
    // the errors are the edit's own. (A new op runs in the host, beside its state: no JIT copy of
    // it can stand in.)
    if !real.is_empty() && host::inputs_changed() {
        if let Some(lines) = provided_lacks(&u.prog, &real) {
            errs.retain(|e| !real.contains(e));
            errs.extend(lines);
            real.clear();
            *as_restart = true;
        }
    }
    // a restart that the edit's errors would stop: the errors alone refuse it
    if *as_restart && !real.is_empty() {
        *errs = real.clone();
        *as_restart = false;
    }
}

/// The borrow checks that refuse the edit before it builds (consts' readers; all of the edit
/// under `--check-first`).
pub(super) unsafe fn borrow_gate(up: *mut Unit, const_defs: &[DefId], reached: &Reached, tables: &Tables, before: &BeforeCommit, checked_bodies: &[crate::typeck::Body], found: &mut Findings, out: &mut Outcome) {
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let Reached { visible_crates, body_defs, .. } = reached;
    let Tables { added_defs, .. } = tables;
    let BeforeCommit { file_fns, fv_cx, pre_summaries, .. } = before;
    let errs = &mut found.errs;
    let u = &mut *up;
    // A reader outside this patch may have no slot to check after installation. Check it
    // against the candidate while its borrow error can still refuse the whole edit.
    if errs.is_empty() && !const_defs.is_empty() && crate::borrowck::enabled(options) {
        let readers = const_qualif_readers(u, &const_defs, &visible_crates, &out.bodies);
        if !readers.is_empty() {
            let check = crate::check::live_lints(&u.prog, &u.tcx, &readers);
            errs.extend(check.borrows.into_iter().map(|(_, error)| error));
            if !errs.is_empty() {
                out.lines.push(format!("refused by the borrow checker ({} error(s))", errs.len()));
            }
        }
        trace_stage("const_qualif");
    }
    // D3: the gate is synchronous only under `makepad run --check-first`; otherwise the patched
    // instances are queued to Gandalf when their new code is installed (jit.rs install, RANK_EDIT).
    if errs.is_empty() && crate::borrowck::enabled(options) && crate::jit::CHECK_FIRST.load(std::sync::atomic::Ordering::Relaxed) {
        // Check/report one changed owner at a time: do not hold its diagnostics until
        // another body has finished, compilation has run, or the transaction unwinds.
        let epoch = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
        use crate::borrowck::{event::{admit, Origin}, lazy::{check_now, CheckRequest, Growth}};
        let gate = |req: CheckRequest<'_>, errs: &mut Vec<String>| {
            trace_count("gate_items", req.changed.len());
            trace_count("gate_instances", req.instances.len());
            let g = check_now(&u.prog, &u.tcx, &req);
            for ev in &g.events {
                let rendered = ev.error.render();
                if !errs.contains(&rendered) {
                    report_gandalf_refusal(ev);
                    errs.push(rendered);
                }
            }
        };
        for &d in body_defs.iter().chain(added_defs.iter()).chain(const_defs.iter()) {
            if !admit(&u.prog, u.prog.def(d).krate) { continue; }
            let insts: Vec<_> = u.slots_of_defs([d]).into_iter().filter_map(|id| match u.fns[id as usize].key() {
                FnKey::Inst(owner, a) if *owner == d => Some((d, a.clone())),
                _ => None,
            }).collect();
            gate(CheckRequest { changed: &[d], instances: &insts, checked: &checked_bodies, growth: None, origin: Origin::Gate, epoch, fv: fv_cx.as_ref() }, &mut *errs);
        }
        if errs.is_empty() && !file_fns.is_empty() {
            // A framework-only edit must also bypass field-view growth checks. Restrict
            // both the changed instances (above) and the callers that can refuse it.
            let visible: Vec<_> = visible_crates.iter().enumerate().map(|(k, v)| *v && admit(&u.prog, k as u32)).collect();
            let growth = Growth { changed_insts: &file_fns, before: &pre_summaries, visible_crates: &visible };
            gate(CheckRequest { changed: &[], instances: &[], checked: &[], growth: Some(growth), origin: Origin::Gate, epoch, fv: fv_cx.as_ref() }, &mut *errs);
        }
        if !errs.is_empty() {
            out.lines.push(format!("refused by the borrow checker ({} error(s))", errs.len()));
        }
    }
}
