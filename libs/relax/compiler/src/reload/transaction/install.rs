//! Phase 6 of a transaction: install the staged code as one patch group.

use super::*;

/// Installs the staged code and forwarders as one patch group, retires what a layout change
/// replaced, and leaves `out.undo` for a rollback.
pub(super) unsafe fn commit_patch(up: *mut Unit, olds: &[u32], const_defs: &[DefId], consts_hit: Vec<DefId>, reached: &Reached, added_impls: &[DefId], field_counts: (usize, usize), kept: Option<usize>, rekeyed: bool, cache_ahead0: u64, transaction: u64, mut tables: Tables, fv_cx: Option<std::rc::Rc<crate::borrowck::field_views::SummaryCx>>, rebuild: &Rebuild, mut batch: Staged, pause: LayoutPause, t3: Instant, out: &mut Outcome) {
    let Rebuild { slots, fresh, flagged, inlining_callers, .. } = rebuild;
    let Staged { staged, pre, pre_n, copies_before, rebind, retarget, homes, rebuilt_hosts, aliases_before, evicted_exemplars, .. } = &mut batch;
    let LayoutPause { staged_keeps, breaking, pre_paused, .. } = &pause;
    let (field_named, field_deps) = field_counts;
    let u = &mut *up;
    let pool = u.hydrate.pool_bridge().is_some();
    let mut failed = false;
    let gen = u.begin_patch();
    out.group = gen;
    if !reached.fresh_held.is_empty() {
        crate::zone_alloc::kept_with(|| u.layout_groups.push(gen));
    }
    crate::zone_alloc::kept_with(|| for &(_, n) in &tables.news { u.file_gen.insert(n, gen); });
    // the rebound older versions run the new ones through forwarders (jit::install_forward): per
    // new slot, its lineage's cell jumps to it, and every other older version paired with it jumps
    // to the cell (and is never looked at again). A lineage without a cell yet makes its oldest
    // version the cell. Cells go first: a version that becomes a forwarder may be what its cell
    // jumps to until then (no jump cycle at any moment).
    let forwards: Vec<(u32, u32, bool)> = {
        let u = &*up;
        let mut targets: Vec<u32> = rebind.iter().map(|x| x.1).collect();
        targets.sort_unstable();
        targets.dedup();
        let (mut cells, mut rest) = (Vec::new(), Vec::new());
        for n in targets {
            let mut olds: Vec<u32> = rebind.iter().filter(|x| x.1 == n).map(|x| x.0).collect();
            olds.sort_unstable();
            let cell = olds.iter().copied().find(|&o| u.forward_of(o).is_some()).unwrap_or(olds[0]);
            for o in olds {
                if o == cell || u.forward_of(o).is_some() { cells.push((o, n, true)); } else { rest.push((o, cell, false)); }
            }
        }
        cells.extend(rest);
        cells
    };
    trace_count("forwarders", forwards.len());
    // (a layout patch installs under the pause its frames were asked in: `breaking` above)
    let paused = *pre_paused;
    for (id, r) in pre.drain(..) {
        match r {
            // These slots were lazy. A body lowered against this edit must
            // roll back with it. Unrelated failures can stay lazy.
            Ok(c) if pool || jit::built_direct(&*up, id) => {
                if let Err(e) = jit::install_patched(up, id, &c.0, c.1, &c.2, gen) {
                    out.lines.push(format!("link error in {}: {}", (&*up).fns[id as usize].name(), e));
                    failed = pool;
                    if failed { break; }
                }
            }
            Err(_) if pool => {}
            Ok(c) => {
                jit::install_first(up, id, &c.0, c.1, &c.2, c.3);
            }
            Err(e) => {
                jit::install_failed(up, id, &e);
            }
        }
    }
    // real-time code's new references are walked before its new code goes in, as a tier-up's are
    // (jit::realtime_before_install; here on the owner: the walk compiles them now). The precompile
    // above leaves the uncompiled callees that existed before the edit to the background, and a
    // real-time thread running the new code met them as lazy stubs (the rt_lock live case: the new
    // callee's own callee, a std fn with no code yet). The old code runs until the install.
    let rt: Vec<jit::RtBuild> = staged.iter().map(|(id, c)| jit::realtime_before_install(up, *id, &c.2)).collect();
    // SPCS: the rebuilt aliases stop running their exemplars' code as their own goes in (each
    // keeps its word until then: no call meets a lazy stub), and an alias a rebuilt exemplar took
    // since the commit (aliases_before has the rest) goes to its stub: it builds from the new
    // text at its next call. No alias follows an exemplar to code built for another text.
    let mut detached_aliases: Vec<(u32, u32)> = Vec::new();
    trace_count("spcs_exemplars_evicted", evicted_exemplars.len());
    {
        let u = &mut *up;
        for &(l, p) in aliases_before.iter() {
            if u.fns[l as usize].alias_of() == Some(p) && u.detach_alias_keep_word(l).is_some() {
                detached_aliases.push((l, p));
            }
        }
        for (id, _) in staged.iter() {
            for l in u.detach_all_aliases_of(*id) {
                detached_aliases.push((l, *id));
            }
        }
    }
    let logical: crate::fxhash::HashSet<_> = detached_aliases.iter().map(|&(l, _)| l).collect();
    let (aliases, others): (Vec<_>, Vec<_>) = staged.drain(..).partition(|(id, _)| logical.contains(id));
    for (id, c) in aliases.into_iter().chain(others) {
        if failed { break; }
        let installed = if homes.contains(&id) { jit::install_unforwarded(up, id, &c.0, c.1, &c.2, gen) } else { jit::install_patched(up, id, &c.0, c.1, &c.2, gen) };
        match installed {
            Ok(_) => {
                let u = &*up;
                out.names.push(u.fns[id as usize].name().to_string());
            }
            Err(e) => {
                out.lines.push(format!("link error in {}: {}", (&*up).fns[id as usize].name(), e));
                failed = pool;
            }
        }
    }
    crate::zone_alloc::kept_with(|| (&mut *up).built_digests.clear());
    // (a detached alias whose own code did not go in builds at its next call)
    for &(l, _) in &detached_aliases {
        (&*up).stub_if_unbuilt(l);
    }
    // (the slots outside the real-time set are its walk's to take from here: their new code is in)
    drop(rt);
    for (id, target, cell) in forwards {
        if failed { break; }
        if let Err(e) = jit::install_forward(up, id, target, cell, gen) {
            out.lines.push(format!("link error in {}: {}", (&*up).fns[id as usize].name(), e));
            failed = pool;
        }
    }
    // the closures this patch leaves on code of a text the program no longer has: entered in
    // kept_old before the checks, with this generation (a later keep of one leaves its first)
    {
        let u = &mut *up;
        for &o in staged_keeps {
            if failed { break; }
            // (never inlined again: no build takes a superseded body, I3)
            jit::mark_patched(u, o);
            // (a cell that keeps forwarding to its kept target is that target's line)
            let cell = matches!(u.forward_of(o), Some((_, true)));
            if let Some(e) = u.kept_old.get_mut(&o) {
                e.0 = gen;
                let why = e.1;
                if !cell {
                    eprintln!("relax live: kept `{}`{} on the code of a text the program no longer has (patch gen {gen}: {why})", u.fns[o as usize].name(), closure_at(u, o));
                }
            }
        }
    }
    // (the instances that resolve to another fn now: no lineage, each jumps to its fn)
    for &(id, target) in retarget.iter() {
        if failed { break; }
        let u = &*up;
        if !matches!(*u.fns[id as usize].key(), FnKey::Plain(_)) {
            out.lines.push(format!("forwarded: `{}` runs `{}`", u.fns[id as usize].name(), u.fns[target as usize].name()));
        }
        if let Err(e) = jit::install_forward(up, id, target, false, gen) {
            out.lines.push(format!("link error in {}: {}", (&*up).fns[id as usize].name(), e));
            failed = pool;
        }
    }
    if failed {
        // A pool link or icache sync can fail after earlier slots released.
        // Retire that generation before resuming frames or changing the fence.
        let u = &mut *up;
        u.rollback_gen(gen);
        u.layout_groups.retain(|&g| g != gen);
        for &(_, file) in &tables.news { u.file_gen.remove(&file); }
        aliases_before.extend(detached_aliases);
        rollback_refused(up, &consts_hit, added_impls, &reached.visible_crates, rekeyed, &mut tables, rebuild, &mut batch, &pause, out);
        out.rung = Rung::Restart;
        out.names.clear();
        return;
    }
    let Tables { news, news_pairs, added_defs, removed_defs, mut use_undo, redeclared, saved_adts, saved_variants, saved_traits, saved_consts, saved_failed, scope, full_inputs, coros0, .. } = tables;
    // Rebuilt hosts now call the forwarders. Only rollback can bring their old copies back.
    if !rebuilt_hosts.is_empty() {
        let u = &mut *up;
        for &(o, _) in rebind.iter() {
            let mut removed = Vec::new();
            u.retain_copies(o, |host| {
                if !rebuilt_hosts.contains(host) { return true; }
                removed.push(*host);
                false
            });
            if !removed.is_empty() { copies_before.push((o, removed)); }
        }
    }
    // Rebuilt hosts pick up the edit on reentry.
    for &id in flagged.iter() { jit::mark_patched(&mut *up, id); }
    let u = &mut *up;
    // the patch event (flight recorder `reload.patch`; inspect `stale` names it)
    if !saved_adts.is_empty() {
        LAYOUT_GROUP.store(gen, std::sync::atomic::Ordering::Relaxed);
    }
    let layout_names: Vec<String> = saved_adts.iter().map(|(d, _)| def_name(&u.prog, *d)).collect();
    let mut event = {
        let mut shown: Vec<&str> = out.names.iter().take(4).map(String::as_str).collect();
        if out.names.len() > 4 { shown.push(".."); }
        format!("gen {}: {} fn(s) [{}]{}", gen, out.names.len(), shown.join(", "), if layout_names.is_empty() { String::new() } else { format!("; layout of {}", layout_names.join(", ")) })
    };
    // A layout patch retires the code built for the old layout under the install's pause.
    if !breaking.is_empty() {
        let breaking_names: Vec<String> = breaking.iter().map(|d| def_name(&u.prog, *d)).collect();
        let rebuilt: std::collections::HashSet<u32> = u.patch_log.iter().filter(|(_, g)| *g == gen).map(|(id, _)| *id).collect();
        let why = format!("layout-changing patch gen {} (fields or variants of {}) replaced it: code built for the old layout never runs again", gen, breaking_names.join(", "));
        let started = std::time::Instant::now();
        crate::invalid::invalidate(u, |g| matches!(g, crate::invalid::Group::Patch { slot, gen: g0 } if g0 < gen && rebuilt.contains(&slot)), gen, "invalidated code", None, &why);
        let first = crate::invalid::invalidate_first(u, gen, &why, detached_aliases.iter().map(|x| x.0));
        let us = started.elapsed().as_micros() as u64;
        crate::invalid::layout_fill_took(us);
        event.push_str(&format!("; first code: {} ranges, {} bytes; retired in {} us", first.bodies.len(), first.bytes, us));
        for warning in first.warnings {
            offer_restart(&warning);
            out.lines.push(warning);
        }
        crate::invalid::patch_event(gen, event);
        let frames = crate::invalid::report_old_frames(u, gen, &why, &first.bodies, paused);
        if frames > 0 {
            out.lines.push(format!("{frames} thread(s) have a frame in the first-version code of a rebuilt fn: each parks when it returns there; the restart is offered ({tool} inspect {} stale)", std::process::id(), tool = crate::tool_name()));
        }
    } else {
        crate::invalid::patch_event(gen, event);
    }
    let u = &mut *up;
    u.reload_rir = None;
    // Keep the historical conservative invalidation, but touch only cached failures
    // and speculative results that actually exist, not every slot in the program.
    let mut transient = std::mem::take(&mut u.reload_errors);
    transient.extend(std::mem::take(&mut u.reload_specs));
    trace_count("invalidated_transients", transient.len());
    for id in transient {
        let f = &mut u.fns[id as usize];
        f.meta_mut().build_err = None;
        f.meta_mut().spec = None;
    }
    for d in &consts_hit {
        if !const_defs.contains(d) {
            out.lines.push(format!("note: const `{}` is evaluated again (it depends on a changed const)", def_name(&u.prog, *d)));
        }
    }
    out.files = olds.iter().map(|o| news.iter().find(|(x, _)| x == o).map_or(*o, |(_, n)| *n)).collect();
    // (the slots the patch made that run another instance's code: its precompile's, built
    // from the new text, or an exemplar's that a rollback may replace)
    let attached_aliases: Vec<u32> = (rebuild.n0..u.fns.len()).filter(|&s| u.fns[s].alias_of().is_some()).map(|s| s as u32).collect();
    let coros: Vec<u32> = u.tcx.coro_slot_ty.keys().into_iter().filter(|s| !coros0.slots.contains(s)).collect();
    out.undo = Some(Undo { rekeyed, group: gen, versions: news.clone(), pairs: news_pairs.clone(), added: added_defs.clone(), removed: removed_defs.clone(), consts: saved_consts, consts_hit: consts_hit.clone(), adts: saved_adts, variants: saved_variants, const_failed: saved_failed, full_inputs, scope: scope.clone(), uses: std::mem::take(&mut use_undo), traits: saved_traits, redeclared, copies_before: std::mem::take(copies_before), detached_aliases, attached_aliases, coros });
    out.rung = Rung::Patch;
    report_unsound(up, gen);
    if let Some(fv_cx) = fv_cx { fv_session_keep(transaction, fv_cx); }
    trace_count("inlining_callers", inlining_callers.len());
    if let Some(n) = kept {
        out.lines.push(format!("incomplete: {} item(s) kept at their running version", n));
    }
    out.work = [slots.len() + fresh.len(), *pre_n, (jit::CACHE_AHEAD.load(std::sync::atomic::Ordering::Relaxed) - cache_ahead0) as usize, field_named, field_deps];
    trace_stage("install");
    out.ms[3] = t3.elapsed().as_secs_f64() * 1e3;
}

/// The borrow errors the build of patch group `gen` found: its code runs until they settle it
/// (`settle_verdicts`). A refused edit's never get here.
unsafe fn report_unsound(up: *mut Unit, gen: u32) {
    let u = &*up;
    if crate::run::QUIET.load(Ordering::Relaxed) { return; }
    let mut said: Vec<String> = Vec::new();
    for id in unverified_patch(up, gen) {
        let jit::Verdict::Failed(events) = u.verdict_state(id) else { continue };
        for ev in &events {
            let error = ev.error.render();
            if said.contains(&error) { continue; }
            crate::gandalf_out::print_failed(ev);
            said.push(error);
        }
    }
}
