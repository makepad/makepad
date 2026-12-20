//! A refused transaction: nothing installs, the running versions come back, and the refusal
//! retries with the failing items left at their running text where it can.

use super::*;

/// Puts the program's tables back as before the commit and drops everything built from the
/// refused text.
pub(super) unsafe fn rollback_refused(up: *mut Unit, consts_hit: &[DefId], added_impls: &[DefId], visible_crates: &[bool], rekeyed: bool, tables: &mut Tables, rebuild: &Rebuild, staged: &mut Staged, pause: &LayoutPause, out: &mut Outcome) {
    let u = &mut *up;
    let Tables { news, news_pairs, added_defs, removed_defs, use_undo, redeclared, saved_adts, saved_variants, saved_traits, saved_consts, saved_failed, scope, full_inputs, ctfe_relevant, carry, changed_owners, imports0, journal_start, .. } = tables;
    let (full_inputs, ctfe_relevant, carry, imports0, journal_start) = (*full_inputs, *ctfe_relevant, *carry, *imports0, *journal_start);
    let (saved_adts, saved_variants, saved_consts, saved_failed) = (std::mem::take(saved_adts), std::mem::take(saved_variants), std::mem::take(saved_consts), std::mem::take(saved_failed));
    let Rebuild { slots, fresh, .. } = rebuild;
    let Staged { copies_before, aliases_before, evicted_exemplars, .. } = staged;
    let LayoutPause { staged_keeps, pre_paused, .. } = pause;
    let pre_paused = *pre_paused;
    if pre_paused {
        crate::inspect::instrument::resume_program();
    }
    // the running code's copies are on the record again (with what the dropped builds noted:
    // a host noted only there is built again for nothing, never left out)
    for (id, hosts) in copies_before.drain(..) {
        for h in hosts {
            crate::jit::insert_inlined_into(u, id, h);
        }
    }
    if !staged_keeps.is_empty() {
        u.kept_old.retain(|s, _| !staged_keeps.contains(s));
        let fns = &u.fns;
        crate::zone_alloc::kept_with(|| u.kept_at = u.kept_old.keys().filter_map(|&s| match *fns[s as usize].key() { FnKey::Closure(f, e, _) => Some((f, e)), _ => None }).collect());
    }
    // nothing installs: the running versions come back, and everything built from the
    // refused text is dropped (built again from the running text when needed)
    u.flush_cache_records();
    let fw = jit::front_write();
    let from = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
    u.prog.unbind_defs(&added_defs);
    u.prog.unbind_imports_from(imports0);
    u.prog.rebind_use(std::mem::take(use_undo));
    if !added_impls.is_empty() { u.tcx.uncollect_impls(&added_impls); }
    u.prog.rebind_defs(&removed_defs);
    for (k, &(o, n)) in news.iter().enumerate().rev() {
        u.prog.revert_version(o, n, &news_pairs[k]);
    }
    recollect_impls(u, &removed_defs, scope.as_deref());
    restore_traits(u, &saved_traits, scope.as_deref());
    if !added_defs.is_empty() || !removed_defs.is_empty() { u.advance_pool_types(); }
    let _ = redeclare(u, &redeclared, scope.as_deref());
    publish_reload(u, &news, full_inputs, scope.as_deref());
    if carry && !ctfe_relevant {
        let files: Vec<u32> = news.iter().flat_map(|&(a, b)| [a, b]).collect();
        carry_gandalf(u, from, &visible_crates, if full_inputs { None } else { Some(&files) }, &changed_owners);
    }
    unsafe { u.prog.reclaim_caches(); }
    // the running enum variants and struct layouts come back with the versions, under the
    // same write: a background type check reads them (and the declarations they publish)
    for (d, had) in saved_variants {
        u.prog.restore_variants(d, &had);
    }
    if !saved_adts.is_empty() {
        for (d, a) in saved_adts {
            if a.is_enum { u.tcx.insert_ctor_sigs(d, &a); }
            u.tcx.adts.insert(d, a);
        }
        u.tcx.publish_collected();
        u.lay.clear();
        out.lines.retain(|l| !l.starts_with("field `"));
    }
    u.publish_owner_verdicts();
    drop(fw);
    if rekeyed { crate::cache::rekey_after_revert(up); }
    jit::bump_patch_epoch();
    // (no callee summary made from the refused text stays)
    u.ip_summaries.clear_all();
    // SPCS: nor a parameter summary. The rebuilt aliases stay aliases of the exemplars they ran
    // (the install that detaches them never came; one detached otherwise runs its exemplar's
    // code again, its word untouched); the exemplars the build evicted stay out of the pool (an
    // instance of their key compiled from here on becomes the key's exemplar)
    u.param_summaries.clear();
    u.shape_pool = Default::default();
    trace_count("spcs_exemplars_evicted", evicted_exemplars.len());
    for &(l, p) in aliases_before.iter() {
        let (lf, pf) = (&u.fns[l as usize], &u.fns[p as usize]);
        if lf.alias_of().is_none() && !lf.is_compiled() && pf.is_compiled() && pf.alias_of().is_none() && pf.meta().build_err.is_none() && crate::stale::lookup(pf.code).is_none() {
            u.attach_alias(l, p);
        }
    }
    let mut invalidated = u.reload_rir.take().unwrap_or_default();
    invalidated.extend(slots.iter().chain(fresh.iter()).copied());
    invalidated.extend((journal_start..u.fns.len()).map(|i| i as u32));
    for id in invalidated {
        let f = &mut u.fns[id as usize];
        f.meta_mut().rir = None;
        f.meta_mut().build_err = None;
        f.meta_mut().spec = None;
        u.reload_errors.remove(&id);
        u.reload_specs.remove(&id);
        // (a body of the refused text; one of an older version stays: that version's closures
        // are lowered from it, and only it can give them their bodies)
        if u.bodies.get(&id).is_some_and(|b| news.iter().any(|&(_, n)| n == b.file)) {
            u.bodies.remove(&id);
        }
    }
    if full_inputs {
        let (prog, sc) = (&u.prog, scope.as_deref());
        u.consts.retain(|(d, _), _| !in_scope(prog, sc, *d));
        u.const_failed.retain(|(d, _)| !in_scope(prog, sc, *d));
    }
    for k in consts_hit.iter() {
        let ks: Vec<(DefId, Vec<TyId>)> = u.consts.keys().filter(|(d, _)| d == k).cloned().collect();
        for x in ks {
            u.consts.remove(&x);
        }
    }
    for ((d, args), v) in saved_consts {
        u.put_const(d, args, v);
    }
    for k in saved_failed {
        u.const_failed.insert(k);
    }
}

/// The refusal's outcome: a restart or a refusal with its reasons, after the retries that may
/// still patch a part of the edit.
pub(super) unsafe fn report_refusal(up: *mut Unit, edits: &[Edit], mut out: Outcome, kept: Option<usize>, retry_sources: Vec<(u32, String, Vec<u8>)>, breaking: &[DefId], frame_restart: Option<String>, miss_mark: usize, hold: bool, t0: Instant, retries: usize, module: bool, base: &IncludeBase, errs: Vec<String>, as_restart: bool) -> Outcome {
    let u = &mut *up;
    out.rung = if as_restart { Rung::Restart } else { Rung::Refuse };
    out.lines.extend(errs);
    // A body that names an item of a module the file selection deferred (its outline
    // declares the name, nothing has loaded it) fails to resolve it here, as a build of that
    // body does; a build's outer compile loads the module and builds again (jit.rs
    // load_deferred), and so does the edit (apply_update): the whole edit, not a part of it.
    if !as_restart {
        out.deferred = u.prog.misses_to_load(&crate::program::missing_since(miss_mark));
        if !out.deferred.is_empty() {
            return out;
        }
    }
    if as_restart && hold {
        match hold_back(up, &edits, &out.lines, t0, retries, base) {
            Ok(r) => return r,
            Err(Some(why)) => out.lines.push(why),
            Err(None) => {}
        }
    }
    if let Some(why) = frame_restart {
        // These types cannot take their new layout while a frame holds one: layout_edit's
        // "takes its new layout" notes (struct and enum) are no longer true. Done after
        // hold_back, so its decision still sees the same reasons as before.
        for &d in breaking.iter() {
            let p = u.prog.def_path(d);
            let (s, e) = (format!("struct `{p}` takes its new layout:"), format!("enum `{p}` takes its new layout ("));
            out.lines.retain(|l| !l.starts_with(&s) && !l.starts_with(&e));
        }
        // restart_for_edit uses the first line as its headline: name the holder there too.
        out.lines.retain(|l| l != &why);
        out.lines.insert(0, why);
    }
    // A complete item may still fail checking. Remove only items located by diagnostics,
    // restore their running identities, and retry through the same transaction gate.
    // Every retry drops authored items; a fixed bound also caps pathological diagnostics.
    if !as_restart && !retry_sources.is_empty() {
        let mut retry = Vec::new();
        let mut dropped = false;
        let mut n_kept = kept.unwrap_or(0);
        for (file, path, src) in retry_sources {
            let spans = rust_spans(&src, u.prog.files[file as usize].edition);
            let mut bad = Vec::new();
            for error in &out.lines {
                let Some(rest) = error.strip_prefix(&format!("{}:", path)) else { continue };
                let mut parts = rest.split(':');
                let (Some(line), Some(col)) = (parts.next().and_then(|s| s.parse::<usize>().ok()), parts.next().and_then(|s| s.parse::<usize>().ok())) else { continue };
                let start = if line <= 1 { Some(0) } else { src.iter().enumerate().filter(|(_, b)| **b == b'\n').nth(line - 2).map(|(i, _)| i + 1) };
                if let Some(start) = start { bad.push(start + col.saturating_sub(1)); }
            }
            let mut usable = Vec::new();
            for (lo, hi) in spans {
                if bad.iter().any(|&p| lo <= p && p < hi) { continue; }
                usable.extend_from_slice(&src[lo..hi]);
                usable.push(b'\n');
            }
            if !bad.is_empty() {
                if let Some((next, n)) = compose_partial(&u.prog, file, &usable) {
                    // Compare tokens: whitespace inserted by composition is not progress.
                    let a = u.prog.parse_version(file, &path, src.clone()).ok();
                    let b = u.prog.parse_version(file, &path, next.clone()).ok();
                    if a.as_ref().zip(b.as_ref()).is_some_and(|(a, b)| toks_norm(&a.pf, 0, a.pf.src_len, &[]) != toks_norm(&b.pf, 0, b.pf.src_len, &[])) {
                        dropped = true;
                        n_kept += n;
                        retry.push(Edit { file, path, src: next });
                        continue;
                    }
                }
            }
            retry.push(Edit { file, path, src });
        }
        if dropped {
            let mut r = apply_locked(up, retry, Vec::new(), t0, 2, retries - 1, module, base);
            if r.rung == Rung::Patch {
                r.kept = n_kept.max(r.kept);
                r.lines.retain(|l| !l.starts_with("incomplete:"));
                r.lines.push(format!("incomplete: {} item(s) kept at their running version", n_kept));
            }
            return r;
        }
    }
    return out;
}
