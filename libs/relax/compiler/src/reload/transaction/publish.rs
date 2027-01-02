//! Phase 4 of a transaction: commit the new versions into the program and type context.

use super::*;

/// Opens the patch and takes what the commit needs of the running program: the tables a refusal
/// puts back, and the borrow summaries before the edit.
pub(super) unsafe fn prepare_commit(up: *mut Unit, transaction: u64, edit: &Edited, reached: &Reached, const_defs: &[DefId], static_defs: &[DefId], held_from: &[(u32, crate::parser::LineOrigins)], retries: usize, t0: Instant, out: &mut Outcome) -> (Tables, BeforeCommit) {
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let Edited { versions, changes, kept, .. } = edit;
    let kept = *kept;
    let Reached { visible_crates: _, body_defs, layout_defs, edited_traits, .. } = reached;
    let u = &mut *up;
    let same_scopes = layout_defs.is_empty() && !changes.iter().any(|c| matches!(c, Change::Macro(_) | Change::Vis(_)));
    // Round-45 lead design: a change to any resolution input invalidates every
    // legacy owner. Body-only transactions leave signature-owned RPITITs alone.
    let body_only = same_scopes && versions.iter().all(|(_, p)| p.added.is_empty()
        && p.removed.is_empty() && p.removed_uses.is_empty() && !p.attributes_changed);
    // Lead decision 52 (R2): a changed const or static initializer is classified after the
    // commit (const_contexts_mention, then folding the new initializer); a transaction that
    // is not body-only keeps the round-51 rule for them.
    let ctfe_items: Vec<DefId> = const_defs.iter().chain(static_defs.iter()).copied().collect();
    let mut ctfe_relevant = !body_only && !ctfe_items.is_empty();
    for (version, _) in versions.iter() {
        ctfe_relevant |= ctfe_relevant_bodies(&u.prog, version.old, &body_defs);
    }
    let full_inputs = !body_only || ctfe_relevant;
    let scope: Option<Vec<bool>> = None;
    // the fns removed from trait impls that stay: (fn, impl, the trait's item), read before the
    // commit unlinks them
    // (one whose trait item goes too implements nothing that stays: its callers name the item)
    let gone_overrides: Vec<(DefId, DefId, DefId)> = versions.iter().flat_map(|(_, p)| p.removed.iter().filter_map(|&d| override_of(&u.prog, &u.tcx, d, &p.removed).map(|(imp, ti)| (d, imp, ti))).filter(|x| !p.removed.contains(&x.2))).collect();
    // the edited traits' items in their order, for a refused or rolled-back edit (the vtables
    // the running code makes are laid out from it)
    let saved_traits: Vec<(usize, Vec<DefId>)> = edited_traits.iter().map(|&td| { let ti = u.prog.def(td).sub as usize; (ti, u.prog.traits[ti].clone()) }).collect();
    // the fns of the held items' running texts (hold_back), compiled or not: type-checked against
    // the edit with its bodies, none rebuilt. A body (or a closure in one) that never ran builds on
    // its first call after the edit, against it
    let held_defs: Vec<DefId> = {
        let u = &*up;
        let mut v = Vec::new();
        for (version, plan) in versions.iter() {
            let Some(from) = held_from.iter().find(|h| h.0 == version.old).and_then(|h| h.1.start()) else { continue };
            for &(i, j) in &plan.pairs {
                if version.pf.call_site(version.pf.ast.items[j as usize].lo) < from { continue; }
                if let Some(&d) = u.prog.item_defs.get(&(version.old, i)) {
                    if matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn) && !body_defs.contains(&d) && !v.contains(&d) { v.push(d); }
                }
            }
        }
        v
    };
    // 4: commit the versions; check
    let t1 = Instant::now();
    out.ms[0] = (t1 - t0).as_secs_f64() * 1e3;
    trace_sub("gp_ctfe_scan");
    jit::open_patch();
    crate::gate::patch_opened(up);
    // Record only RIR first materialized during this attempt, including concurrent
    // lazy compilation while the transaction releases the owner thread.
    let journal_start = u.fns.len();
    u.reload_rir = Some(Default::default());
    let file_fns: Vec<(DefId, Vec<TyId>)> = if crate::borrowck::enabled(options) {
        body_defs.iter().filter(|d| crate::borrowck::event::admit(&u.prog, u.prog.def(**d).krate)).filter_map(|d| crate::borrowck::identity_args(&u.tcx, &u.prog, *d).map(|a| (*d, a))).collect()
    } else {
        Vec::new()
    };
    trace_sub("gp_file_fns");
    // One summary context for the edit's field-view work (the summaries before it here,
    // the changed bodies' checks and the summaries after it in the gate): callee summaries
    // the edit cannot reach are computed once, not three times. Not across layout or
    // macro edits, which can change any body's places.
    // The context is the session's: the previous patched edit left its after-state summaries
    // in it, which are this edit's before-state (FV_SESSION); a refused or restarted edit, a
    // layout or macro edit, or another transaction in between starts a fresh one.
    let same_bodies_elsewhere = layout_defs.is_empty() && !changes.iter().any(|c| matches!(c, Change::Macro(_)));
    let fv_cx = (crate::borrowck::enabled(options) && same_bodies_elsewhere).then(|| fv_session_take(transaction));
    let pre_summaries = if crate::borrowck::enabled(options) && crate::jit::CHECK_FIRST.load(std::sync::atomic::Ordering::Relaxed) { crate::borrowck::summaries_with(&u.prog, &u.tcx, &file_fns, fv_cx.as_ref()) } else { Vec::new() };
    if let Some(fv_cx) = &fv_cx { fv_cx.invalidate(&body_defs); }
    trace_sub("gp_summaries");
    let news: Vec<(u32, u32)> = Vec::new();
    let news_pairs: Vec<Vec<(u32, u32)>> = Vec::new();
    let added_defs: Vec<DefId> = Vec::new();
    let removed_defs: Vec<DefId> = Vec::new();
    let saved_adts: Vec<(DefId, crate::tcx::AdtT)> = Vec::new();
    let saved_variants: Vec<(DefId, Vec<DefId>)> = layout_defs.iter().filter_map(|&d| {
        let def = u.prog.def(d);
        (def.kind == DefKind::Enum).then(|| (d, u.prog.variants[def.sub as usize].clone()))
    }).collect();
    let retry_sources: Vec<_> = if kept.is_some() && retries > 0 {
        versions.iter().map(|(v, _)| (v.old, v.path.clone(), v.pf.src[..v.pf.src_len as usize].to_vec())).collect()
    } else { Vec::new() };
    let imports0 = u.prog.imports.len();
    // bodies, const values and static initializers only: no name binds or unbinds, so the
    // name-resolution memos (keyed by module and name, or by file version) stay valid --
    // clearing them retired program-sized tables and every later lookup filled them again
    let mut legacy_owners = Vec::new();
    if body_only {
        for c in changes.iter() {
            if let Change::Body(d) | Change::Const(d) | Change::StaticInit(d) = *c {
                if !legacy_owners.contains(&d) { legacy_owners.push(d); }
            }
        }
    }
    let carry = gandalf_carries(&changes, versions.iter().map(|(_, p)| p));
    // (the owners whose text the edit changes: carry_gandalf drops their checks, the others' stay)
    let changed_owners: Vec<DefId> = body_defs.iter().chain(const_defs.iter()).chain(static_defs.iter()).chain(layout_defs.iter()).copied().collect();
    let use_undo: Vec<crate::program::UseUndo> = Vec::new();
    // fns declared again: a type their unchanged signature names moved (decls_naming_removed)
    let redeclared: Vec<DefId> = Vec::new();
    let tables = Tables { news, news_pairs, added_defs, removed_defs, use_undo, redeclared, saved_adts, saved_variants, saved_traits, saved_consts: Vec::new(), coros0: CoroKeys::of(u), saved_failed: Vec::new(), scope, full_inputs, ctfe_relevant, carry, changed_owners, imports0, before_commit: effects::ProgramAt::of(u), after_commit: effects::ProgramAt::of(u), journal_start, retry_sources };
    let before = BeforeCommit { t1, body_only, ctfe_items, legacy_owners, gone_overrides, held_defs, file_fns, fv_cx, pre_summaries };
    (tables, before)
}

/// Commits every version under one front write. `false`: a version did not commit, everything
/// is reverted and `out` holds the restart.
pub(super) unsafe fn commit_versions(up: *mut Unit, versions: Vec<(crate::program::FileVersion, Plan)>, static_type_defs: &[DefId], static_defs: &[DefId], consts_hit: &[DefId], reached: &Reached, running_discriminants: &[(DefId, Vec<u128>)], before: &BeforeCommit, tables: &mut Tables, found: &mut Findings, edit_paths: &[String], out: &mut Outcome) -> bool {
    let Reached { visible_crates, body_defs, layout_defs, layout_pos, use_names, replaced_raw, .. } = reached;
    let LayoutReach { moved_fields, fresh_structs, held_values, unchecked_reach, .. } = &reached.layout;
    let BeforeCommit { body_only, ctfe_items, legacy_owners, .. } = before;
    let body_only = *body_only;
    let Tables { news, news_pairs, added_defs, removed_defs, use_undo, redeclared, saved_adts, saved_variants, saved_traits, saved_consts: consts_out, saved_failed: failed_out, scope: scope_out, full_inputs: full_inputs_out, ctfe_relevant: ctfe_out, carry, changed_owners, imports0, before_commit, after_commit, .. } = tables;
    let (carry, imports0) = (*carry, *imports0);
    let (mut full_inputs, mut ctfe_relevant, mut scope) = (*full_inputs_out, *ctfe_out, scope_out.take());
    let (saved_consts, saved_failed): (Vec<SavedConst>, Vec<(DefId, Vec<TyId>)>);
    let Findings { add_errs, removed_errs, layout_restart, types_unapplied, .. } = found;
    let u = &mut *up;
    // parsing may have served requests: more startup installs may have been made since the
    // first drain; their entries are encoded against the sources they were built from
    u.flush_cache_records();
    let wait_from = jit::wall_ns();
    let fw = jit::front_write_noted(Some((FRONT_WAIT_SAID, &mut |waited| front_wait_said(&edit_paths, waited))));
    if jit::front_trace() {
        let now = jit::wall_ns();
        eprintln!("reload-front-wait: {:.1} ms (t={:.0}..{:.0} ms)", (now - wait_from) as f64 / 1e6, wait_from as f64 / 1e6, now as f64 / 1e6);
    }
    trace_stage("front_write_wait");
    // the edit's own errors are those recorded from here: the wait above serves the owner's
    // requests, and a module load among them records its file's errors in the program's (a
    // count taken before the wait read them as this edit's and refused it, relax#33)
    let errors0 = u.prog.errors.len();
    // (the tables are not the boot's from here on, kept or refused: PROGRAM_EDITS)
    if !versions.is_empty() { PROGRAM_EDITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
    let from = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
    *before_commit = effects::ProgramAt::of(u);
    trace_stage("gandalf_carry");
    // Force even an unread static's running type before its DefId points at the edit.
    let static_types: Vec<_> = static_type_defs.iter().map(|&d| {
        let def = u.prog.def(d);
        let init_restart = if static_defs.contains(&d) { initializer_restart(u, &versions, d) } else { None };
        (d, u.tcx.const_ty(&u.prog, d), def.file, def.item, init_restart)
    }).collect();
    for (v, plan) in versions {
        let old = v.old;
        // (the caches commit_version clears are freed below, under this write lock)
        let Plan { pairs, added, removed, removed_uses, .. } = plan;
        // removed or edited `use` items: their names go before the new ones bind (M13)
        for pos in removed_uses {
            use_undo.extend(u.prog.unbind_use(old, pos));
        }
        trace_sub("unbind_use");
        // (lead decision 52 R1: the declaration pass of an item edit covers the crates
        // that can see it; DeclarationState saves exactly what that pass replaces)
        let committed = if body_only { u.prog.commit_body_version(v, &pairs) } else { u.prog.commit_version_in(v, &pairs, &visible_crates) };
        match committed {
            Ok(n) => {
                trace_sub("commit_version");
                news.push((old, n));
                news_pairs.push(pairs);
                let items: Vec<(crate::ast::ItemId, Result<u32, DefId>)> = added.iter().map(|&(j, at)| (crate::ast::ItemId(j), at)).collect();
                trace_count("added_items", items.len());
                // items added inside a paired body (a `use` in a closure) got their defs at the
                // commit: the type context collects them with the other added items
                added_defs.extend(u.prog.take_body_added());
                // a fn replaced in a trait impl (a new signature) leaves it before the new one
                // is linked to the trait's item (with both there it is E0201)
                // (so does a trait's fn: the impls link to the new one)
                let trait_fn = |u: &Unit, d: DefId| { let p = u.prog.def(d).parent; p != crate::program::NO_DEF && u.prog.def(p).kind == DefKind::Trait && !removed.contains(&p) };
                let replaced: Vec<DefId> = removed.iter().copied().filter(|&d| override_of(&u.prog, &u.tcx, d, &removed).is_some() || trait_fn(u, d)).collect();
                u.prog.unbind_defs(&replaced);
                let first_added = u.prog.defs.len();
                match u.prog.add_items(n, &items) {
                    Ok(ds) => added_defs.extend(ds),
                    Err(e) => {
                        // A missing/invalid child module can fail collection
                        // after binding its parent. Roll those defs back too.
                        added_defs.extend((first_added as u32..u.prog.defs.len() as u32).map(DefId));
                        add_errs.push(e);
                    }
                }
                trace_sub("add_items");
                u.prog.unbind_defs(&removed);
                // a trait's fn that went: the impls are linked to its items again (an impl
                // still defining it is E0407)
                if !replaced.is_empty() && items.is_empty() {
                    relax_front::assoc::collect_in(&mut u.prog, Some(&visible_crates));
                }
                // removed impls leave the impl tables: trait selection and method lookup no
                // longer find them (their defs stay for the code in flight)
                let gone: Vec<DefId> = removed.iter().copied().filter(|d| u.prog.def(*d).kind == DefKind::Impl).collect();
                if !gone.is_empty() {
                    u.tcx.uncollect_impls(&gone);
                }
                if !removed.is_empty() {
                    // method answers that named a removed associated fn (only crates that
                    // can see the edit name it: lead decision 52 R1)
                    u.tcx.publish_declarations(Some(&visible_crates));
                }
                trace_count("removed_defs", removed.len());
                trace_sub("unbind_defs");
                removed_defs.extend(removed);
            }
            Err(e) => {
                let _ = u.prog.take_body_added();
                // This file reverted itself. Earlier files of a multi-file
                // transaction may already have changed the binding tables.
                u.prog.unbind_defs(added_defs);
                u.prog.unbind_imports_from(imports0);
                u.prog.rebind_use(std::mem::take(use_undo));
                u.prog.rebind_defs(removed_defs);
                for (k, &(o, n)) in news.iter().enumerate().rev() {
                    u.prog.revert_version(o, n, &news_pairs[k]);
                }
                recollect_impls(u, removed_defs, Some(&visible_crates));
                for (d, had) in saved_variants.iter() { u.prog.restore_variants(*d, had); }
                restore_traits(u, &saved_traits, Some(&visible_crates));
                if !added_defs.is_empty() || !removed_defs.is_empty() { u.advance_pool_types(); }
                u.tcx.publish_collected();
                u.publish_owner_verdicts();
                drop(fw);
                out.rung = Rung::Restart;
                out.lines.push(e);
                return false;
            }
        }
    }
    // the defs the commits made (closures and anonymous constants of the edited bodies)
    u.tcx.grow_to(&u.prog);
    // imports the added items brought (`use`, an inline `mod`'s): resolved now, only theirs
    if u.prog.imports.len() > imports0 {
        u.prog.resolve_imports_from_in(imports0, &visible_crates);
        let new_errs: Vec<String> = u.prog.errors[errors0..].to_vec();
        u.prog.errors.truncate(errors0);
        add_errs.extend(new_errs);
    }
    // the imports, in any file, that bound a removed def resolve again, as a fresh run
    // resolves them: `use w::f` of a fn with a new signature binds the new fn, and one of a
    // fn that went binds nothing -- E0432, as rustc refuses the program (it went on calling
    // the removed fn)
    if !removed_defs.is_empty() {
        let (undo, unresolved) = u.prog.reresolve_imports_of(&removed_defs);
        use_undo.extend(undo);
        for (file, pos, path) in unresolved {
            removed_errs.push(format!("{}: E0432: unresolved import `{}`: what it named is removed by this edit", u.pos_str(file, pos), path));
        }
        // and the declarations whose unchanged text names a removed type or trait
        let new_files: Vec<u32> = news.iter().map(|&(_, n)| n).collect();
        let (errs, moved) = decls_naming_removed(u, &removed_defs, &new_files, &visible_crates);
        removed_errs.extend(errs);
        // a declaration naming a type the edit moves (its text unchanged, the name resolving
        // to the moved type now): a fn is declared again, as a fresh build declares it, so
        // the edit's code checks against what its text means. Code built for it before the
        // edit, or any other declaration (read as it was collected), is not rebuilt live
        for (d, g) in moved {
            let is_fn = matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn);
            if is_fn {
                redeclared.push(d);
            }
            if !is_fn || !u.slots_of_defs([d]).is_empty() {
                let now = u.prog.lookup_in_scope(u.prog.def(d).scope, u.prog.def(g).name, true).map_or_else(|| def_name(&u.prog, g), |n| u.prog.def_path(n));
                layout_restart.push(format!("`{}` names `{}`, which this edit moves (the name means `{}` now), and what was built from its declaration before the edit is not rebuilt live -- restart the app", u.prog.def_path(d), def_name(&u.prog, g), now));
            }
        }
        let errs = redeclare(u, &redeclared, Some(&visible_crates));
        removed_errs.extend(errs);
    }
    trace_sub("imports");
    let lowered = if body_only {
        u.prog.lower_body_declarations(&legacy_owners, &news.iter().map(|&(_, n)| n).collect::<Vec<_>>())
    } else {
        crate::def_collector::lower_legacy_const_generics_in(&mut u.prog, Some(&visible_crates))
    };
    add_errs.extend_from_slice(&u.prog.errors[errors0..]);
    u.prog.errors.truncate(errors0);
    trace_count("legacy_owners", lowered);
    trace_count("body_only", usize::from(body_only));
    trace_sub("legacy_const_generics");
    // Collection records new inline/anonymous owners before publication.
    for &(_, new) in news.iter() {
        ctfe_relevant |= ctfe_relevant_bodies(&u.prog, new, &body_defs);
    }
    if !ctfe_relevant && !ctfe_items.is_empty() {
        // R2: (b) no constant-evaluated context can read them; (a) each new initializer
        // folds without executing code (const_eval.rs fold_without_execution), read
        // through the published per-file inputs of the new version.
        ctfe_relevant = const_contexts_mention(&u.prog, &ctfe_items);
        trace_sub("publish_r2_mentions");
        if !ctfe_relevant {
            let files: Vec<u32> = news.iter().flat_map(|&(a, b)| [a, b]).collect();
            u.tcx.queries.register_files(u.prog.files.len());
            u.tcx.publish_file_bodies(&files);
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            // A static whose storage exists is never initialized again (static_addr keeps
            // its address and value), so no step of this transaction runs its new
            // initializer; any other item must fold without execution.
            ctfe_relevant = ctfe_items.iter().any(|&d| {
                let stored = u.prog.def(d).kind == DefKind::Static && u.statics.get(&d).is_some_and(|&a| a != 0);
                let literal = relax_types::const_eval::const_body(&u.prog, d).is_some_and(|e| literal_initializer(&u.prog.files[u.prog.def(d).file as usize], e, 0));
                !stored && !literal && !matches!(relax_types::const_eval::fold_without_execution(&u.tcx, &u.prog, env, d), Some(Ok(_)))
            });
            trace_sub("publish_r2_fold");
        }
        trace_count("r2_ctfe_relevant", usize::from(ctfe_relevant));
    }
    full_inputs |= ctfe_relevant;
    // Lead decision 52 (R1): an item/signature edit that is not CTFE-relevant reaches the
    // crates that can see it (queries, const values, layouts); a CTFE-relevant one keeps
    // the tip's full invalidation (round 51).
    if !ctfe_relevant { scope = Some(visible_crates.clone()); }
    trace_count("full_inputs", usize::from(full_inputs));
    trace_sub("publish_ctfe_scan");
    {
        let (prog, sc) = (&u.prog, scope.as_deref());
        let take = |d: &DefId| (full_inputs && in_scope(prog, sc, *d)) || consts_hit.contains(d);
        saved_consts = u.consts.iter().take(if full_inputs || !consts_hit.is_empty() { u.consts.len() } else { 0 }).filter(|((d, _), _)| take(d)).map(|(k, v)| (k.clone(), *v, jit::const_origin(u, k))).collect();
        saved_failed = u.const_failed.iter().take(if full_inputs || !consts_hit.is_empty() { u.const_failed.len() } else { 0 }).filter(|(d, _)| take(d)).cloned().collect();
    }
    for (key, ..) in saved_consts.iter() { u.consts.remove(key); }
    for key in saved_failed.iter() { u.const_failed.remove(key); }
    trace_sub("publish_consts");
    publish_reload(u, &news, full_inputs, scope.as_deref());
    trace_sub("publish_inputs");
    if carry && !ctfe_relevant {
        let files: Vec<u32> = news.iter().flat_map(|&(a, b)| [a, b]).collect();
        carry_gandalf(u, from, &visible_crates, if full_inputs { None } else { Some(&files) }, &changed_owners);
    }
    trace_sub("publish_collected");
    // the added items' signatures, types and impl tables: before the layout edits, whose
    // checks of an added field's type (its Default, its drop) ask about the items the edit
    // adds (a field of a struct a new module declares: its ADT was not collected yet, an ICE)
    trace_count("added_defs", added_defs.len());
    if !added_defs.is_empty() {
        let e = u.tcx.collect_added_in(&u.prog, &added_defs, false, scope.as_deref());
        add_errs.extend(e);
    }
    if !body_only { u.advance_pool_types(); }
    trace_sub("collect_added");
    for (d, running, old_file, old_item, init_restart) in static_types {
        let (fresh, errors) = u.tcx.const_ty_fresh(&u.prog, d);
        if !errors.is_empty() {
            add_errs.extend(errors);
        } else if fresh.is_none() || fresh != running {
            let def = u.prog.def(d);
            let old = &u.prog.files[old_file as usize];
            let new = &u.prog.files[def.file as usize];
            let item = new.ast.item(def.item);
            let ta = static_type_spelling(old, old.ast.item(old_item));
            let tb = static_type_spelling(new, item);
            let name = String::from_utf8_lossy(new.bytes(item.name.lo, item.name.hi));
            layout_restart.push(format!("{}: static `{name}` changed its type from `{ta}` to `{tb}`: its storage holds a value of the old type -- restart the app", u.pos_str(def.file, item.lo)));
            *types_unapplied = true;
        } else {
            layout_restart.extend(init_restart);
        }
    }
    // field-list edits: a struct's rename in place, a new layout with no running value left, or
    // the restart rung; an enum's variants placed (enum_place)
    // the enums that took their new layout (enum_place)
    let mut fresh_enums: Vec<DefId> = Vec::new();
    for &d in layout_defs.iter() {
        let (fresh_adt, perrs) = u.tcx.adt_fresh(&crate::tcx::EvalCx::new(&u.prog, &u.tcx, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), &crate::tcx::EvalState::new()), &u.prog, d);
        trace_sub("layout_adt_fresh");
        if !perrs.is_empty() {
            add_errs.extend(perrs);
            continue;
        }
        let Some(fresh_adt) = fresh_adt else { continue };
        let mut after = Vec::new();
        if fresh_adt.is_enum {
            // RELOAD': folded values only (every query below then folds as well)
            let Some(values) = fresh_adt.fold_discriminants(&u.tcx, &u.prog) else {
                layout_restart.push(format!("enum `{}`: a discriminant is now computed by code -- restart the app", def_name(&u.prog, d)));
                *types_unapplied = true;
                continue;
            };
            after = values;
            let errors = fresh_adt.check_discriminants(&u.tcx, &u.prog);
            if !errors.is_empty() { add_errs.extend(errors); continue; }
        }
        let before = running_discriminants.iter().find(|(ed, _)| *ed == d).map_or(&[][..], |(_, v)| v.as_slice());
        trace_sub("layout_discr");
        let new_layout = fresh_structs.iter().any(|x| x.0 == d);
        let edited = layout_edit(u, d, &fresh_adt, before, &after, new_layout);
        trace_sub("layout_edit");
        match edited {
            Ok((mut adt, notes)) => {
                if let (false, Some(old), Some((_, moved))) = (new_layout, u.tcx.adts.get(&d), moved_fields.iter().find(|m| m.0 == d)) {
                    for (k, (o, n)) in old.variants[0].fields.iter().zip(&adt.variants[0].fields).enumerate() {
                        if o.name != n.name && !moved.contains(&(k as u32)) {
                            layout_restart.push(format!("struct `{}`: field `{}` changed its type though its text did not (what the type names changed), and its readers are not known -- restart the app", def_name(&u.prog, d), u.prog.syms.str(o.name)));
                        }
                    }
                }
                // (a tuple variant the edit adds: its constructor's signature)
                if adt.is_enum {
                    if let Some(old) = u.tcx.adts.get(&d).cloned() {
                        let unchecked = unchecked_reach.iter().find(|x| x.0 == d).map(|x| x.1.as_str());
                        match enum_place(u, d, &old, &adt, before, &after, new_layout, unchecked) {
                            Ok((placed, note)) => {
                                adt = placed;
                                if let Some(note) = note {
                                    fresh_enums.push(d);
                                    out.lines.push(note);
                                }
                            }
                            Err(r) => layout_restart.push(r),
                        }
                    }
                    u.tcx.insert_ctor_sigs(d, &adt);
                }
                if let Some(old) = u.tcx.adts.insert(d, adt) {
                    saved_adts.push((d, old));
                }
                out.lines.extend(notes);
            }
            Err(r) => match held_values.iter().find(|h| h.0 == d) {
                // the edit moved its fields and a running value may be left (where, said with
                // its position): a restart, the bodies checked against the new definition
                // first (their errors refuse the edit, which the restart would stop at); the
                // restart undoes the commit
                Some(h) => {
                    let pos = layout_pos.iter().find(|x| x.0 == d).map_or("", |x| x.1.as_str());
                    layout_restart.push(format!("{pos}{}", h.1));
                    if let Some(old) = u.tcx.adts.insert(d, fresh_adt) {
                        saved_adts.push((d, old));
                    }
                }
                None => {
                    layout_restart.push(r);
                    *types_unapplied = true;
                }
            },
        }
    }
    trace_sub("layout_fresh");
    // an edited `use`: a type declared through the name it bound can mean another type now
    let use_refs: Vec<&[u8]> = use_names.iter().map(|n| n.as_slice()).collect();
    for i in 0..u.prog.defs.len() {
        let d = DefId(i as u32);
        if use_refs.is_empty() || layout_defs.contains(&d) || !matches!(u.prog.def(d).kind, DefKind::Struct | DefKind::Enum | DefKind::Union) || !visible_crates[u.prog.def(d).krate as usize] || !item_mentions(&u.prog, d, &use_refs) {
            continue;
        }
        let (fresh_adt, _) = u.tcx.adt_fresh(&crate::tcx::EvalCx::new(&u.prog, &u.tcx, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), &crate::tcx::EvalState::new()), &u.prog, d);
        let (Some(fresh_adt), Some(old)) = (fresh_adt, u.tcx.adts.get(&d)) else { continue };
        let retyped = old.variants.iter().zip(&fresh_adt.variants).flat_map(|(o, n)| o.fields.iter().zip(&n.fields)).find(|(o, n)| o.ty != n.ty);
        if let Some((o, _)) = retyped {
            layout_restart.push(format!("struct `{}`: field `{}` changed its type though its text did not (what the type names changed), and its readers are not known -- restart the app", def_name(&u.prog, d), u.prog.syms.str(o.name)));
            *types_unapplied = true;
        }
    }
    if !saved_adts.is_empty() {
        u.tcx.publish_declarations(scope.as_deref());
        trace_sub("layout_publish");
        match scope.as_deref() {
            // the layouts of types made only of items the edit cannot reach stay
            Some(visible) => {
                let crates: Vec<u32> = (0..visible.len() as u32).filter(|&k| visible[k as usize]).collect();
                let uu = &*u;
                uu.lay.clear_except(&|t| !ty_in_crates(uu, t, &crates, 0));
            }
            None => u.lay.clear(),
        }
    }
    trace_sub("layout");
    // a struct taking its new layout: a value of it behind a pointer converted to another type
    // (an address kept as a number, bytes) is not seen by its holders' types
    let fresh_defs: Vec<DefId> = fresh_structs.iter().map(|x| x.0).filter(|d| u.prog.def(*d).kind != DefKind::Enum || fresh_enums.contains(d)).collect();
    if !fresh_defs.is_empty() && layout_restart.is_empty() && !u.unentered {
        if let Some((s, by, conv)) = raw_builder(u, &fresh_defs, &replaced_raw) {
            let how = if conv { "reaches its bytes as other data (a pointer cast to another type, an address, inline assembly)" } else { "writes its fields in place through a raw pointer" };
            let kind = if u.prog.def(s).kind == DefKind::Enum { "enum" } else { "struct" };
            layout_restart.push(format!("{kind} `{}` changed its layout, and `{}` {}: a value of it may be kept where its type does not show -- restart the app", u.prog.def_path(s), u.prog.def_path(by), how));
        }
    }
    trace_sub("raw_builders");
    u.publish_owner_verdicts();
    unsafe {
        u.prog.reclaim_caches();
    }
    *after_commit = effects::ProgramAt::of(u);
    drop(fw);
    trace_sub("reclaim");
    if !saved_adts.is_empty() {
        let files: Vec<u32> = saved_adts.iter().map(|(d, _)| u.prog.def(*d).file).collect();
        crate::cache::layout_edit_committed(up, files.into_iter());
    }
    (*consts_out, *failed_out, *scope_out, *full_inputs_out, *ctfe_out) = (saved_consts, saved_failed, scope, full_inputs, ctfe_relevant);
    true
}
