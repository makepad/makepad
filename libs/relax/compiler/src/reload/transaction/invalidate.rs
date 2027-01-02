//! After the commit: the further slots the committed program says to rebuild, and the edit's
//! errors and restarts that only the new declarations show.

use super::*;

/// A struct that took its new layout (fresh_layout_struct): the code of every instance over the
/// types holding it (`Vec<P>::push`, other crates' generic code) or meeting one only at its
/// arguments (`S::Item`: Handlers), their glue and shims, and what inlined any of them, is
/// rebuilt; the fns that can handle its values were type-checked with the edit (fresh_held,
/// above) and are rebuilt with their closures.
pub(super) fn rebuild_fresh_users(u: &mut Unit, fresh_held: &[DefId], removed_all: &[DefId], body_defs: &[DefId], rebuild: &mut Rebuild) {
    let Rebuild { slots, fresh, facts, .. } = rebuild;
    if !fresh_held.is_empty() {
        let mut users: Vec<u32> = Handlers::new(u, fresh_held).slots(removed_all).into_iter().collect();
        users.sort_unstable();
        users.extend(u.slots_of_defs(body_defs.iter().copied()));
        if u.unentered {
            // The vtables made before the edit say the old size: their makers make new ones.
            let h = Handlers::new(u, fresh_held);
            let known = stored_vtables(u);
            let old = |a: &u64| known.get(a).map_or_else(|| stored_vtable_holds(&h, *a), |&(src, _)| h.reaches(src));
            let makers = u.vtable_makers.lock().unwrap_or_else(|e| e.into_inner());
            users.extend(makers.iter().filter(|(a, _)| old(a)).flat_map(|(_, slots)| slots.iter().copied()));
            drop(makers);
            u.vtables.clear();
        }
        // (the closures of a parent this patch rebuilds: only those its lowering makes now; the
        // others are superseded once it installs, I1)
        users.extend(u.closures_of_slots(users.clone()).into_iter().filter(|&c| lowered_now(u, c)));
        let mut seen: crate::fxhash::HashSet<u32> = Default::default();
        let mut work = users;
        while let Some(c) = work.pop() {
            if !seen.insert(c) {
                continue;
            }
            let f = &u.fns[c as usize];
            if !slots.contains(&c) && !fresh.contains(&c) {
                if f.is_compiled() {
                    slots.push(c);
                } else if f.meta().rir.is_some() {
                    fresh.push(c);
                }
            }
            // (what inlined it, and what was built on an answer read from its body: `hosts_of`)
            for x in hosts_of(u, c, facts).into_iter().chain(twins_of(u, c)) {
                if !in_flight_only(u, x, &removed_all) {
                    if reload_trace() && !seen.contains(&x) {
                        eprintln!("reload: `{}` inlined or stood on `{}`, rebuilt for a struct taking its new layout", u.fns[x as usize].name(), f.name());
                    }
                    work.push(x);
                }
            }
        }
    }
}

/// an added `impl Drop`: the type now needs dropping where code compiled before left it alone
/// -- the drop glue of every type holding it, the generic instances over it (`Vec<T>`'s
/// drop_in_place) and every fn naming the type or handling a value of it (Handlers) are rebuilt;
/// values made before the edit are dropped by the new glue. A removed one: the same code, which
/// no longer drops it (also where a caller inlined the glue). A marker impl (a trait impl with
/// no items, `Copy`): no code calls it, but it picks which specializing impl an instance takes
/// (std's `to_vec` for `T: Copy`), so the same code is rebuilt.
pub(super) fn rebuild_drop_impls(u: &mut Unit, added_impls: &[DefId], reached: &Reached, rebuild: &mut Rebuild) {
    let Reached { visible_crates, removed: RemovedImpls { removed_all, gone_impls, empty_gone, .. }, .. } = reached;
    let Rebuild { slots, fresh, flagged, facts, .. } = rebuild;
    let drop_trait = u.tcx.lang_items.get(LangItem::Drop);
    let mut dtypes: Vec<DefId> = Vec::new();
    for &imp in added_impls.iter().chain(gone_impls.iter()) {
        let trait_of = u.tcx.impl_trait(&u.prog, imp);
        let empty = if gone_impls.contains(&imp) { empty_gone.contains(&imp) } else { u.prog.impls[u.prog.def(imp).sub as usize].items.is_empty() };
        let marker = trait_of.is_some() && empty;
        if marker || (drop_trait.is_some() && trait_of == drop_trait) {
            if let Some(st) = u.tcx.impl_self(&u.prog, imp) {
                if let crate::types::TyKind::Adt(d, _, _) = u.tcx.tys.kind(st) {
                    dtypes.push(*d);
                }
            }
        }
    }
    if !dtypes.is_empty() {
        u.unwind_drop_cache.clear();
        let mut held = Vec::new();
        for d in dtypes {
            if !held.contains(&d) {
                for h in holding_adts(u, d) {
                    if !held.contains(&h) { held.push(h); }
                }
            }
        }
        let handling = Handlers::new(u, &held).slots(removed_all);
        let names: Vec<Vec<u8>> = held.iter().map(|d| def_name(&u.prog, *d).into_bytes()).collect();
        let nref: Vec<&[u8]> = names.iter().map(|n| n.as_slice()).collect();
        let mut work = Vec::new();
        // (not the code of a fn the edit replaced or removed: it keeps its slots, and its old
        // text need not check against the new impls -- a removed derive's marker impl)
        for (i, f) in u.fns.iter().enumerate() {
            if in_flight_only(u, i as u32, removed_all) {
                continue;
            }
            // Exact type dependencies also rebuild instances such as Vec<Edited> and
            // drop_in_place<Edited> defined in dependency crates. Only the conservative
            // source-name scan requires crate visibility.
            let hit = handling.contains(&(i as u32)) || matches!(f.key(), FnKey::Inst(d, _) if visible_crates[u.prog.def(*d).krate as usize] && matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) && !u.prog.file_paths[u.prog.def(*d).file as usize].contains("/rustlib/") && def_is_bound(&u.prog, *d) && item_mentions(&u.prog, *d, &nref));
            if hit {
                work.push(i as u32);
            }
        }
        let closures = u.closures_of_slots(work.iter().copied());
        work.extend(closures.into_iter().filter(|&c| lowered_now(u, c)));
        let mut marked: crate::fxhash::HashSet<u32> = flagged.iter().copied().collect();
        // A shim is no session file's own body (Unit::patchable). Rebuild their hosts below.
        flagged.extend(work.iter().copied().filter(|&c| !matches!(*u.fns[c as usize].key(), FnKey::Shim(_)) && marked.insert(c)));

        // A swept inline copy still has hosts, even if it has no code or RIR of its own.
        let mut seen: crate::fxhash::HashSet<u32> = Default::default();
        while let Some(c) = work.pop() {
            if !seen.insert(c) || in_flight_only(u, c, removed_all) { continue; }
            let f = &u.fns[c as usize];
            if !slots.contains(&c) && !fresh.contains(&c) {
                if f.is_compiled() {
                    slots.push(c);
                } else if f.meta().rir.is_some() {
                    fresh.push(c);
                }
            }
            work.extend(hosts_of(u, c, facts));
            work.extend(twins_of(u, c));
        }
    }
}

/// A removed impl another impl replaces (the same trait for the same type: its header was
/// edited): the generic code at the type that called the removed one is rebuilt, and calls
/// the new one. (Without a replacement it is dead code: the code that chose the type needs
/// the impl, and was checked with the edit.)
pub(super) fn rebuild_replaced_impls(u: &mut Unit, added_impls: &[DefId], removed: &RemovedImpls, rebuild: &mut Rebuild) {
    let RemovedImpls { gone_impls, impl_over, .. } = removed;
    let Rebuild { slots, fresh, .. } = rebuild;
    if !impl_over.is_empty() {
        let head = |u: &Unit, imp: &DefId| -> Option<(DefId, Vec<DefId>)> {
            let td = u.tcx.impl_trait(&u.prog, *imp)?;
            let mut a = Vec::new();
            ty_adts(u, u.tcx.impl_self(&u.prog, *imp)?, &mut a, 0);
            Some((td, a))
        };
        let replaced = gone_impls.iter().filter_map(|imp| head(u, imp)).any(|h| added_impls.iter().any(|a| head(u, a).as_ref() == Some(&h)));
        if replaced {
            for &c in impl_over.iter() {
                if slots.contains(&c) || fresh.contains(&c) {
                    continue;
                }
                if u.fns[c as usize].is_compiled() {
                    slots.push(c);
                } else if u.fns[c as usize].meta().rir.is_some() {
                    fresh.push(c);
                }
            }
            walk_hosts(u, impl_over.iter().copied().collect(), rebuild);
        }
    }
}

/// The commit's diagnostics that are the edit's, and the layout restarts found with them.
pub(super) fn edit_errors(u: &mut Unit, olds: &[u32], edit_paths: Vec<String>, tables: &Tables, found: &mut Findings) {
    let Tables { news, added_defs, .. } = tables;
    let add_errs = std::mem::take(&mut found.add_errs);
    let removed_errs = std::mem::take(&mut found.removed_errs);
    let layout_restart = std::mem::take(&mut found.layout_restart);
    // the added items' diagnostics: only those in the edited files are the edit's (collect_added
    // also flushes what background type checks of other crates queued meanwhile)
    let edited: std::collections::HashSet<String> = olds.iter().copied()
        .chain(added_defs.iter().map(|&d| u.prog.def(d).file))
        .map(|f| u.prog.file_paths[f as usize].clone()).chain(edit_paths).collect();
    let mut errs: Vec<String> = add_errs.into_iter().filter(|e| !(e.contains(".rs:")) || edited.iter().any(|p| e.starts_with(p.as_str()))).collect();
    errs.extend(removed_errs);
    // what a fresh build's crate-level checks refuse in the edit's new texts (two items of one
    // name in one module or block, E0428, and the rest of check.rs edit_crate_level_errors): a
    // patch refuses what a fresh build refuses, the running code going on (such an edit used to
    // apply, a lookup taking one of the two items for both)
    let new_files: Vec<u32> = news.iter().map(|&(_, n)| n).collect();
    errs.extend(crate::check::edit_crate_level_errors(&u.prog, &u.tcx, &new_files));
    // The edit's own errors, as a fresh build of its text reports them: they refuse it even
    // where a restart is also needed (a restart would only stop at them)
    let real: Vec<String> = errs.clone();
    let as_restart = !layout_restart.is_empty();
    errs.extend(layout_restart);
    found.errs = errs;
    found.real = real;
    found.as_restart = as_restart;
}

/// Applied by a restart: `Copy` removed and `Drop` added for one type, and an impl of `Drop` or of a
/// marker trait added for a type installed code without a name may handle (rebuild_drop_impls).
pub(super) fn refuse_copy_to_drop(u: &mut Unit, added_impls: &[DefId], gone_impls: &[DefId], found: &mut Findings) {
    let Findings { errs, as_restart, .. } = found;
    let drop_trait = u.tcx.lang_items.get(LangItem::Drop);
    let drops = |imp: &&DefId| u.tcx.impl_trait(&u.prog, **imp).is_some_and(|t|
        Some(t) == drop_trait || u.prog.impls[u.prog.def(**imp).sub as usize].items.is_empty());
    if let Some(why) = unnamed_users_of(u, added_impls.iter().filter(drops).filter_map(|&imp| impl_adt(u, imp)).collect()) {
        errs.push(why);
        *as_restart = true;
    }
    // `Copy` removed and `Drop` added for one type: code compiled for the copies it made copies
    // its values bit for bit, and the new glue would drop every copy
    if let (Some(copy), Some(drop_trait)) = (u.tcx.lang_items.get(LangItem::Copy), u.tcx.lang_items.get(LangItem::Drop)) {
        let of = |u: &Unit, imp: &DefId, t: DefId| -> Option<DefId> {
            if u.tcx.impl_trait(&u.prog, *imp) != Some(t) { return None; }
            match u.tcx.tys.kind(u.tcx.impl_self(&u.prog, *imp)?) { crate::types::TyKind::Adt(d, _, _) => Some(*d), _ => None }
        };
        for imp in gone_impls.iter() {
            if let Some(d) = of(u, imp, copy) {
                if added_impls.iter().any(|a| of(u, a, drop_trait) == Some(d)) {
                    errs.push(format!("`{}` stops being `Copy` and gets a `Drop` impl: code compiled before copies its values -- restart the app", u.prog.def_path(d)));
                    *as_restart = true;
                }
            }
        }
    }
}

/// An impl added again while trait objects still hold a removed impl's methods is applied by a
/// restart.
pub(super) fn refuse_readded_impls(u: &mut Unit, added_impls: &[DefId], removed_all: &[DefId], found: &mut Findings) {
    let Findings { errs, as_restart, .. } = found;
    // An impl added (or its header edited) for a type whose trait objects of that trait still
    // hold a removed impl's methods -- the impl was removed while such objects lived, in this edit
    // or an earlier one: a new coercion of the type takes the vtable this run built for it
    // (Unit::vtables) and would run the removed code. Applied by a restart.
    'readd: for &imp in added_impls.iter() {
        let Some(td) = u.tcx.impl_trait(&u.prog, imp) else { continue };
        let mut adts = Vec::new();
        if let Some(t) = u.tcx.impl_self(&u.prog, imp) { ty_adts(u, t, &mut adts, 0); }
        for ((src, dy), addr) in u.vtables.snapshot() {
            let crate::types::TyKind::Dyn(p, ..) = u.tcx.tys.kind(dy) else { continue };
            if *p != td && !u.tcx.trait_closure(&u.prog, *p).is_some_and(|v| v.contains(&td)) { continue; }
            let mut a = Vec::new();
            ty_adts(u, src, &mut a, 0);
            if !adts.is_empty() && !a.iter().any(|d| adts.contains(d)) { continue; }
            let mut thunks = Vec::new();
            crate::syms::data_thunks(u, addr, &mut thunks);
            if let Some(&s) = thunks.iter().find(|&&s| slot_instance(u, s).is_some_and(|(d, _)| removed_all.contains(&d) || !def_is_bound(&u.prog, d))) {
                let ty = |t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, t);
                errs.push(format!("`{}` gets an impl of `{}` again, and its trait objects (`{}` as `{}`) the running code made hold the removed impl's `{}` -- restart the app", ty(src), u.prog.def_path(td), ty(src), ty(dy), u.fns[s as usize].name()));
                *as_restart = true;
                break 'readd;
            }
        }
    }
}

/// Overrides added to or removed from trait impls that stay: (forwards from slot to slot, the
/// slots that take their own code back).
pub(super) fn retarget_overrides(u: &mut Unit, added_impls: &[DefId], removed_all: &[DefId], edited_traits: &[DefId], added_defs: &[DefId], gone_overrides: &[(DefId, DefId, DefId)], rebuild: &mut Rebuild, found: &mut Findings) -> (Vec<(u32, u32)>, Vec<u32>) {
    let Rebuild { slots, fresh, flagged, facts, .. } = rebuild;
    let Findings { errs, real, as_restart, types_unapplied, .. } = found;
    // A fn added to or removed from a trait impl that stays (an override of a provided method,
    // or one replaced for a new signature): the instances of the trait's method resolve anew, as
    // a fresh run of this text resolves them. A slot whose instance now resolves to another fn
    // runs that fn's code from the install on, through a forwarder (jit::install_forward): the
    // code that reaches it without naming it -- a trait object's vtable, a fn pointer, generic
    // and std code -- runs the new one. Inlining callers are rebuilt for reentry. A slot an
    // earlier edit forwarded whose instance is its own again (the override went) gets its own
    // code back.
    let mut retarget: Vec<(u32, u32)> = Vec::new();
    let mut homes: Vec<u32> = Vec::new();
    {
        let added_overrides: Vec<(DefId, DefId, DefId)> = added_defs.iter().filter_map(|&d| override_of(&u.prog, &u.tcx, d, &added_impls).map(|(imp, ti)| (d, imp, ti))).collect();
        let mut items: Vec<DefId> = added_overrides.iter().chain(gone_overrides.iter()).map(|x| x.2).collect();
        items.sort_unstable();
        items.dedup();
        let mut impls: Vec<DefId> = added_overrides.iter().chain(gone_overrides.iter()).map(|x| x.1).collect();
        // (and every impl of a trait whose methods changed: E0046 for a required one added)
        for &td in edited_traits.iter() {
            impls.extend(u.tcx.trait_impls_of(&u.prog, td).iter().copied().filter(|imp| !removed_all.contains(imp)));
        }
        impls.sort_unstable();
        impls.dedup();
        // a trait's fn added returning `impl Trait` or a future: its impls' are types of their own
        for &d in added_defs.iter() {
            let p = u.prog.def(d).parent;
            if p != crate::program::NO_DEF && edited_traits.contains(&p) && u.prog.associated_types_for_impl_traits.get(&d).is_some_and(|v| !v.is_empty()) {
                errs.push(format!("`{}` returns `impl Trait` or a future: adding it to a trait is not applied live yet -- restart the app", u.prog.def_path(d)));
                *as_restart = true;
                *types_unapplied = true;
            }
        }
        // the impls' items against their traits, as a fresh build checks them (E0046: a required
        // fn removed; E0053: an override's signature)
        for &imp in &impls {
            let e = u.tcx.check_impl_items_against_trait(&u.prog, imp);
            real.extend(e.iter().cloned());
            errs.extend(e);
        }
        for &ti in &items {
            if u.prog.associated_types_for_impl_traits.get(&ti).is_some_and(|v| !v.is_empty()) {
                errs.push(format!("`{}` returns `impl Trait` or a future: an override's is a type of its own, and the code compiled before holds the other one -- restart the app", u.prog.def_path(ti)));
                *as_restart = true;
                *types_unapplied = true;
            }
        }
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        // (`items` holds every added or gone override's: without one no slot resolves anew)
        for s in 0..if items.is_empty() { 0 } else { u.fns.len() as u32 } {
            let (ti, targs): (DefId, Vec<TyId>) = match u.fns[s as usize].key() {
                FnKey::Inst(d, args) if items.contains(d) => (*d, args.clone()),
                FnKey::Inst(d, args) => {
                    let Some(&(_, imp, ti)) = gone_overrides.iter().find(|x| x.0 == *d) else { continue };
                    // the impl's args, then the method's: the trait's args, then the method's
                    let ind = u.tcx.generic_indices_of(&u.prog, imp);
                    let k = ind.types_consts.len();
                    if args.len() < k {
                        continue;
                    }
                    let regions = u.tcx.tys.intern_region_args(&vec![crate::types::RegionId::ERASED; ind.lifetimes.len()]);
                    let full = u.tcx.complete_args(&u.prog, imp, &args[..k], regions);
                    let tr = u.tcx.impl_trait_ref(&u.prog, imp, &full);
                    use relax_types::consts::GenericArg;
                    let mut t: Vec<TyId> = u.tcx.tys.list(tr.args).iter().filter_map(|a| match *a {
                        GenericArg::Type(t) => Some(t),
                        GenericArg::Const(c) => Some(u.tcx.tys.intern(crate::types::TyKind::Const(c))),
                        GenericArg::Lifetime(_) => None,
                    }).collect();
                    t.extend_from_slice(&args[k..]);
                    (ti, t)
                }
                _ => continue,
            };
            let Ok(inst) = u.tcx.resolve_instance_raw(&u.prog, env, ti, &targs) else { continue };
            let crate::instance::InstanceKind::Item(nd) = inst.def else { continue };
            let key = FnKey::Inst(nd, inst.compact_args(&u.tcx));
            if key == *u.fns[s as usize].key() {
                if u.forward_of(s).is_some() {
                    homes.push(s);
                }
                continue;
            }
            let t = u.fn_id(key);
            if u.forward_of(s).map(|x| x.0) != Some(t) {
                retarget.push((s, t));
            }
        }
        for h in homes.clone() {
            if !slots.contains(&h) && !fresh.contains(&h) {
                slots.push(h);
            }
            // (its unverified-mode twin is built again with it: its own code too)
            if let Some(tw) = u.plain_twin_of(h).filter(|&tw| u.forward_of(tw).is_some()) {
                homes.push(tw);
            }
        }
        let mut twins: Vec<(u32, u32)> = Vec::new();
        for &(s, t) in &retarget {
            if crate::sandbox::twin_of(u, s).is_some() {
                errs.push(format!("`{}` has sandboxed code, which does not take a forwarder -- restart the app", u.fns[s as usize].name()));
                *as_restart = true;
            }
            // a constant-evaluation twin runs the target's twin
            if let Some(tw) = crate::ctfe_twin::twin_of(u, s) {
                twins.push((tw, crate::ctfe_twin::twin(u, t)));
            }
            // an unverified-mode twin runs the target's twin
            if let Some(tw) = u.plain_twin_of(s) {
                twins.push((tw, u.plain_twin(t)));
            }
        }
        // the callers that inlined a forwarded slot or were built on an answer read from its body
        // (`hosts_of`: the forwarder runs another body, of which the answer says nothing), and
        // theirs
        let mut work: Vec<u32> = retarget.iter().chain(&twins).map(|x| x.0).collect();
        let mut seen: std::collections::HashSet<u32> = work.iter().copied().collect();
        while let Some(s) = work.pop() {
            for c in hosts_of(u, s, facts).into_iter().chain(twins_of(u, s)) {
                if !seen.insert(c) || in_flight_only(u, c, &removed_all) {
                    continue;
                }
                if !slots.contains(&c) && !fresh.contains(&c) {
                    if u.fns[c as usize].is_compiled() {
                        slots.push(c);
                    } else if u.fns[c as usize].meta().rir.is_some() {
                        fresh.push(c);
                    }
                }
                work.push(c);
            }
        }
        for &(s, _) in &retarget {
            if !flagged.contains(&s) {
                flagged.push(s);
            }
        }
        retarget.extend(twins);
        trace_count("retargeted", retarget.len());
    }
    (retarget, homes)
}

/// The cache keys follow the text: what a new run of it would not link is rebuilt too. Whether
/// the keys moved.
pub(super) unsafe fn rekey_const_readers(up: *mut Unit, keys: &ConstKeys, rebuild: &mut Rebuild, found: &mut Findings) -> bool {
    let u = &mut *up;
    let ConstKeys { legacy_linked, const_before, .. } = keys;
    let Rebuild { slots, fresh, flagged, .. } = rebuild;
    let Findings { errs, as_restart, .. } = found;
    // The keys follow the text. What a new run of this text would not link is rebuilt with the
    // edit's slots, by the same walk as const_readers' readers before the commit.
    let rekeyed = !const_before.is_empty();
    if rekeyed {
        let found = crate::cache::rekey_after_const_edit(up, &const_before);
        trace_count("rekey_readers", found.readers.len());
        if *legacy_linked {
            for d in &found.blind {
                errs.push(format!("const `{}` changed outside the text the keys are made from (an included file): no key shows its readers in this run's code from the disk cache -- restart the app", def_name(&u.prog, *d)));
                *as_restart = true;
            }
        }
        let mut seen: std::collections::HashSet<u32> = slots.iter().chain(fresh.iter()).copied().collect();
        let mut marked: std::collections::HashSet<u32> = flagged.iter().copied().collect();
        let mut work: Vec<u32> = Vec::new();
        for s in found.readers {
            // an initializer that ran does not run again. Whether it read the edit was asked of its
            // text before the commit (static_of_changed_consts): a key also moves with its fn's names
            if matches!(u.fns[s as usize].key(), FnKey::Inst(d, _) if u.prog.def(*d).kind == DefKind::Static && u.statics.get(d).is_some_and(|&a| a != 0)) { continue; }
            if marked.insert(s) { flagged.push(s); }
            if seen.insert(s) {
                if u.fns[s as usize].is_compiled() { slots.push(s); } else { fresh.push(s); }
                work.push(s);
            }
        }
        walk_hosts(u, work, rebuild);
        let Rebuild { slots, fresh, .. } = rebuild;
        // an armed real-time root's code is not replaced under it (as before the commit)
        if let Some(line) = jit::realtime_frozen(u, &slots.iter().chain(fresh.iter()).copied().collect::<Vec<u32>>()) {
            errs.push(line);
        }
        trace_count("selected_slots_rekey", slots.len() + fresh.len());
    }
    rekeyed
}

/// SPCS (W2.2c): the aliases the edit takes apart, rebuilt with their own code. The parameter
/// summaries are made again from the committed text (an edited body may now name a parameter's
/// identity: `type_name::<T>()`, a trait call). An alias whose instance is not Relax std's and
/// whose shape key no longer equals its exemplar's (its body or a callee's changed what it reads
/// of its arguments), or a watched type's drop glue whose plan moved, builds its own code; and so
/// does every alias of an exemplar the patch rebuilds: the exemplar's code is replaced (a layout
/// patch retires it, invalid.rs invalidate_first), while the alias's type may not have changed at
/// all. (Std's summaries read std alone and never change; an alias of std code over a changed
/// type is rebuilt already, its key holding the type: rebuild_fresh_users, rebuild_drop_impls.)
/// The callers that inlined an alias took its own lowering in: they stay.
pub(super) unsafe fn expand_aliases(up: *mut Unit, rebuild: &mut Rebuild, retarget: &[(u32, u32)], reached: &Reached, pure_body: bool) {
    let u = &mut *up;
    let changed: crate::fxhash::HashSet<_> = reached.body_defs.iter().copied().collect();
    let immutable = |d: DefId| {
        let krate = u.prog.def(d).krate;
        krate == u.core_crate || !reached.visible_crates[krate as usize]
    };
    let mut retained = crate::fxhash::HashSet::default();
    {
        // Shape queries run on the owner or a front end. Capture the old verdicts under
        // the same exclusion: recomputing one pair may memoize another pair's summary.
        let _fw = jit::front_write();
        u.shape_pool.invalidate_types(pure_body);
        u.param_summaries.retain_exclusive(|&d, summary| {
            if immutable(d) { return true; }
            let keep = pure_body && summary.cacheable_alias && !changed.contains(&d);
            if keep { retained.insert(d); }
            keep
        });
    }
    let stable = |d: DefId| immutable(d) || retained.contains(&d);
    // An exemplar with no aliases yet can still lend its obsolete key to the next cold slot.
    let evict: Vec<_> = u.shape_pool.key_of_phys.keys().copied().filter(|&p| {
        match u.fns[p as usize].key() {
            FnKey::Inst(d, _) => !stable(*d),
            _ => true,
        }
    }).collect();
    let seen: crate::fxhash::HashSet<_> = rebuild.slots.iter().chain(&rebuild.fresh).copied()
        .chain(retarget.iter().map(|&(s, _)| s)).collect();
    let mut broken = Vec::new();
    if !pure_body { u.shape_pool.watched_plans.clear(); }
    for (&p, aliases) in &u.aliased_by {
        let replaced = seen.contains(&p);
        if !replaced && matches!(u.fns[p as usize].key(), FnKey::Inst(d, _) if stable(*d)) {
            continue;
        }
        for &l in aliases {
            // (every installed slot that the edit reaches has its name by now: pool_bind_affected)
            let named = |s: u32| !matches!(u.fns[s as usize].key(), FnKey::Glue(jit::GLUE_UNNAMED, _));
            let apart = || named(l) && named(p) && !still_shares(u, l, p);
            if !seen.contains(&l) && (replaced || apart()) {
                broken.push(l);
            }
        }
    }
    for p in evict { u.shape_pool.evict_phys(p); }
    broken.sort_unstable();
    trace_count("spcs_aliases_moved", broken.len());
    rebuild.slots.extend(broken);
}

/// Compare both current keys; a plan's nominal ID stays fixed on a body edit, while
/// two different plans may cease to share when their destructor starts observing its type.
fn still_shares(u: &Unit, l: u32, p: u32) -> bool {
    use crate::jit::{drop_plan_id, is_drop_plan_glue};
    use crate::lower::shape::{dtor_glue_key, plan_equiv, shape_key_of};
    let lk = u.fns[l as usize].key();
    let pk = u.fns[p as usize].key();
    let same_plan = |a, b| a == b || plan_equiv(u, a, 0) == plan_equiv(u, b, 0);
    let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match (lk, pk) {
        (FnKey::Inst(dl, al), FnKey::Inst(dp, ap)) => {
            shape_key_of(u, *dl, al).is_some_and(|k| Some(k) == shape_key_of(u, *dp, ap))
        }
        (FnKey::Glue(a, _), FnKey::Glue(b, _)) if is_drop_plan_glue(*a) && is_drop_plan_glue(*b) => {
            same_plan(drop_plan_id(*a), drop_plan_id(*b))
        }
        (FnKey::Glue(jit::GLUE_DROP, t), FnKey::Glue(g, pt)) => {
            if let Some(&plan) = u.shape_pool.watched_plans.get(&l) {
                return is_drop_plan_glue(*g) && same_plan(plan, drop_plan_id(*g));
            }
            match crate::lower::drop_plan::live_glue_key(u, *t) {
                Some(FnKey::Glue(a, _)) if is_drop_plan_glue(a) && is_drop_plan_glue(*g) => same_plan(drop_plan_id(a), drop_plan_id(*g)),
                Some(k) => k == *pk,
                None => *g == jit::GLUE_DROP && dtor_glue_key(u, *t).is_some_and(|k| Some(k) == dtor_glue_key(u, *pt)),
            }
        }
        _ => false,
    }));
    match asked {
        Ok(v) => v,
        Err(e) if e.is::<crate::preempt::OwnerBusy>() || e.is::<crate::preempt::PublishBail>() => std::panic::resume_unwind(e),
        Err(_) => false,
    }
}

/// Takes the superseded closures out of the build (JP-L T3c I3).
pub(super) fn skip_superseded(u: &mut Unit, removed_all: &[DefId], rebuild: &mut Rebuild) {
    let Rebuild { slots, fresh, inlining_callers, .. } = rebuild;
    // JP-L T3c I3: no build takes a superseded closure as input -- one an earlier patch retired or
    // rebound, or an old-key closure of a parent this patch rebuilds (superseded once this patch
    // installs, I1, whatever the pairing below decides for it). It keeps its code; whether that
    // code may still run is the K checks' question, not a rebuild from text the program no longer
    // has (a const's new type, a field gone: old text never checked against them). Nor does code
    // of a fn that is no longer the program's (in_flight_only, asked after the commit unbound it),
    // or its twin: a fn returning an opaque type is replaced when it is rebuilt (`moving`), and an
    // old closure of it that inlined a changed fn is reached as that fn's host. Lowered now, it
    // would read its frozen body's field indices in a struct's new layout.
    {
        let rebuilt: crate::fxhash::HashSet<u32> = slots.iter().chain(fresh.iter()).copied().collect();
        let base = |c: u32| match *u.fns[c as usize].key() { FnKey::Plain(b) | FnKey::Sandbox(b) | FnKey::Ctfe(b) => b, _ => c };
        let superseded = |c: u32| match *u.fns[base(c) as usize].key() {
            FnKey::Closure(_, _, p) => u.superseded(base(c)) || (rebuilt.contains(&p) && !lowered_now(u, base(c))),
            _ => false,
        } || in_flight_only(u, base(c), &removed_all);
        let before = slots.len() + fresh.len();
        slots.retain(|&c| !superseded(c));
        fresh.retain(|&c| !superseded(c));
        inlining_callers.retain(|&c| !superseded(c));
        trace_count("superseded_skipped", before - slots.len() - fresh.len());
    }
}
