//! Phases 1-2 of a transaction: parse and classify the edited files, and the changes only a
//! restart applies. Nothing the running program reads changes.

use super::*;

/// Parses every edited file as a new version and classifies it against the running one. A file
/// that does not parse leaves its error in `out.lines`.
pub(super) fn classify_edit(u: &mut Unit, edits: &[Edit], mut pre: Vec<Option<Result<crate::program::FileVersion, String>>>, held_from: &[(u32, crate::parser::LineOrigins)], partial: u8, module: bool, base: &IncludeBase, out: &mut Outcome) -> Edited {
    let mut versions = Vec::new();
    let mut changes = Vec::new();
    let mut static_type_defs = Vec::new();
    let mut restart = Vec::new();
    let mut kept = None;
    for (i, e) in edits.iter().enumerate() {
        let initial = if partial == 2 {
            Err("incomplete".to_string())
        } else if let Some(p) = pre.get_mut(i).and_then(Option::take) {
            p
        } else if let Some((_, origins)) = held_from.iter().find(|h| h.0 == e.file) {
            // line!() and the locations in a held text name its running line
            let mut snapshot = u.prog.parse_snapshot(e.file, &e.path);
            snapshot.line_origins = origins.clone();
            snapshot.parse(e.src.clone())
        } else { u.prog.parse_version(e.file, &e.path, e.src.clone()) };
        let parsed = initial.or_else(|err| {
            if partial != 0 && partial != HOLD_ROUND && (e.path.ends_with(".rs") || module) {
                if let Some((src, n)) = compose_partial(&u.prog, e.file, &e.src) {
                    kept = Some(kept.unwrap_or(0) + n);
                    return u.prog.parse_version(e.file, &e.path, src);
                }
            }
            Err(err)
        });
        match parsed {
            Err(m) => out.lines.push(m),
            Ok(v) => {
                trace_count("classify_items", v.pf.ast.items.len() + u.prog.files[e.file as usize].ast.items.len());
                match classify(&u.prog, e.file, &v.pf, &e.path, base) {
                    Ok(plan) if module && (plan.removed.iter().any(|d| u.prog.defs[d.0 as usize].is_pub) || plan.changes.iter().any(|c| matches!(c, Change::Layout(d) if u.prog.def(*d).kind != DefKind::Static))) => {
                        // the host holds typed pointers to a module's pub items (exports): one
                        // removed or re-signatured (remove + add) needs a fresh module, and its
                        // types have no live layout migration. Private items removed unbind as in
                        // a program file.
                        restart.push(format!("{}:1:1: a pub item of the module was removed or changed its signature, or a layout changed -- unload and load the new text", e.path));
                    }
                    Ok(mut plan) => {
                        plan.take_live_changes(&u.prog, &mut changes, &mut static_type_defs);
                        versions.push((v, plan));
                    }
                    Err(w) => restart.extend(w),
                }

            }
        }
    }
    Edited { versions, changes, static_type_defs, restart, kept }
}

/// The classified changes that no patch applies, found before the commit: each adds its reason to
/// `edit.restart`. Returns the changed consts' keys as the running text has them.
pub(super) unsafe fn validate_restarts(up: *mut Unit, edit: &mut Edited, pool: bool, base: &IncludeBase) -> ConstKeys {
    let u = &mut *up;
    let Edited { versions, changes, static_type_defs, restart, .. } = edit;
    // Lead decisions 49-50: checking a changed const fn must not execute
    // candidate code. Nightly uses the candidate MIR (rustc_const_eval/src/
    // const_eval/machine.rs:418-425 @8d1a764); this runtime needs a restart.
    for change in changes.iter() {
        if let Change::Body(def) = *change {
            let d = u.prog.def(def);
            let pf = &u.prog.files[d.file as usize];
            if let crate::ast::ItemKind::Fn(sig, _, _) = pf.ast.item(d.item).kind {
                if pf.ast.fn_sig(sig).konst {
                    restart.push(format!("{}const fn `{}` changed: checking its users requires the new code -- restart the app", new_pos(u, &versions, def), def_name(&u.prog, def)));
                }
            }
        }
    }
    // a const that sized a type (array length, const generic argument) changes types
    for c in changes.iter() {
        if let Change::Const(d) = c {
            if u.tcx.const_was_evaluated(*d) || pool && pool_type_const(u, *d) {
                restart.push(format!("{}const `{}` is used in a type (an array length or const generic argument): its users' types change -- restart the app", new_pos(u, &versions, *d), def_name(&u.prog, *d)));
            }
        }
    }
    // Code linked from the disk cache was lowered by an earlier run, and what it read (const_readers,
    // const_was_evaluated) is known only for code this run lowered. The keys show its readers: each
    // changed const's closure before the edit, to compare after it (a const with no node has no key).
    let legacy_linked = crate::cache::linked_code(up);
    let linked_process = legacy_linked || pool;
    // The certificate proves the installed expansion. A changed macro or an
    // include without a running hash cannot be compared to that expansion.
    if pool {
        if changes.iter().any(|c| matches!(c, Change::Macro(_))) {
            restart.push("a macro changed outside the pool's recorded expansion inputs -- restart the app".into());
        }
        for (v, _) in versions.iter() {
            let pf = &u.prog.files[v.old as usize];
            let path = &u.prog.file_paths[v.old as usize];
            let exp = ExpIncludes::of(pf, path);
            if !exp.any() && !names_include(&pf.src) { continue; }
            let missing = |p: &String| !base.contains_key(p);
            if file_includes(pf, path, &exp).iter().any(missing)
                || pf.ast.items.iter().any(|it| item_includes(pf, path, it, &exp).iter().any(missing)) {
                restart.push(format!("{path}: an included file has no running pool input hash -- restart the app"));
            }
        }
    }
    let const_before = {
        let consts: Vec<DefId> = changes.iter().filter_map(|c| if let Change::Const(d) = c { Some(*d) } else { None }).collect();
        if consts.is_empty() { Vec::new() } else { crate::cache::const_closures(up, &consts) }
    };
    if legacy_linked {
        for (d, closure) in &const_before {
            if closure.is_none() {
                restart.push(if crate::cache::in_skipped_file(&u.prog, *d) {
                    format!("{}const `{}` changed in a module the boot skipped (loaded after it): this run's code from the disk cache is keyed by that module's text whole, not by its readers -- restart the app", new_pos(u, &versions, *d), def_name(&u.prog, *d))
                } else {
                    format!("{}const `{}` changed, and this run's code comes from the disk cache: no key shows its readers there -- restart the app", new_pos(u, &versions, *d), def_name(&u.prog, *d))
                });
            }
        }
    }
    // an initializer runs once: a static (or the storage a `thread_local!` key keeps) that holds
    // its running value never sees the new initializer, so the edit lands by a restart
    for c in changes.iter() {
        if let Change::Const(d) | Change::StaticInit(d) = *c {
            if !static_type_defs.contains(&d) {
                restart.extend(initializer_restart(u, &versions, d));
            }
        }
    }
    // a laid-out link section is one block of the statics it had (sections.rs)
    for (v, _) in versions.iter() {
        if let Some(why) = crate::sections::edit_moves_a_section(u, v.old, &v.pf) {
            restart.push(why);
        }
    }
    ConstKeys { linked_process, legacy_linked, const_before }
}
