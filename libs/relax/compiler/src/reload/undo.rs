//! Rolling an installed patch back, and the program tables a refused edit restores.

use super::*;

pub(super) fn publish_reload(u: &mut Unit, versions: &[(u32, u32)], full: bool, scope: Option<&[bool]>) {
    u.tcx.queries.register_files(u.prog.files.len());
    if full {
        u.tcx.publish_declarations(scope);
    } else {
        let mut files = Vec::new();
        for &(old, new) in versions { files.push(old); files.push(new); }
        // the edited files' owners: their bodies open again to new body-local definitions under
        // the same ids, so the old definitions' declaration cells go (a full edit's collection
        // drops them with their owners)
        let owners: Vec<DefId> = files.iter().flat_map(|&f| u.prog.defs_in_file(f).iter().map(|&d| DefId(d))).collect();
        u.tcx.clear_body_owner_declarations(&owners);
        u.tcx.publish_file_bodies(&files);
    }
}

/// Restored code can hold copies the replacement omitted. Merge the old hosts with any
/// recorded since staging so the next edit reaches every caller.
pub(super) fn restore_copies(u: &mut Unit, saved: Vec<(u32, Vec<u32>)>) {
    for (id, hosts) in saved {
        for host in hosts {
            jit::insert_inlined_into(u, id, host);
        }
    }
}

/// A refused or rolled-back edit's traits get their items back in their order (the vtables the
/// running code makes are laid out from it), and the impls are linked to them again.
pub(super) fn restore_traits(u: &mut Unit, saved: &[(usize, Vec<DefId>)], scope: Option<&[bool]>) {
    if saved.is_empty() {
        return;
    }
    for (ti, items) in saved {
        u.prog.traits[*ti] = items.clone();
    }
    relax_front::assoc::collect_in(&mut u.prog, scope);
}

/// A refused or rolled-back edit's removed impls go back into the impl tables (the edit took
/// them out: apply_locked's commit).
/// Fns declared again against the program as it is now: a type their unchanged signature names
/// moved, so the name means another type (decls_naming_removed); and back when the edit is
/// refused or rolled back. The collection's errors (none for the running text).
pub(super) fn redeclare(u: &mut Unit, fns: &[DefId], scope: Option<&[bool]>) -> Vec<String> {
    if fns.is_empty() {
        return Vec::new();
    }
    u.tcx.invalidate_check(fns);
    u.tcx.collect_added_in(&u.prog, fns, false, scope)
}

pub(super) fn recollect_impls(u: &mut Unit, removed: &[DefId], scope: Option<&[bool]>) {
    let impls: Vec<DefId> = removed.iter().copied().filter(|d| u.prog.def(*d).kind == DefKind::Impl).collect();
    if !impls.is_empty() {
        // (they were collected without errors before the edit)
        let _ = u.tcx.collect_added_in(&u.prog, &impls, false, scope);
    }
    // a trait impl's fn back in its impl is linked to the trait's item again (the edit linked the
    // impl's items without it: a fn replaced for a new signature left before its new one came)
    if removed.iter().any(|&d| u.prog.def(d).kind == DefKind::AssocFn && u.tcx.impl_trait(&u.prog, u.prog.def(d).parent).is_some() && !u.prog.trait_item_def_id.contains_key(&d)) {
        relax_front::assoc::collect_in(&mut u.prog, scope);
    }
}

/// A rollback that is a restart: the group superseded closures (retired them, or made their old
/// versions forwarders), and a later installed group gave a struct its new layout. That patch left
/// the superseded closures on code of the layout before (I3: no build takes a superseded closure
/// as input), which nothing can run while the group stays: rolling it back makes its parents' old
/// code make their values again. The group stays installed; its undo record comes back.
pub struct RollbackRestart {
    pub undo: Undo,
    pub why: String,
}

impl std::fmt::Debug for RollbackRestart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

/// The lowest closure slot patch group `g` superseded that is still so: kept on old code
/// (kept_old) or a forwarder `g` installed.
pub(super) fn superseded_by(u: &Unit, g: u32) -> Option<u32> {
    let kept = u.kept_old.iter().filter(|(_, e)| e.0 == g).map(|(&s, _)| s).min();
    kept.or_else(|| (0..u.fns.len() as u32).find(|&s| u.fns[s as usize].patch_gen() == g && u.forward_of(s).is_some()))
}

/// Rolls back an installed patch group (a panic or fault in its code, M7): the slots return
/// to their previous code, the files to their previous versions, the consts to their previous
/// values. Returns the rolled-back functions' names. The caller makes a unit call.
/// The group's code is invalidated (`why`: what rejected it): it never runs again (invalid.rs), its
/// O3 code and unverified-mode twins included; a thread still in it parks at its next instruction.
/// A group that superseded closures, under a later group's layout patch, is not rolled back: the
/// answer is a restart (RollbackRestart). Rolling back newest first never meets that.
pub unsafe fn rollback(up: *mut Unit, undo: Undo, why: &str) -> Result<Vec<String>, RollbackRestart> {
    crate::owner::call(crate::owner::Class::Program, || {
        let u = &mut *up;
        u.fold_linked_copies();
        if let Some(&later) = u.layout_groups.iter().find(|&&l| l > undo.group) {
            if let Some(s) = superseded_by(u, undo.group) {
                let why = format!(
                    "patch gen {} superseded {}, and patch gen {} gave a struct its new layout after it, leaving that closure on code of the layout before: rolling gen {} back would run that code again -- restart the app",
                    undo.group, slot_shown(u, s), later, undo.group
                );
                return Err(RollbackRestart { undo, why });
            }
        }
        u.flush_cache_records();
        jit::bump_patch_epoch();
        // (no callee summary made from the bodies rolled back stays)
        u.ip_summaries.clear_all();
        // SPCS: nor a parameter summary or an exemplar of their text; the slots the group made
        // that ran another instance's code go back to their stubs
        u.param_summaries.clear();
        u.shape_pool = Default::default();
        for &l in &undo.attached_aliases {
            u.detach_alias(l);
        }
        let ids = u.rollback_gen(undo.group);
        restore_copies(u, undo.copies_before);
        let group = undo.group;
        u.layout_groups.retain(|&l| l != group);
        // a closure this group kept on old code is its parent's again once the parent's code went
        // back (rollback_gen skips a slot a later group patched again: then the entry stays)
        if u.kept_old.values().any(|e| e.0 == group) {
            let back: crate::fxhash::HashSet<u32> = ids.iter().copied().collect();
            let fns = &u.fns;
            u.kept_old.retain(|&s, e| !(e.0 == group && matches!(*fns[s as usize].key(), FnKey::Closure(_, _, p) if back.contains(&p))));
            crate::zone_alloc::kept_with(|| u.kept_at = u.kept_old.keys().filter_map(|&s| match *fns[s as usize].key() { FnKey::Closure(f, e, _) => Some((f, e)), _ => None }).collect());
        }
        // code built after the patch that inlined its bodies is in its group (invalid::group_of);
        // RIR built meanwhile that took them in and has no code yet is dropped (built anew from
        // the restored source)
        for &id in &ids {
            for d in u.copies_of(id).into_owned() {
                if !u.fns[d as usize].is_compiled() {
                    u.fns[d as usize].meta_mut().rir = None;
                }
            }
        }
        crate::invalid::invalidate(u, |g| g.gen() == group, group, "invalidated code", None, &format!("patch gen {} rolled back: {}", group, why));
        let names = ids.iter().map(|id| u.fns[*id as usize].name().to_string()).collect();
        {
            let fw = jit::front_write();
            u.tcx.collect_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let impls: Vec<DefId> = undo.added.iter().copied().filter(|d| u.prog.def(*d).kind == DefKind::Impl).collect();
            u.prog.unbind_defs(&undo.added);
            if !impls.is_empty() { u.tcx.uncollect_impls(&impls); }
            u.prog.rebind_use(undo.uses);
            u.prog.rebind_defs(&undo.removed);
            for (k, &(o, n)) in undo.versions.iter().enumerate().rev() {
                u.prog.revert_version(o, n, &undo.pairs[k]);
            }
            recollect_impls(u, &undo.removed, undo.scope.as_deref());
            restore_traits(u, &undo.traits, undo.scope.as_deref());
            let _ = redeclare(u, &undo.redeclared, undo.scope.as_deref());
            for (d, had) in &undo.variants { u.prog.restore_variants(*d, had); }
            for (d, adt) in &undo.adts {
                if adt.is_enum { u.tcx.insert_ctor_sigs(*d, adt); }
                u.tcx.adts.insert(*d, adt.clone());
            }
            publish_reload(u, &undo.versions, undo.full_inputs, undo.scope.as_deref());
            u.publish_owner_verdicts();
            u.lay.clear();
            u.prog.reclaim_caches();
            drop(fw);
        }
        if undo.rekeyed { crate::cache::rekey_after_revert(up); }
        if undo.full_inputs {
            let (prog, scope) = (&u.prog, undo.scope.as_deref());
            u.consts.retain(|(d, _), _| !in_scope(prog, scope, *d));
            u.const_failed.retain(|(d, _)| !in_scope(prog, scope, *d));
        }
        for k in &undo.consts_hit {
            let ks: Vec<(DefId, Vec<TyId>)> = u.consts.keys().filter(|(d, _)| d == k).cloned().collect();
            for x in ks {
                u.consts.remove(&x);
            }
        }
        for ((d, args), v) in undo.consts { u.put_const(d, args, v); }
        u.const_failed.retain(|(d, _)| !undo.consts_hit.contains(d));
        u.const_failed.extend(undo.const_failed);
        // RIR built from the rolled-back text (inlining sources) is dropped
        for id in std::mem::take(&mut u.reload_specs) {
            u.fns[id as usize].meta_mut().spec = None;
        }
        for &(_, n) in &undo.versions {
            for f in u.fns.iter_mut() {
                if f.meta().rir.as_ref().map_or(false, |r| r.file == n) {
                    f.meta_mut().rir = None;
                }
            }
        }
        // SPCS: the aliases the group built their own code run their exemplars' again, where that
        // code may still run (a version a layout patch invalidated never runs again: the slot
        // builds from the restored text at its next call)
        let u = &mut *up;
        // A pre-existing cold slot may have joined an exemplar at any time since commit.
        for p in u.aliased_by.keys().copied().collect::<Vec<_>>() {
            u.detach_all_aliases_of(p);
        }
        for &(l, p) in &undo.detached_aliases {
            let (lf, pf) = (&u.fns[l as usize], &u.fns[p as usize]);
            if lf.alias_of().is_none() && !lf.is_compiled() && pf.is_compiled() && pf.alias_of().is_none() && pf.meta().build_err.is_none() && pf.code_len > 0 && u.forward_of(p).is_none() && pf.patch_gen() < undo.group && crate::stale::lookup(pf.code).is_none() {
                u.attach_alias(l, p);
            }
        }
        // (the versions before the patch's: the boot text again, for a first edit)
        settle_edited_crates(up);
        Ok(names)
    })
}
