//! Phase 5 of a transaction: compile everything the patch installs, pair the running closures
//! and suspended futures with their new code, and check no frame runs a layout that goes.

use super::*;

/// Compiles the selected slots, and a bounded part of what they newly reach. Nothing installs.
pub(super) unsafe fn stage_build(up: *mut Unit, reached: &Reached, consts_hit: &[DefId], keys: &ConstKeys, tables: &Tables, rebuild: &Rebuild, retarget: &[(u32, u32)], found: &mut Findings) -> Staged {
    let u = &mut *up;
    let Reached { body_defs, .. } = reached;
    let Tables { news, added_defs, ctfe_relevant, .. } = tables;
    let ctfe_relevant = *ctfe_relevant;
    let linked_process = keys.linked_process;
    let Rebuild { slots, fresh, n0, .. } = rebuild;
    let n0 = *n0;
    let Findings { errs, real, as_restart, .. } = found;
    let mut staged: Vec<(u32, Code)> = Vec::new();
    let mut pre: Vec<(u32, Result<Code, String>)> = Vec::new();
    let mut pre_n = 0usize;
    // (what an earlier patch built and did not install is not this one's)
    crate::zone_alloc::kept_with(|| u.built_digests.clear());
    // The copy records (`inlined_into`) of the slots built again start over, as their builds note
    // them again; a refused edit drops those builds, and the running code keeps the copies it
    // holds: their records come back (below, `copies_before`). (A refused layout edit left a host
    // whose dropped build took no copy off the record, and the next edit of the copied fn did not
    // build it again: the host ran the old copy, 11-22.)
    let mut copies_before: Vec<(u32, Vec<u32>)> = Vec::new();
    let mut aliases_before: Vec<(u32, u32)> = Vec::new();
    let mut evicted_exemplars: Vec<u32> = Vec::new();
    let mut coro_before: Vec<CoroBefore> = Vec::new();
    let mut fronts = jit::PatchFronts::new();
    let replaced = slots.iter().chain(fresh.iter()).chain(retarget.iter().map(|(id, _)| id)).copied();
    if let Some(why) = reach::fixed_in_base(u, replaced.flat_map(|id| [Some(id), u.plain_twin_of(id).filter(|&t| u.fns[t as usize].is_compiled())]).flatten()) {
        errs.push(why);
        *as_restart = true;
    }
    if errs.is_empty() {
        coro_before = forget_coroutines(u, slots.iter().chain(fresh.iter()).copied());
        // the callee summaries made from the old text go before any build of this batch reads
        // one: a summary may stand, through other summaries, on a body that changes here
        u.ip_summaries.clear_all();
        forget_initializers(u, consts_hit);
        // SPCS: a rebuilt alias keeps running its exemplar's code until its own installs (its
        // frames run that code: pause_for_layout); a rebuilt exemplar lends its old code to no
        // new alias from here on
        for &id in slots.iter().chain(fresh.iter()).chain(retarget.iter().map(|(id, _)| id)) {
            if let Some(p) = u.fns[id as usize].alias_of() {
                aliases_before.push((id, p));
            }
            if u.shape_pool.evict_phys(id) {
                evicted_exemplars.push(id);
            }
        }
        for &id in slots.iter().chain(fresh.iter()) {
            // SPEC-V: the edited bodies are checked before any caller of this batch looks at them; one
            // without a clean verdict is flagged (unverified code is not inlined)
            let unverified = !u.certify(id);
            if unverified { crate::jit::note_unverified(u, id); }
            let copies = u.take_copies(id);
            if !copies.is_empty() { copies_before.push((id, copies)); }
            let f = &mut u.fns[id as usize];
            f.set_unverified(unverified, Ordering::Relaxed);
            f.meta_mut().rir = None;
            f.meta_mut().build_err = None;
            f.meta_mut().spec = None;
            u.reload_errors.remove(&id);
            u.reload_specs.remove(&id);
        }
        // SPEC-V: the unverified-mode twins of the edited bodies are the old text: rebuilt if they had
        // code, else only forgotten (they compile from the new text on their first call)
        // (a twin that inlined an edited body is rebuilt as one of `slots` already)
        let plain: Vec<u32> = slots.iter().chain(fresh.iter()).filter_map(|&id| u.plain_twin_of(id)).filter(|t| !slots.contains(t) && !fresh.contains(t)).collect();
        for &id in &plain {
            let f = &mut u.fns[id as usize];
            f.meta_mut().rir = None;
            f.meta_mut().build_err = None;
            f.meta_mut().spec = None;
            u.reload_errors.remove(&id);
            u.reload_specs.remove(&id);
        }
        // Module base slots only supply RIR. Their twins are already in the dependency
        // closure above; rebuild compiled twins and leave cold twins for first use.
        let targets: Vec<u32> = slots.iter().chain(fresh.iter()).copied().chain(plain.iter().copied().filter(|&id| u.fns[id as usize].is_compiled())).filter(|&id| {
            !crate::sandbox::is_sandboxed_slot(u, id)
                && (!matches!(*u.fns[id as usize].key(), FnKey::Sandbox(_) | FnKey::Ctfe(_)) || u.fns[id as usize].is_compiled())
        }).collect();
        // host slots: front ends under the lock, back ends without it (program threads keep
        // running and compiling); twins under the lock (their transform places sandbox data)
        let (twins, host): (Vec<u32>, Vec<u32>) = targets.into_iter().partition(|id| under_lock(&*up, *id));
        let threads = jit::patch_workers(&u.session);
        for (id, r) in jit::compile_batch_direct_o3(up, &host, threads, &mut fronts) {
            match r {
                Ok(c) => staged.push((id, c)),
                Err(e) => {
                    let u = &*up;
                    errs.push(format!("{}: {}", u.fns[id as usize].name(), e));
                }
            }
        }
        for id in twins {
            match compile_guarded(up, id) {
                Ok(c) => {
                    jit::keep_built_digest(up, id);
                    staged.push((id, c));
                }
                Err(e) => {
                    let u = &*up;
                    errs.push(format!("{}: {}", u.fns[id as usize].name(), e));
                }
            }
        }
    }
    for c in &coro_before {
        let u = &*up;
        let Some((ty, state)) = c.state else { continue };
        match u.tcx.coro_shapes.get(&ty) {
            // (not lowered here: its next lowering is checked by the frame alone)
            None => u.tcx.coro_shapes.insert(ty, state),
            Some(new) if !crate::lower::same_coro_state(&new, &state) => {
                errs.push(format!("suspended `{}` values {}", u.fns[c.slot as usize].name(), crate::lower::ANOTHER_STATE));
                *as_restart = true;
            }
            Some(_) => {}
        }
    }
    // Linked code's type-level uses show here, as its readers lower: an evaluation of the new text
    // (publish_reload dropped the evaluations of the old; a const no constant context names is not
    // read by one). The types of the code around them changed: none of it installs.
    if linked_process && ctfe_relevant && real.is_empty() {
        let u = &*up;
        if let Some(d) = const_read_by_a_type(u, &consts_hit) {
            *errs = vec![format!("const `{}` is used in a type (an array length or const generic argument): its users' types change -- restart the app", def_name(&u.prog, d))];
            *as_restart = true;
        }
    }
    if errs.is_empty() {
        // Only newly created slots are prepared ahead synchronously. Existing edited slots,
        // inlined callers and invalidated Drop glue are already rebuilt in staged; their
        // installed code is kept until replacement, so none needs an exception here.
        let mut roots: Vec<u32> = Vec::new();
        let mut data = crate::fxhash::HashSet::default();
        for (_, c) in &staged {
            referenced_slots(&c.2, &mut roots);
            data_slots(&*up, &c.2, &mut data, &mut roots);
        }
        for &(id, _) in &staged {
            if matches!(*(&*up).fns[id as usize].key(), FnKey::Sandbox(_)) {
                roots.extend(crate::sandbox::extra_refs(&*up, id));
            }
        }
        let seeds: Vec<u32> = staged.iter().map(|s| s.0).collect();
        // an error in code the edit made (a new closure of a changed fn) refuses the edit; one
        // in code it merely reaches is reported as its first call would
        let mine = |u: &Unit, id: u32| match u.fns[id as usize].key() {
            FnKey::Closure(file, _, _) => news.iter().any(|(_, n)| n == file),
            FnKey::Inst(d, _) => body_defs.contains(d) || consts_hit.contains(d) || added_defs.contains(d),
            _ => false,
        };
        // a bounded part before the install (a new derive can reach thousands of std fns: a
        // second of compiling would stall the edit); the rest compiles on its first call
        match compile_reachable_from(up, roots, seeds, &mine, PRECOMPILE_SYNC, n0, &mut fronts) {
            Ok(b) => {
                pre_n = b.len();
                pre = b;
            }
            Err(e) => errs.extend(e),
        }
    }
    // (a coroutine whose running code the disk pool holds has its frame from there: its lowering
    // compares the two, lower.rs finish)
    *as_restart |= errs.iter().any(|e| e.contains(crate::lower::ANOTHER_STATE));
    Staged { staged, pre, pre_n, copies_before, rebind: Vec::new(), kept_closures: Vec::new(), retarget: Vec::new(), homes: Vec::new(), rebuilt_hosts: Vec::new(), coro_before, aliases_before, evicted_exemplars, fronts }
}

/// The poll functions among `slots` (a twin's: its base's) are lowered again from their text: the
/// lowering their frame was found by read the old one.
unsafe fn forget_coroutines(u: &mut Unit, slots: impl Iterator<Item = u32>) -> Vec<CoroBefore> {
    let mut before: Vec<CoroBefore> = Vec::new();
    for s in slots {
        let slot = if let FnKey::Plain(b) = *u.fns[s as usize].key() { b } else { s };
        if !matches!(*u.fns[slot as usize].key(), FnKey::Closure(file, ce, _) if u.tcx.coroutines.contains(&(file, ce))) || before.iter().any(|c| c.slot == slot) { continue; }
        let state = u.tcx.coro_slot_ty.get(&slot).and_then(|t| Some((t, u.tcx.coro_shapes.get(&t)?)));
        before.push(CoroBefore { slot, rir: u.coro_rir.get(&slot), state });
    }
    if !before.is_empty() {
        let _fw = jit::front_write();
        u.coro_rir.retain_exclusive(|id, _| !before.iter().any(|c| c.slot == *id));
        u.tcx.coro_shapes.retain_exclusive(|t, _| !before.iter().any(|c| c.state.is_some_and(|s| s.0 == *t)));
    }
    before
}

/// One new version a stored value is paired with, built as the patch's other slots are.
unsafe fn compile_one(up: *mut Unit, id: u32, fronts: &mut jit::PatchFronts) -> Result<Code, String> {
    if under_lock(&*up, id) { return compile_guarded(up, id); }
    jit::compile_batch_direct_o3(up, &[id], 1, fronts).pop().map_or_else(|| Err("no build".into()), |(_, r)| r)
}

/// closures stored by the running version (handlers, callbacks): an old closure whose parent
/// was rebuilt runs the new version of itself when the alignment of the parent's two texts
/// says which new closure that is (align_closures: by text, then by place between unchanged
/// neighbours) and it has the same signature and captures (same environment layout);
/// otherwise it keeps its own code (memory-safe; reported, and waiting for a restart when
/// values of it may be stored: kept_closure_line). The new code is built now if the edit's
/// precompile did not reach it. A lineage's cell is paired through the code it runs (its
/// target's pair), and an older version that forwards to the cell (install_forward) follows
/// the cell and is not looked at again: an edit's work stays the same however many edits came
/// before.
pub(super) unsafe fn rebind_closures(up: *mut Unit, olds: &[u32], tables: &Tables, rebuild: &Rebuild, staged: &mut Staged, out: &mut Outcome) {
    let Tables { removed_defs, .. } = tables;
    let Rebuild { slots, fresh, .. } = rebuild;
    let Staged { staged, pre, rebind, kept_closures, fronts, .. } = staged;
    let u = &*up;
    let rebuilt: Vec<u32> = slots.iter().chain(fresh.iter()).copied().collect();
    let mut olds_c: Vec<u32> = Vec::new();
    let mut news_c: Vec<u32> = Vec::new();
    for id in u.closures_of_slots(rebuilt.iter().copied()) {
        trace_count("slot_visits", 1);
        let f = &u.fns[id as usize];
        if let FnKey::Closure(_, ce, _) = f.key() {
            // (what the parent's lowering makes now: of this edit's new files, or of the
            // version an earlier edit moved its def to when this patch rebuilt it for a
            // constant it reads or a body it inlined; an async fn's body is the poll block's)
            // Every old one: with code of its own, with its body inline in code this patch does
            // not rebuild (an instance over its type: `pump::<C>`, an iterator adapter's), or
            // with no code yet (a stored value of it, or an old frame that makes one, builds its
            // old text at its first call unless it is paired: a callback boxed and not yet run)
            if lowered_now(u, id) { news_c.push(id); }
            else if !matches!(u.forward_of(id), Some((_, false))) && *ce & crate::tcx::ASYNC_FN_BODY == 0 { olds_c.push(id); }
        }
    }
    {
        let parent = |c: u32| match *u.fns[c as usize].key() { FnKey::Closure(_, _, p) => p, _ => u32::MAX };
        let mut unlowered: Vec<u32> = olds_c.iter().map(|&o| parent(o)).filter(|&p| !news_c.iter().any(|&n| parent(n) == p)).collect();
        unlowered.sort_unstable();
        unlowered.dedup();
        if !unlowered.is_empty() {
            trace_count("unlowered_parents", unlowered.len());
            UNLOWERED_PARENTS.fetch_add(unlowered.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
    // the old closures this pairs: each one's own, and a cell's through its target (the
    // code it runs), by the parent and the old version of its text
    let u = &*up;
    // (whether code runs it now: its own, or a copy in code this patch does not rebuild)
    let has_code = |o: u32| { let f = &u.fns[o as usize]; f.is_compiled() || u.copies_of(o).iter().any(|h| !rebuilt.contains(h)) };
    let target = |o: u32| match u.forward_of(o) { Some((t, true)) => t, _ => o };
    let parent_of = |c: u32| match *u.fns[c as usize].key() { FnKey::Closure(f, _, p) => (p, f), _ => (u32::MAX, u32::MAX) };
    let new_file = |p: u32, o: u32| news_c.iter().find_map(|&n| match *u.fns[n as usize].key() { FnKey::Closure(f, _, q) if q == p => Some(f), _ => None })
        .or_else(|| closure_owner_def(u, o).map(|d| u.prog.def(d).file));
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for &o in &olds_c {
        let t = target(o);
        let (p, f) = parent_of(t);
        if p != u32::MAX && !lowered_now(u, t) && !groups.iter().any(|g| (g.0, g.1) == (p, f)) {
            if let Some(nf) = new_file(p, t) { groups.push((p, f, nf)); }
        }
    }
    // a closure's text and place are read from its parent's checked bodies, which the parent's
    // build may have dropped already (the closure was lowered with it)
    for &(p, _, nf) in &groups {
        let _ = jit::ensure_parent_body(up, p, nf, 0);
    }
    let u = &*up;
    trace_count("closure_trees", groups.len());
    // An old closure's (parent, file, expression) -> its new slot, or why there is none
    let mut aligned: crate::fxhash::HashMap<(u32, u32, u32), Result<u32, &'static str>> = Default::default();
    for &(p, f, nf) in &groups {
        let (Some(old), Some(new)) = (ClosureTree::of(u, p, f), ClosureTree::of(u, p, nf)) else { continue };
        for (i, r) in align_closures(&old, &new).into_iter().enumerate() {
            let r = r.and_then(|j| news_c.iter().copied().find(|&n| *u.fns[n as usize].key() == FnKey::Closure(nf, new.exprs[j], p)).ok_or(KEPT_UNMATCHED));
            aligned.insert((p, f, old.exprs[i]), r);
        }
    }
    let pair_of = |s: u32| -> Result<u32, &'static str> {
        if lowered_now(u, s) {
            return Ok(s);
        }
        let FnKey::Closure(f, ce, p) = *u.fns[s as usize].key() else { return Err(KEPT_UNMATCHED) };
        let n = aligned.get(&(p, f, ce)).copied().unwrap_or(Err(KEPT_UNMATCHED))?;
        let (a, old) = closure_shape(u, s).ok_or(KEPT_UNMATCHED)?;
        let (b, new) = closure_shape(u, n).ok_or(KEPT_SHAPE)?;
        // Local ids can change between versions. The receiver and the
        // initialized parts of each field must agree for a stored value.
        if a.parent_args != b.parent_args || a.closure_kind_ty != b.closure_kind_ty
            || a.closure_sig_as_fn_ptr_ty != b.closure_sig_as_fn_ptr_ty
            || old.by_value != new.by_value || old.shared_reborrow != new.shared_reborrow
            || old.owned_paths != new.owned_paths || old.drop_flags != new.drop_flags
            || old.fields.len() != new.fields.len() {
            return Err(KEPT_SHAPE);
        }
        let same_field = |(a, b): (TyId, TyId)| {
            if a == b { return true; }
            // An empty closure captured by value also has a file-versioned
            // type. Its paired expression must carry the same call contract
            // and no stored state on either side.
            use crate::types::TyKind;
            let tys = &u.tcx.tys;
            let (&TyKind::Closure(of, oe, old), &TyKind::Closure(nf, ne, new)) = (tys.kind(a), tys.kind(b)) else { return false };
            if old != new || !matches!(*tys.kind(old.tupled_upvars_ty), TyKind::Tuple(ts) if tys.list(ts).is_empty()) { return false; }
            let Some(&Ok(c)) = aligned.get(&(p, of, oe)) else { return false };
            *u.fns[c as usize].key() == FnKey::Closure(nf, ne, p)
                && [(of, oe), (nf, ne)].iter().all(|&(file, expr)| u.body_of(p, file)
                    .is_some_and(|body| body.min_captures.get(&expr).is_some_and(|cs| cs.captures.is_empty())))
        };
        old.fields.into_iter().zip(new.fields).all(same_field).then_some(n).ok_or(KEPT_SHAPE)
    };
    let mut pairs = Vec::new();
    let mut why: Vec<(u32, &'static str)> = Vec::new();
    for &o in &olds_c {
        match pair_of(target(o)) {
            Ok(n) => pairs.push((o, n)),
            Err(w) => {
                // (a cell that keeps forwarding to its kept target is that target's line)
                // (a closure the new text removed, or that no new closure was matched to:
                // no line while only its parent's old frame runs it, which finishes on its old
                // code as any removed code does; a HELD line when values of it were stored)
                // (one with no code: only the HELD line, as no frame runs it)
                if target(o) == o && has_code(o) && [KEPT_SHAPE, KEPT_COUNT, KEPT_REPEAT, KEPT_UNDER_KEPT].contains(&w) {
                    out.lines.push(kept_closure_line(u, o, w));
                } else if target(o) == o {
                    out.lines.extend(held_closure_line(u, o, w));
                }
                why.push((o, w));
            }
        }
    }
    // the closures of a fn the edit removed: no new text is theirs, and the parent is not
    // rebuilt, so the loop above never sees them (a HELD line when values of them were stored;
    // an old frame that still runs one finishes on it, as on any removed code)
    for o in u.closures_of_slots(u.slots_of_defs(removed_defs.iter().copied())) {
        let f = &u.fns[o as usize];
        let body = matches!(*f.key(), FnKey::Closure(_, ce, _) if ce & crate::tcx::ASYNC_FN_BODY != 0);
        if !body && target(o) == o && !olds_c.contains(&o) {
            out.lines.extend(held_closure_line(u, o, KEPT_NO_PLACE));
        }
    }
    // the closures earlier patches of these files kept: said again while they are held (a
    // patch of a file that holds nothing back ends that file's wait for a restart:
    // reverted_waits), as a held item is held again by each save of its file
    let reached: Vec<u32> = olds.iter().map(|&f| u.prog.first_version(f)).collect();
    let mut again: Vec<u32> = u.kept_old.keys().copied().filter(|&o| {
        !olds_c.contains(&o) && target(o) == o && matches!(*u.fns[o as usize].key(), FnKey::Closure(f, _, _) if reached.contains(&u.prog.first_version(f)))
    }).collect();
    again.sort_unstable();
    for o in again {
        out.lines.extend(held_closure_line(u, o, u.kept_old[&o].1));
    }
    // (an old version that already forwards to its pair: the parent was rebuilt again with
    // its file unchanged, and the forwarder runs that slot's new code as it is)
    let mut settled: Vec<u32> = Vec::new();
    // (one with no code and no copy forwards to its pair as that slot is: the pair builds at
    // its first call, as any new code this patch did not build)
    let codeless: Vec<u32> = pairs.iter().map(|p| p.0).filter(|&o| !has_code(o)).collect();
    for (o, n) in pairs {
        if matches!((&*up).forward_of(o), Some((t, _)) if t == n) {
            settled.push(o);
            continue;
        }
        let built = pre.iter().any(|(id, r)| *id == n && r.is_ok()) || staged.iter().any(|(id, _)| *id == n) || codeless.contains(&o);
        if !built {
            match compile_one(up, n, fronts) {
                Ok(c) => pre.push((n, Ok(c))),
                Err(_) => {
                    out.lines.push(kept_closure_line(&*up, o, "its new code did not build"));
                    why.push((o, "its new code did not build"));
                    continue;
                }
            }
        }
        rebind.push((o, n));
    }
    for o in olds_c {
        if !rebind.iter().any(|x| x.0 == o) && !settled.contains(&o) {
            kept_closures.push((o, why.iter().find(|x| x.0 == o).map_or(KEPT_UNMATCHED, |x| x.1)));
        }
    }
}

/// suspended async fn bodies (M5): an old poll whose parent was rebuilt resumes in the new
/// code when the new body has the same code up to its last await and the same state shape
/// (what each suspension point saved where); otherwise it finishes on its old code
pub(super) unsafe fn rebind_suspended(up: *mut Unit, tables: &Tables, rebuild: &Rebuild, staged: &mut Staged, out: &mut Outcome) {
    let Tables { news, added_defs, removed_defs, .. } = tables;
    let Rebuild { slots, fresh, .. } = rebuild;
    let Staged { staged, pre, rebind, kept_closures, fronts, .. } = staged;
    let rebuilt: Vec<u32> = slots.iter().chain(fresh.iter()).copied().collect();
    let new_files: Vec<u32> = news.iter().map(|x| x.1).collect();
    // A stored fn item can keep calling the removed constructor. Rebuilding
    // its caller does not necessarily instantiate the replacement async fn:
    // the caller's old future may still be running. Prepare matching
    // constructors so their poll bodies participate in compatibility checks.
    let replacements: Vec<(DefId, Vec<TyId>)> = {
        let u = &*up;
        let signature = |d: DefId| -> Option<Vec<Vec<u8>>> {
            let d = u.prog.def(d);
            let pf = &u.prog.files[d.file as usize];
            let item = pf.ast.item(d.item);
            let crate::ast::ItemKind::Fn(sig, body, _) = &item.kind else { return None };
            let sig = pf.ast.fn_sig(*sig);
            if !sig.asyncness { return None; }
            let end = body.map(|b| pf.ast.block(b).lo)
                .or_else(|| sig.lazy_body.map(|r| pf.tok(r.lo - 1).lo))?;
            Some(toks_norm(pf, item.lo, end, &[]))
        };
        u.slots_of_defs(removed_defs.iter().copied()).into_iter().filter_map(|id| {
            let FnKey::Inst(old, args) = u.fns[id as usize].key() else { return None };
            if !u.closures_of_slots([id]).iter().any(|&c| u.fns[c as usize].is_compiled()
                && matches!(*u.fns[c as usize].key(), FnKey::Closure(_, ce, _) if ce & crate::tcx::ASYNC_FN_BODY != 0)) {
                return None;
            }
            let sig = signature(*old)?;
            added_defs.iter().copied().find(|&d| u.prog.def_path(d) == u.prog.def_path(*old)
                && signature(d).as_ref() == Some(&sig)).map(|d| (d, args.clone()))
        }).collect()
    };
    for (d, args) in replacements {
        let id = (&*up).fn_id(FnKey::Inst(d, args));
        if !pre.iter().any(|(s, r)| *s == id && r.is_ok()) && !staged.iter().any(|(s, _)| *s == id) {
            if let Ok(code) = compile_one(up, id, fronts) { pre.push((id, Ok(code))); }
        }
    }
    // (the polls of a rebuilt parent's old bodies: kept unless rebound, below)
    let mut polls: Vec<u32> = Vec::new();
    let pairs: Vec<(u32, u32)> = {
        let u = &*up;
        let is_body = |k: &FnKey| matches!(k, FnKey::Closure(_, ce, _) if *ce & crate::tcx::ASYNC_FN_BODY != 0);
        let mut v = Vec::new();
        let parents = rebuilt.iter().copied().chain(u.slots_of_defs(removed_defs.iter().copied()));
        // the new bodies: what the lowering of a rebuilt parent, or of the async fn that
        // replaced one, makes now (lowered_now), in this edit's files or not
        let mut new_closures = u.closures_of_files(&new_files);
        new_closures.extend(u.closures_of_slots(rebuilt.iter().copied()));
        new_closures.retain(|&c| lowered_now(u, c));
        new_closures.sort_unstable();
        new_closures.dedup();
        // Values can retain any earlier constructor, including one rebound
        // by a previous edit. Compare those original states to this version
        // too, rather than leaving them on the first replacement's code.
        let old_files: Vec<u32> = u.prog.file_paths.iter().enumerate().filter_map(|(i, path)| {
            (!new_files.contains(&(i as u32)) && news.iter().any(|(old, _)| &u.prog.file_paths[*old as usize] == path)).then_some(i as u32)
        }).collect();
        let replaced_paths: Vec<String> = removed_defs.iter().map(|&d| u.prog.def_path(d)).collect();
        let mut old_closures = u.closures_of_slots(parents);
        old_closures.extend(u.closures_of_files(&old_files));
        old_closures.sort_unstable();
        old_closures.dedup();
        for o in old_closures {
            let fo = &u.fns[o as usize];
            trace_count("slot_visits", 1);
            let (FnKey::Closure(of, oce, op), true) = (fo.key(), is_body(fo.key()) && fo.is_compiled() && !matches!(u.forward_of(o), Some((_, false)))) else { continue };
            let replaced = matches!(u.fns[*op as usize].key(), FnKey::Inst(d, _) if removed_defs.contains(d) || replaced_paths.contains(&u.prog.def_path(*d)));
            if !(rebuilt.contains(op) || replaced) || lowered_now(u, o) {
                continue;
            }
            if !replaced {
                polls.push(o);
            }
            // the new body: the same parent slot (a body edit), or the async fn that replaced
            // the parent (an async fn's body edit is a new fn: same path)
            let pname = |p: u32| -> Option<String> { match u.fns[p as usize].key() { FnKey::Inst(d, a) => Some(format!("{}{:?}", u.prog.def_path(*d), a)), _ => None } };
            let want = pname(*op);
            if let Some(n) = new_closures.iter().copied().find(|&id| matches!(u.fns[id as usize].key(), FnKey::Closure(_, nce, np) if *nce & crate::tcx::ASYNC_FN_BODY != 0 && (np == op || (want.is_some() && pname(*np) == want)))) {
                v.push((o as u32, n as u32, *of, *oce));
            }
        }
        v.into_iter().map(|(o, n, _, _)| (o, n)).collect()
    };
    let mut why: Vec<(u32, &'static str)> = Vec::new();
    let mut settled: Vec<u32> = Vec::new();
    for (o, n) in pairs {
        if matches!((&*up).forward_of(o), Some((t, _)) if t == n) {
            settled.push(o);
            continue;
        }
        // the new poll code: built now if the edit's precompile did not reach it
        let built = pre.iter().any(|(id, r)| *id == n && r.is_ok()) || staged.iter().any(|(id, _)| *id == n);
        if !built {
            match compile_one(up, n, fronts) {
                Ok(c) => pre.push((n, Ok(c))),
                Err(_) => {
                    why.push((o, "its new poll code did not build"));
                    continue;
                }
            }
        }
        let u = &*up;
        let shape = |id: u32| u.tcx.coro_slot_ty.get(&id).and_then(|t| u.tcx.coro_shapes.get(&t));
        // Equal frame sizes do not make outputs or owned captures interchangeable:
        // an old caller still uses its original output ABI and drop glue.
        let interface = |id: u32| -> Option<(TyId, Vec<TyId>)> {
            let ty = u.tcx.coro_slot_ty.get(&id)?;
            let crate::types::TyKind::Closure(_, _, args) = u.tcx.tys.kind(ty) else { return None };
            Some((args.closure_sig_as_fn_ptr_ty, u.closure_storage(ty).fields))
        };
        let prefix = |id: u32| -> Option<Vec<Vec<u8>>> {
            let FnKey::Closure(file, ce, _) = u.fns[id as usize].key() else { return None };
            let pf = &u.prog.files[*file as usize];
            let blk = pf.ast.block(crate::ast::BlockId(*ce & !crate::tcx::ASYNC_FN_BODY));
            // A future with no await has no suspended body state. Its captured
            // arguments and output still have to match, as checked above.
            let last = pf.toks.iter().filter(|t| t.lo >= blk.lo && t.hi <= blk.hi && &pf.src[t.lo as usize..t.hi as usize] == b"await").map(|t| t.hi).max().unwrap_or(blk.lo);
            Some(toks_norm(pf, blk.lo, last, &[]))
        };
        match (shape(o), shape(n), prefix(o), prefix(n)) {
            (Some(a), Some(b), Some(pa), Some(pb)) if crate::lower::same_coro_state(&a, &b) && pa == pb && interface(o).is_some() && interface(o) == interface(n) => {
                rebind.push((o, n));
                out.lines.push(format!("suspended `{}` values resume in the new code (same state up to the last await)", u.fns[o as usize].name()));
            }
            _ => {
                out.lines.push(format!("kept: suspended `{}` values finish on their old code (its code before an await, saved state, captures or output changed)", u.fns[o as usize].name()));
                why.push((o, "its code before an await, saved state, captures or output changed"));
            }
        }
    }
    for o in polls {
        if !rebind.iter().any(|x| x.0 == o) && !kept_closures.iter().any(|x| x.0 == o) && !settled.contains(&o) {
            kept_closures.push((o, why.iter().find(|x| x.0 == o).map_or("the new text has no async body for it", |x| x.1)));
        }
    }
}

/// Builds again the code holding a copy of a version this patch rebinds.
pub(super) unsafe fn rebuild_rebound_hosts(up: *mut Unit, rebuild: &mut Rebuild, staged: &mut Staged, found: &mut Findings) {
    let Rebuild { slots, fresh, .. } = rebuild;
    let Staged { staged, pre, rebind, copies_before, rebuilt_hosts, aliases_before, evicted_exemplars, fronts, .. } = staged;
    let errs = &mut found.errs;
    // Compiling an old generic host can give an inline-only closure its
    // first slot. Once paired, that slot publishes only its forwarder.
    let forwarding: crate::fxhash::HashSet<_> = rebind.iter().map(|x| x.0).collect();
    pre.retain(|(id, _)| !forwarding.contains(id));
    let rebuilt: Vec<u32> = slots.iter().chain(fresh.iter()).copied().collect();
    let hosts = rebound_hosts(&mut *up, &rebind, &rebuilt);
    trace_count("rebound_hosts", hosts.len());
    if reload_trace() && !hosts.is_empty() {
        let n = |id: u32| format!("{}#{id}", (&*up).fns[id as usize].name());
        eprintln!("reload-trace: rebound hosts {:?} over {:?}", hosts.iter().map(|&h| n(h)).collect::<Vec<_>>(), rebind.iter().map(|&(o, w)| (n(o), n(w))).collect::<Vec<_>>());
    }
    let u = &mut *up;
    let mut targets: Vec<u32> = Vec::new();
    // (the hosts' bodies change too: no summary made since the batch began outlives them)
    u.ip_summaries.clear_all();
    for &id in &hosts {
        if let Some(p) = u.fns[id as usize].alias_of() { aliases_before.push((id, p)); }
        if u.shape_pool.evict_phys(id) { evicted_exemplars.push(id); }
        let unverified = !u.certify(id);
        if unverified { crate::jit::note_unverified(u, id); }
        let copies = u.take_copies(id);
        if !copies.is_empty() { copies_before.push((id, copies)); }
        let f = &mut u.fns[id as usize];
        f.set_unverified(unverified, Ordering::Relaxed);
        f.meta_mut().rir = None;
        f.meta_mut().build_err = None;
        f.meta_mut().spec = None;
        u.reload_errors.remove(&id);
        u.reload_specs.remove(&id);
        // (one with no code of its own, only ever inlined, is built from its text at its next
        // use; the code that inlined it is among the hosts)
        if (u.fns[id as usize].is_compiled() || fresh.contains(&id)) && !crate::sandbox::is_sandboxed_slot(u, id)
            && (!matches!(*u.fns[id as usize].key(), FnKey::Sandbox(_) | FnKey::Ctfe(_)) || u.fns[id as usize].is_compiled()) {
            targets.push(id);
        }
    }
    staged.retain(|(id, _)| !forwarding.contains(id) && !targets.contains(id));
    crate::zone_alloc::kept_with(|| u.built_digests.retain(|id, _| !forwarding.contains(id) && !targets.contains(id)));
    let (twins, host): (Vec<u32>, Vec<u32>) = targets.iter().copied().partition(|id| under_lock(&*up, *id));
    let threads = jit::patch_workers(&u.session);
    for (id, r) in jit::compile_batch_direct_o3(up, &host, threads, fronts) {
        match r {
            Ok(c) => staged.push((id, c)),
            Err(e) => errs.push(format!("{}: {}", (&*up).fns[id as usize].name(), e)),
        }
    }
    for id in twins {
        match compile_guarded(up, id) {
            Ok(c) => {
                jit::keep_built_digest(up, id);
                staged.push((id, c));
            }
            Err(e) => errs.push(format!("{}: {}", (&*up).fns[id as usize].name(), e)),
        }
    }
    for &id in &targets {
        if !slots.contains(&id) && !fresh.contains(&id) {
            slots.push(id);
        }
    }
    *rebuilt_hosts = hosts;
}

/// A layout that changes under the running code: an enum's variants (code built before can
/// meet a variant it does not know, a match falls through, and the discriminants it reads may
/// have moved) or a struct taking its new layout. A struct edit applied otherwise keeps its
/// layout (a rename: every field where it was), so code built before it stays valid for every
/// value and its frames run on. No program thread may be in code the patch rebuilds (built for the old layout) when it
/// installs. The threads stand still from here to the install (pause_for_patch), so none enters
/// that code before the patch is in; one in it, or a stack not read to its end, makes the edit a
/// restart: nothing installs, the running code goes on as it was, and the restart is offered.
/// (An enum patch installed first and held such a thread for good: its report paused the whole
/// app with nobody told, and a quit waited for the paused main forever, 11-08.)
/// This patch's own keeps are in the record its checks read (K1-K3, JP-L T3c I2), entered
/// with the generation it installs as; a refusal takes exactly these out again.
pub(super) unsafe fn pause_for_layout(up: *mut Unit, reached: &Reached, tables: &Tables, rebuild: &Rebuild, staged: &Staged, found: &mut Findings) -> LayoutPause {
    let u = &mut *up;
    let Reached { layout_pos, .. } = reached;
    let LayoutReach { fresh_structs, .. } = &reached.layout;
    let Tables { saved_adts, .. } = tables;
    let Rebuild { slots, .. } = rebuild;
    let Staged { rebind, retarget, kept_closures, aliases_before, .. } = staged;
    let Findings { errs, as_restart, .. } = found;
    // (all that the install gives code or a forwarder)
    let installed = staged.staged.iter().map(|x| x.0).chain(staged.pre.iter().map(|x| x.0)).chain(rebind.iter().chain(retarget).map(|x| x.0));
    if let Some(why) = reach::fixed_in_base(u, installed.chain(staged.rebuilt_hosts.iter().copied())) {
        errs.push(why);
        *as_restart = true;
    }
    let staged_gen = u.patch_gen + 1;
    let staged_keeps: Vec<u32> = {
        let entered: Vec<(u32, &'static str, (u32, u32))> = kept_closures.iter().filter(|x| !rebind.iter().any(|r| r.0 == x.0) && kept_retired(u, x.0)).filter_map(|&(o, why)| match *u.fns[o as usize].key() {
            FnKey::Closure(file, ce, _) => Some((o, why, (file, ce))),
            _ => None,
        }).collect();
        let mut fresh_keeps = Vec::new();
        crate::zone_alloc::kept_with(|| for (o, why, at) in entered {
            if !u.kept_old.contains_key(&o) {
                u.kept_old.insert(o, (staged_gen, why));
                fresh_keeps.push(o);
            }
            u.kept_at.insert(at);
        });
        fresh_keeps
    };
    let breaking: Vec<DefId> = saved_adts.iter().filter(|(d, old)| old.is_enum || fresh_structs.iter().any(|x| x.0 == *d)).map(|(d, _)| *d).collect();
    let mut pre_paused = false;
    // Keep the frame's reason for the report after hold_back has made its existing decision.
    let mut frame_restart = None;
    if !breaking.is_empty() && errs.is_empty() && !u.unentered {
        let pos = layout_pos.iter().find(|x| x.0 == breaking[0]).map_or("", |x| x.1.as_str());
        let enums = saved_adts.iter().any(|(d, old)| old.is_enum && breaking.contains(d));
        let (what, holds) = if enums { ("enum", "was built for its old variants") } else { ("struct", "may hold values of it in the old layout") };
        let names: Vec<String> = breaking.iter().map(|&d| def_name(&u.prog, d)).collect();
        // (a stored value of retired code: no frame shows it, so no pause is needed to see it)
        trace_sub("layout_check_setup");
        let stored = kept_stored(u);
        trace_sub("kept_stored");
        trace_count("kept_entries", u.kept_old.len());
        if stored.is_none() {
            pre_paused = crate::inspect::instrument::pause_for_patch();
        }
        // (the closures this patch rebinds or keeps are code it stops vouching for, as the slots
        // it rebuilds are: I2; and a rebuilt alias's frame is in its exemplar's code -- SPCS: the
        // exemplar's frames are counted with it, for the code tables name an alias only where a slab
        // has a copy of its own for it, and that copy goes with either of the two)
        let rebuilt: crate::fxhash::HashSet<u32> = slots.iter().copied().chain(rebind.iter().map(|x| x.0)).chain(kept_closures.iter().map(|x| x.0))
            .chain(aliases_before.iter().flat_map(|x| [x.0, x.1])).chain(slots.iter().filter_map(|s| u.aliased_by.get(s)).flatten().copied()).collect();
        let why = if let Some(stored) = stored {
            Some(format!("{pos}{what} `{}` changed its layout, and {stored}: what that text holds is not known -- restart the app", names.join("`, `")))
        } else { match crate::invalid::frame_in(u, &rebuilt) {
            Ok(None) => None,
            Ok(Some(running)) => Some(format!("{pos}{what} `{}` changed its layout, and {running}: its frame {holds} -- restart the app", names.join("`, `"))),
            Err(e) => Some(format!("{pos}{what} `{}` changed its layout, and the program's stacks could not be read to see that no frame runs code built for the old one ({e}) -- restart the app", names.join("`, `"))),
        } };
        trace_sub("frame_check");
        if let Some(why) = why {
            frame_restart = Some(why.clone());
            errs.push(why);
            *as_restart = true;
        }
    }
    LayoutPause { staged_keeps, breaking, pre_paused, frame_restart }
}
