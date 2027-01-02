//! What an edit reaches, found before the commit: the bodies to check and rebuild (by the
//! names it changes, the layouts it moves and the impls it removes), the consts to evaluate
//! again and the slots to build.

use super::*;

/// Why only a restart applies an edit that builds or redirects one of `slots`: it is in the Base
/// slab, whose code calls it without going through the slot.
pub(super) fn fixed_in_base(u: &Unit, slots: impl IntoIterator<Item = u32>) -> Option<String> {
    let id = slots.into_iter().find(|&id| jit::slab_load::in_base(u, id))?;
    Some(format!("`{}` runs from the shared Base slab, whose calls of it stay as they are -- restart the app", u.display_name(id)))
}

/// Everything `changes` reach in the running program. Files whose closures or futures must be
/// made anew join the edit (`edit.versions`); what only a restart applies joins `edit.restart`.
pub(super) unsafe fn analyze(up: *mut Unit, edit: &mut Edited, base: &IncludeBase, out: &mut Outcome) -> Reached {
    let u = &mut *up;
    let Edited { versions, changes, static_type_defs, restart, .. } = edit;
    let visible_crates = crates_seeing_edit(&u.prog, versions.iter().map(|(v, _)| v.old));
    if changes.iter().any(|c| matches!(c, Change::Layout(_))) || versions.iter().any(|(v, p)| {
        p.removed.iter().any(|&d| u.prog.def(d).kind == DefKind::Impl)
            || p.added.iter().any(|&(i, _)| matches!(v.pf.ast.items[i as usize].kind, crate::ast::ItemKind::Impl(_)))
    }) {
        if let Err(why) = u.bind_structural_inputs(&visible_crates) { restart.push(why); }
    }
    if let Some(why) = unnamed_handlers(u, changes, versions) { restart.push(why); }
    let replaced_raw = replaced_raw_writers(u, changes, versions);
    let mut body_defs: Vec<DefId> = changes.iter().filter_map(|c| if let Change::Body(d) = c { Some(*d) } else { None }).collect();
    let (mut set_names, use_names) = rebinding_names(u, changes, versions);
    // ... and the names of the items an edit adds that a mention reaches only in some places
    // (NameReach: a method added to an inherent impl after a `.` or a `::`, an item of a module in
    // a path). Common words (`push`, `new`, `walk`) otherwise reach most of an app's code.
    let mut placed_names: Vec<(Vec<u8>, NameReach)> = Vec::new();
    let layout_defs: Vec<DefId> = changes.iter().filter_map(|c| if let Change::Layout(d) = c { Some(*d) } else { None }).collect();
    // where each is in the edit's text: a restart its running frames ask for names it, so that
    // hold_back keeps it alone at its running text
    let layout_pos: Vec<(DefId, String)> = layout_defs.iter().map(|&d| (d, new_pos(u, &versions, d))).collect();
    let layout = layout_reach(u, changes, versions, &visible_crates, &layout_defs, &mut body_defs, &mut set_names);
    let (fresh_held, fresh_consts) = fresh_struct_users(u, &layout.fresh_structs, &visible_crates, &mut body_defs);
    added_and_removed_names(u, versions, &mut set_names, &mut placed_names, out);
    let edited_traits = edited_trait_names(u, versions, restart, &mut set_names);
    set_names.retain(|n| !n.is_empty());
    placed_names.retain(|(n, _)| !n.is_empty());
    let removed = removed_impl_callers(u, versions, &mut body_defs, restart);
    let mut reached = Reached { visible_crates, replaced_raw, body_defs, set_names, placed_names, use_names, layout_defs, layout_pos, layout, fresh_held, fresh_consts, edited_traits, removed, moving: Vec::new() };
    reach_to_fixpoint(u, versions, changes, static_type_defs, restart, &mut reached, base, out);
    reached
}

/// Why only a restart applies an edit that moves a layout, or removes an impl of `Drop` or of a
/// marker trait (rebuild_drop_impls): installed code that may handle the type has no name yet.
fn unnamed_handlers(u: &Unit, changes: &[Change], versions: &[(crate::program::FileVersion, Plan)]) -> Option<String> {
    let drop_trait = u.tcx.lang_items.get(LangItem::Drop);
    let drops = |d: &DefId| u.prog.def(*d).kind == DefKind::Impl && u.tcx.impl_trait(&u.prog, *d).is_some_and(|t|
        Some(t) == drop_trait || u.prog.impls[u.prog.def(*d).sub as usize].items.is_empty());
    let types: Vec<DefId> = changes.iter().filter_map(|c| if let Change::Layout(d) = c { Some(*d) } else { None })
        .chain(versions.iter().flat_map(|(_, p)| &p.removed).filter(|d| drops(d)).filter_map(|&d| impl_adt(u, d))).collect();
    unnamed_users_of(u, types)
}

/// The structs the code this edit replaces writes in place through raw pointers (M10): that
/// code may still be running after the commit (raw_builder).
fn replaced_raw_writers(u: &mut Unit, changes: &[Change], versions: &[(crate::program::FileVersion, Plan)]) -> Vec<(DefId, DefId, bool)> {
    let mut replaced_raw: Vec<(DefId, DefId, bool)> = Vec::new();
    let mut raw_gate: Option<RawGate> = None;
    for d in changes.iter().filter_map(|c| match *c { Change::Body(d) | Change::Const(d) | Change::StaticInit(d) => Some(d), _ => None })
        .chain(versions.iter().flat_map(|(_, p)| p.removed.iter().copied()))
    {
        let def = u.prog.def(d);
        if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::AssocConst | DefKind::Static) {
            continue;
        }
        let pf = &u.prog.files[def.file as usize];
        let it = pf.ast.item(def.item);
        let text = toks(pf, it.lo, it.hi, &[]);
        if raw_gate.get_or_insert_with(RawGate::new).can_write_raw(&u.prog, d, &text) {
            let (mut written, mut conv) = (Vec::new(), Vec::new());
            raw_written(u, d, &mut written, &mut conv);
            replaced_raw.extend(written.into_iter().map(|s| (s, d, false)).chain(conv.into_iter().map(|s| (s, d, true))));
        }
    }
    replaced_raw
}

/// The names the edit binds or unbinds by a changed macro, visibility or `use`: (every name,
/// those a `use` bound).
fn rebinding_names(u: &Unit, changes: &[Change], versions: &[(crate::program::FileVersion, Plan)]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    // items added or removed change what names resolve to (a new fn shadowing a glob import, a
    // new inherent method shadowing a trait method, a removed fn): every running fn whose text
    // names one of them is type-checked and rebuilt with the edit (conservative, by name)
    let mut set_names: Vec<Vec<u8>> = Vec::new();
    // a changed macro: the fns invoking it are rebuilt from their new expansions
    for c in changes.iter() {
        if let Change::Macro(n) = c {
            set_names.push(u.prog.syms.str(*n).as_bytes().to_vec());
        }
        // a module more visible than before: what its name resolves to can change (a glob
        // import that now reaches it)
        if let Change::Vis(d) = c {
            set_names.push(def_name(&u.prog, *d).into_bytes());
        }
    }
    // names a removed or edited `use` bound: every fn naming one is type-checked against what
    // the name means now (M13)
    let mut use_names: Vec<Vec<u8>> = Vec::new();
    for (v, plan) in versions.iter() {
        for &pos in &plan.removed_uses {
            for im in u.prog.imports.iter().filter(|im| im.file == v.old && im.pos == pos) {
                if let Some(b) = im.bind {
                    set_names.push(u.prog.syms.str(b).as_bytes().to_vec());
                    use_names.push(u.prog.syms.str(b).as_bytes().to_vec());
                }
            }
        }
    }
    (set_names, use_names)
}

/// a struct's field-list edit: every fn using a field that went, was renamed or changed its
/// type is type-checked and rebuilt with the edit (a rename applies in place; any other change
/// takes the new layout or restarts: layout_edit). An added one concerns only code that names
/// it (its text changed)
/// Adds the bodies using the fields that left their slots to `body_defs`; says which structs
/// take a new layout and where running values may be left.
fn layout_reach(u: &mut Unit, changes: &[Change], versions: &[(crate::program::FileVersion, Plan)], visible_crates: &[bool], layout_defs: &[DefId], body_defs: &mut Vec<DefId>, set_names: &mut Vec<Vec<u8>>) -> LayoutReach {
    // (scoreboard: fns naming a removed/renamed field, of which this many use it)
    let (mut field_named, mut field_deps) = (0usize, 0usize);
    let mut moved_fields: Vec<(DefId, Vec<u32>)> = Vec::new();
    // the structs that take their new layout (fresh_layout_struct), each with the ADTs holding it
    let mut fresh_structs: Vec<(DefId, Vec<DefId>)> = Vec::new();
    // the structs whose layout an edit changes while a running value may be left: where
    let mut held_values: Vec<(DefId, String)> = Vec::new();
    // what the running values (or the numbers and constants code read) cannot take: a restart
    // decided after the commit, where the edit's text is type-checked -- its errors refuse it
    let mut late_restart: Vec<String> = Vec::new();
    // the enums a type the code from the disk cache holds their values in could not be laid out
    // for (lay_out_stored_holders): why
    let mut unchecked_reach: Vec<(DefId, String)> = Vec::new();
    for &d in layout_defs.iter() {
        // an enum's matches see the new variants
        if u.prog.def(d).kind == DefKind::Enum {
            set_names.push(def_name(&u.prog, d).into_bytes());
            if let Some(line) = enum_numbers_read(u, d, &versions, &visible_crates) {
                late_restart.push(line);
            }
            // one no running value of is left may take rustc's layout of its new text where the
            // running layout cannot take the edit (enum_place): its users are type-checked and
            // rebuilt with the edit, as a struct's that takes its new layout
            if fresh_layout_enum(u, d, &versions) {
                // (what the code from the disk cache holds its values in, laid out while the
                // running text is the program's: enum_place checks a placement against it)
                let t = Instant::now();
                if let Err(why) = lay_out_stored_holders(u, d, &visible_crates) {
                    unchecked_reach.push((d, why));
                }
                if reload_trace() {
                    eprintln!("reload-trace: the stored code's holders of `{}` laid out in {:.1} ms", def_name(&u.prog, d), t.elapsed().as_secs_f64() * 1e3);
                }
                let s = holding_adts(u, d);
                if no_live_values(u, d, &s, &visible_crates).is_none() {
                    fresh_structs.push((d, s));
                }
            }
            continue;
        }
        // one whose fields move takes its new layout when no running value of it is left; with one
        // left, the edit restarts at the commit (layout_edit), naming where it may be
        if fresh_layout_struct(u, d, &versions) {
            let s = holding_adts(u, d);
            match no_live_values(u, d, &s, &visible_crates) {
                Some(line) => held_values.push((d, line)),
                None => fresh_structs.push((d, s)),
            }
        }
        let old_names: Vec<Vec<u8>> = u.tcx.adts.get(&d).map(|a| a.variants[0].fields.iter().map(|f| u.prog.syms.str(f.name).as_bytes().to_vec()).collect()).unwrap_or_default();
        // what the text shows; the commit compares the resolved types (layout_edit), and a field
        // that left its slot with no change here restarts there
        let (mut old_fields, mut new_fields) = (Vec::new(), Vec::new());
        for (v, plan) in versions.iter() {
            for &(i, j) in &plan.pairs {
                if u.prog.item_defs.get(&(v.old, i)) != Some(&d) {
                    continue;
                }
                let old_pf = &u.prog.files[v.old as usize];
                old_fields.extend(struct_fields(old_pf, &old_pf.ast.items[i as usize]));
                new_fields.extend(struct_fields(&v.pf, &v.pf.ast.items[j as usize]));
            }
        }
        let stays = |n: &[u8]| new_fields.iter().any(|(m, t)| *m == n && old_fields.iter().any(|(o, ot)| *o == n && ot == t));
        // a field that left its slot: the fns that use it (resolved field uses on this struct,
        // found by type-checking the fns whose text can reach it), not every fn naming a
        // same-named thing
        let gone: Vec<u32> = old_names.iter().enumerate().filter(|(_, n)| !stays(n)).map(|(k, _)| k as u32).collect();
        moved_fields.push((d, gone.clone()));
        if !gone.is_empty() {
            let fields: Vec<&[u8]> = gone.iter().map(|&k| old_names[k as usize].as_slice()).collect();
            let names = through_macros(&u.prog, &visible_crates, &fields);
            let names: Vec<&[u8]> = names.iter().map(|n| n.as_slice()).collect();
            let types = renames_of(&u.prog, vec![def_name(&u.prog, d).into_bytes()]);
            let types: Vec<&[u8]> = types.iter().map(|n| n.as_slice()).collect();
            let type_macros = through_macros(&u.prog, &visible_crates, &types);
            let type_macros: Vec<&[u8]> = type_macros.iter().map(|n| n.as_slice()).collect();
            if let Some(line) = const_code_using(u, d, &gone, &names, &visible_crates, &changes) {
                late_restart.push(line);
            }
            let mut seen: crate::fxhash::HashSet<DefId> = Default::default();
            let mut named = 0usize;
            for (i, f) in u.fns.iter().enumerate() {
            trace_count("slot_visits", 1);
                if let FnKey::Inst(fd, _) = f.key() {
                    if !visible_crates[u.prog.def(*fd).krate as usize] { continue; }
                    // (a fn an earlier edit replaced keeps its slots for code in flight; it is no
                    // longer the program's and is never checked against the new definitions)
                    // (code of a reader only ever inlined, as stored code holds it, has no build of its own)
                    if !(f.is_compiled() || f.meta().rir.is_some() || u.has_copies(i as u32)) || !seen.insert(*fd) || !matches!(u.prog.def(*fd).kind, DefKind::Fn | DefKind::AssocFn) || body_defs.contains(fd) || !def_is_bound(&u.prog, *fd) {
                        continue;
                    }
                    if !item_mentions(&u.prog, *fd, &names) && !may_update_struct(&u.prog, *fd, &types, &type_macros) {
                        continue;
                    }
                    named += 1;
                    // typeck resolves a field use (rustc: no field is reached through a generic);
                    // its body as typeck left it, never instantiated: a generic fn at its own
                    // parameters has no codegen answer (`<impl IntoIterator>::IntoIter`: NoSolution)
                    let body = u.tcx.typeck(&u.prog, *fd);
                    if body.field_uses.iter().any(|(ud, k)| *ud == d && gone.contains(k)) || body.struct_updates.contains(&d) {
                        body_defs.push(*fd);
                        field_deps += 1;
                    }
                }
            }
            field_named += named;
        }
    }
    LayoutReach { field_named, field_deps, moved_fields, fresh_structs, held_values, late_restart, unchecked_reach }
}

/// A struct taking its new layout: every fn whose code can handle its values (body_holds) is
/// type-checked and rebuilt with the edit (its text may not change: a fn building an outer
/// struct that holds it), and every constant that can hold them is evaluated again. The code
/// of other crates and generic instances over it are rebuilt after the commit (fresh_users).
/// Returns the types holding such a struct and the constants to evaluate again.
fn fresh_struct_users(u: &mut Unit, fresh_structs: &[(DefId, Vec<DefId>)], visible_crates: &[bool], body_defs: &mut Vec<DefId>) -> (Vec<DefId>, Vec<DefId>) {
    let fresh_held: Vec<DefId> = fresh_structs.iter().flat_map(|(_, s)| s.iter().copied()).collect();
    let mut fresh_consts: Vec<DefId> = Vec::new();
    if !fresh_structs.is_empty() {
        let mut consts: Vec<(DefId, &[TyId])> = Vec::new();
        let mut seen: crate::fxhash::HashSet<DefId> = Default::default();
        for (i, f) in u.fns.iter().enumerate() {
            let FnKey::Inst(fd, args) = f.key() else { continue };
            let fd = *fd;
            if !(f.is_compiled() || f.meta().rir.is_some() || u.has_copies(i as u32)) || !visible_crates[u.prog.def(fd).krate as usize] || !def_is_bound(&u.prog, fd) {
                continue;
            }
            match u.prog.def(fd).kind {
                DefKind::Fn | DefKind::AssocFn if seen.insert(fd) && !body_defs.contains(&fd) => {
                    if let Some(t) = body_holds(u, fd, &fresh_held) {
                        if reload_trace() {
                            eprintln!("reload: `{}` handles `{}`, which holds a struct taking its new layout: rebuilt", u.prog.def_path(fd), crate::typeck::type_name(&u.prog, &u.tcx, t));
                        }
                        body_defs.push(fd);
                    }
                }
                DefKind::Const | DefKind::AssocConst => consts.push((fd, args)),
                _ => {}
            }
        }
        // (a const whose value was computed from the layout -- `size_of::<S>()` -- is evaluated
        // again too, as one whose type holds it)
        let h = Handlers::new(u, &fresh_held);
        let held = |c: DefId, args: &[TyId]| u.tcx.const_ty(&u.prog, c).map_or(true, |t| h.reaches(u.tcx.tys.subst(t, args))) || value_reads_layout(u, c, args, &h).is_some();
        consts.extend(u.consts.keys().map(|(c, args)| (*c, args.as_slice())).filter(|(c, _)| visible_crates[u.prog.def(*c).krate as usize]));
        for (c, args) in consts {
            if !fresh_consts.contains(&c) && held(c, args) {
                fresh_consts.push(c);
            }
        }
    }
    (fresh_held, fresh_consts)
}

/// The names of the items the edit adds and removes.
fn added_and_removed_names(u: &Unit, versions: &[(crate::program::FileVersion, Plan)], set_names: &mut Vec<Vec<u8>>, placed_names: &mut Vec<(Vec<u8>, NameReach)>, out: &mut Outcome) {
    for (v, plan) in versions.iter() {
        let na = &v.pf.ast;
        for &(j, at) in &plan.added {
            // a fn added to a trait impl names nothing new: the code that reaches the trait's
            // method calls it through the instances that resolve to it (after the commit)
            if matches!(at, Err(imp) if u.tcx.impl_trait(&u.prog, imp).is_some()) {
                continue;
            }
            let it = &na.items[j as usize];
            let name = v.pf.src[it.name.lo as usize..it.name.hi as usize].to_vec();
            match at {
                // an item of a module is named in a path, never after a `.`
                Ok(_) => placed_names.push((name, NameReach::Path)),
                // one of an existing inherent impl: a method call or a path through its type
                Err(imp) if u.prog.def(imp).kind == DefKind::Impl => placed_names.push((name, NameReach::Member)),
                Err(_) => set_names.push(name),
            }
            // a trait impl's methods shadow nothing (the trait's own methods resolve as before
            // for every other type); an inherent impl's may hide a trait method of its type
            if matches!(&it.kind, crate::ast::ItemKind::Impl(r) if na.row(*r).trait_.is_some()) {
                continue;
            }
            // ... unless its type is one this edit adds: no running code has a value of it, and
            // what names the type names one of the edit's names
            if matches!(&it.kind, crate::ast::ItemKind::Impl(r) if impl_of_added_type(&v.pf, *r, at, &plan.added)) {
                continue;
            }
            for c in child_items(na, &it.kind) {
                let ci = na.item(c);
                let name = v.pf.src[ci.name.lo as usize..ci.name.hi as usize].to_vec();
                match &it.kind {
                    crate::ast::ItemKind::Impl(_) => placed_names.push((name, NameReach::Member)),
                    crate::ast::ItemKind::Mod(_) | crate::ast::ItemKind::ForeignMod(_) => placed_names.push((name, NameReach::Path)),
                    // (a trait's methods: anywhere)
                    _ => set_names.push(name),
                }
            }
        }
        for &d in &plan.removed {
            // (a fn removed from a trait impl that stays: the same)
            if override_of(&u.prog, &u.tcx, d, &plan.removed).is_some() {
                continue;
            }
            set_names.push(def_name(&u.prog, d).into_bytes());
            let items: &[DefId] = match u.prog.def(d).kind {
                DefKind::Impl => &u.prog.impls[u.prog.def(d).sub as usize].items,
                // a method call names the method, not its trait
                DefKind::Trait => u.prog.traits.get(u.prog.def(d).sub as usize).map_or(&[], |v| v.as_slice()),
                _ => &[],
            };
            for &x in items {
                set_names.push(def_name(&u.prog, x).into_bytes());
            }
        }
        out.changed += plan.added.len() + plan.removed.len();
    }
}

/// The traits whose methods change, the restarts their running vtables ask for, and the method
/// names whose vtable entries move.
fn edited_trait_names(u: &mut Unit, versions: &[(crate::program::FileVersion, Plan)], restart: &mut Vec<String>, set_names: &mut Vec<Vec<u8>>) -> Vec<DefId> {
    // A trait whose methods change (one added, removed, or replaced for a new signature or a
    // default body gained or lost): its vtable is its methods in their order
    // (own_existential_vtable_entries). A trait object the running code made holds the old one,
    // which the new code would index by the new order: that edit restarts. Otherwise every
    // vtable of it is made anew, and the code calling through one is rebuilt with the new order:
    // every fn naming a method whose entry can move -- all of its trait's when one goes (those
    // after it move up), and those of the traits it is a supertrait of (their entries follow its
    // own). An added method goes after the others, which keep their entries.
    let edited_traits: Vec<DefId> = {
        let mut t: Vec<DefId> = Vec::new();
        for (_, plan) in versions.iter() {
            t.extend(plan.added.iter().filter_map(|&(_, at)| at.err()).filter(|&td| u.prog.def(td).kind == DefKind::Trait));
            t.extend(plan.removed.iter().map(|&d| u.prog.def(d).parent).filter(|&td| td != crate::program::NO_DEF && u.prog.def(td).kind == DefKind::Trait && !plan.removed.contains(&td)));
        }
        t.sort_unstable();
        t.dedup();
        t
    };
    for &td in &edited_traits {
        let gone: Vec<DefId> = versions.iter().flat_map(|(_, p)| p.removed.iter().copied().filter(|&d| u.prog.def(d).parent == td)).collect();
        let methods_go = !gone.is_empty();
        if let Some(&d) = gone.iter().find(|&&d| u.prog.associated_types_for_impl_traits.get(&d).is_some_and(|v| !v.is_empty())) {
            restart.push(format!("`{}` returns `impl Trait` or a future: removing or replacing it in a trait is not applied live yet -- restart the app", u.prog.def_path(d)));
        }
        let subs: Vec<DefId> = u.tcx.traits.closures().filter(|(k, v)| *k != td && v.contains(&td)).map(|(k, _)| k).collect();
        let lowered = stored_vtables(u);
        let mut held = false;
        for &(src, dy) in lowered.values() {
            if let crate::types::TyKind::Dyn(p, ..) = u.tcx.tys.kind(dy) {
                if *p == td || u.tcx.trait_closure(&u.prog, *p).is_some_and(|v| v.contains(&td)) {
                    restart.push(format!("trait `{}` changes its methods, and trait objects of it (`{}` as `{}`) the running code made hold its old method table -- restart the app", u.prog.def_path(td), crate::syms::stable_ty(u, src), crate::syms::stable_ty(u, dy)));
                    held = true;
                    break;
                }
            }
        }
        // the vtables of code linked from the disk cache or placed from the startup image are
        // not in Unit::vtables: their names say whose they are (a warm run patched the edit, and
        // a reader built after it called the new method table's entries on the old one)
        if !held {
            let heads: Vec<String> = std::iter::once(td).chain(subs.iter().copied()).map(|t| format!("dyn {}", u.prog.def_path(t))).collect();
            for (a, n) in u.syms.vtable_objs() {
                if lowered.contains_key(&a) { continue; }
                let Some((_, dy)) = vtable_name_types(&n) else { continue };
                if heads.iter().any(|h| dy.strip_prefix(h.as_str()).is_some_and(|r| r.is_empty() || r.starts_with(['<', ' ']))) {
                    restart.push(format!("trait `{}` changes its methods, and trait objects of it (`{}`) the running code made hold its old method table -- restart the app", u.prog.def_path(td), vtable_types(&n)));
                    break;
                }
            }
        }
        let mut moved: Vec<DefId> = subs.clone();
        if methods_go {
            moved.push(td);
        }
        for t in moved {
            for &m in u.prog.traits.get(u.prog.def(t).sub as usize).map_or(&[][..], |v| v.as_slice()) {
                if u.prog.def(m).kind == DefKind::AssocFn {
                    set_names.push(def_name(&u.prog, m).into_bytes());
                }
            }
        }
    }
    edited_traits
}

/// The impls the edit removes, and the running code that calls them (added to `body_defs`, or
/// to `impl_over` for generic code at the impl's type).
fn removed_impl_callers(u: &mut Unit, versions: &[(crate::program::FileVersion, Plan)], body_defs: &mut Vec<DefId>, restart: &mut Vec<String>) -> RemovedImpls {
    // The fns the edit's names reach are type-checked and rebuilt. What a rebuilt fn's body makes
    // must then be new too (rustc builds it from the new types; here the running values of the
    // old ones live on):
    // - its closures and coroutines (async blocks): their identity is their file version, and
    //   their code is where the names are used. A rebuilt fn of a file the edit does not touch
    //   gets a new version of that file (the same text), so its closures and async blocks are new
    //   types with their own slots, layouts and vtables, built from the new body; values the old
    //   code made keep their own code (closures of the same shape take the new one, below).
    // - the type it returns, when that is opaque (an async fn's coroutine: its state holds the
    //   futures it awaits): the fn is replaced like one whose signature changed, and its callers
    //   are rebuilt against the new one, to a fixpoint.
    // (Previously the closures of such a fn kept their compiled code: an async block that awaited
    // an edited async fn went on calling the replaced fn, and the patch reported success.)
    let std_crates: Vec<u32> = (0..u.prog.crates.len() as u32).filter(|&c| matches!(u.prog.syms.str(u.prog.crates[c as usize].name), "core" | "alloc" | "std" | "proc_macro")).collect();
    // A removed impl: its fns' slots stay for the code in flight, and the code that calls them
    // is checked and rebuilt with the edit. That is the fns naming its items (by name, above)
    // and every caller the running code has: operators, `{:?}`, other types' derives and generic
    // code reach a trait impl without naming it (rustc: the obligations a body proved). The
    // callers are the slots whose code calls one of its fns, takes its address or inlined it.
    // One that is generic code at the impl's type (`<Vec<T> as Clone>::clone` at `T = X`,
    // `fmt::Argument::new_debug::<X>`) is followed to its own callers, up to the code that chose
    // the type: that code is checked (it errs if it still needs the impl; otherwise its new code
    // does not reach it), and the generic code is rebuilt only when another impl takes the
    // removed one's place (at the commit). A trait object holding one of its fns was made by
    // code no call shows: that edit restarts, unless the impl's type goes too (then every value
    // of it is made by code naming it).
    let removed_all: Vec<DefId> = versions.iter().flat_map(|(_, p)| p.removed.iter().copied()).collect();
    let gone_impls: Vec<DefId> = removed_all.iter().copied().filter(|d| u.prog.def(*d).kind == DefKind::Impl).collect();
    // the removed impls with no items (the commit takes a removed impl's items out of its list)
    let empty_gone: Vec<DefId> = gone_impls.iter().copied().filter(|&imp| u.prog.impls[u.prog.def(imp).sub as usize].items.is_empty()).collect();
    let mut impl_over: Vec<u32> = Vec::new();
    if !gone_impls.is_empty() {
        let slots_of_impls = |u: &Unit, impls: &[DefId]| -> std::collections::HashSet<u32> {
            let fns = impls.iter().flat_map(|&imp| u.prog.impls[u.prog.def(imp).sub as usize].items.iter().copied()).filter(|d| u.prog.def(*d).kind == DefKind::AssocFn);
            let mut set: std::collections::HashSet<u32> = u.slots_of_defs(fns).into_iter().collect();
            let mut parents: Vec<u32> = set.iter().copied().collect();
            while !parents.is_empty() {
                parents = u.closures_of_slots(parents).into_iter().filter(|c| set.insert(*c)).collect();
            }
            set
        };
        let self_adts = |u: &Unit, imp: DefId| -> Vec<DefId> {
            let mut a = Vec::new();
            if let Some(t) = u.tcx.impl_self(&u.prog, imp) { ty_adts(u, t, &mut a, 0); }
            a
        };
        let mut adts: Vec<DefId> = Vec::new();
        let mut blanket = false;
        for &imp in &gone_impls {
            let a = self_adts(u, imp);
            blanket |= a.is_empty();
            adts.extend(a);
        }
        let kept: Vec<DefId> = gone_impls.iter().copied().filter(|&imp| { let a = self_adts(u, imp); a.is_empty() || !a.iter().all(|d| removed_all.contains(d)) }).collect();
        // the trait objects the running code made (every vtable: lowered, linked from the disk
        // cache, placed from the startup image) and the methods each one calls (its drop glue is
        // no method: a coercion to `dyn` needs no `Drop` impl)
        let vts: Vec<(u64, String, Vec<u32>)> = if kept.is_empty() { Vec::new() } else {
            u.syms.vtable_objs().into_iter().filter_map(|(a, n)| {
                let mut t = Vec::new();
                crate::syms::data_thunks(u, a, &mut t);
                t.retain(|&s| !matches!(*u.fns[s as usize].key(), FnKey::Glue(..)));
                (!t.is_empty()).then_some((a, n, t))
            }).collect()
        };
        let mut vts_seen = vec![false; vts.len()];
        let gone = slots_of_impls(u, &gone_impls);
        let mut seen = gone.clone();
        let mut frontier = gone;
        let facts = if frontier.is_empty() { Default::default() } else { fact_readers(u) };
        while !frontier.is_empty() && restart.is_empty() {
            let mut users: Vec<u32> = Vec::new();
            for &s in &frontier {
                users.extend(hosts_of(u, s, &facts));
                users.extend(twins_of(u, s));
            }
            // A trait object holding the frontier's code was made by code no call shows (a
            // coercion to `dyn`, at the type): that code is checked as a caller is
            // (Unit::vtable_makers), and with it the code making the trait objects whose
            // supertrait vtable it is. The objects themselves keep their vtable and its code. One
            // whose maker this run does not know (code placed from the startup image, a constant's
            // value) asks for a restart.
            let hit: Vec<usize> = (0..vts.len()).filter(|&i| !vts_seen[i] && vts[i].2.iter().any(|s| frontier.contains(s))).collect();
            if !hit.is_empty() {
                let makers = u.vtable_makers.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let mut covered: std::collections::HashSet<u64> = std::collections::HashSet::new();
                for &i in &hit {
                    vts_seen[i] = true;
                    if let Some(m) = makers.get(&vts[i].0) {
                        users.extend(m.iter().copied());
                        let mut todo = vec![vts[i].0];
                        while let Some(a) = todo.pop() {
                            for c in crate::syms::data_children(u, a) {
                                if covered.insert(c) {
                                    todo.push(c);
                                }
                            }
                        }
                    }
                }
                if let Some(&i) = hit.iter().find(|&&i| !makers.contains_key(&vts[i].0) && !covered.contains(&vts[i].0)) {
                    let s = vts[i].2.iter().copied().find(|s| frontier.contains(s)).unwrap_or(vts[i].2[0]);
                    restart.push(format!("`{}` of a removed impl is in trait objects (`{}`) the running code made, and which code makes them is not known -- removing it is applied by a restart", u.fns[s as usize].name(), vtable_types(&vts[i].1)));
                    break;
                }
            }
            for (i, f) in u.fns.iter().enumerate() {
                trace_count("slot_visits", 1);
                if f.rir_refs().iter().chain(f.meta().calls.iter()).any(|c| frontier.contains(c)) {
                    users.push(i as u32);
                }
            }
            let mut next = std::collections::HashSet::new();
            for c in users {
                if !seen.insert(c) {
                    continue;
                }
                // the instance this code belongs to (a closure's: its fn's)
                match slot_instance(u, c) {
                    // a removed fn's or an earlier version's: code in flight
                    Some((d, _)) if removed_all.contains(&d) || !def_is_bound(&u.prog, d) => {}
                    Some((d, args)) if !std_crates.contains(&u.prog.def(d).krate) && !(blanket && !args.is_empty()) && !args.iter().any(|a| ty_mentions(u, *a, &adts, 0)) => {
                        if !matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn) {
                            restart.push(format!("`{}` was evaluated with a removed impl's `{}` -- restart the app", u.prog.def_path(d), u.fns[c as usize].name()));
                        } else if !body_defs.contains(&d) {
                            body_defs.push(d);
                        }
                    }
                    _ => {
                        impl_over.push(c);
                        next.insert(c);
                    }
                }
            }
            frontier = next;
        }
        trace_count("impl_callers", impl_over.len());
    }
    RemovedImpls { std_crates, removed_all, gone_impls, empty_gone, impl_over }
}

/// Rebuilds, to a fixpoint, every fn the edit's names reach; a rebuilt fn with closures or an
/// opaque return type takes a new version of its file.
fn reach_to_fixpoint(u: &mut Unit, versions: &mut Vec<(crate::program::FileVersion, Plan)>, changes: &mut Vec<Change>, static_type_defs: &mut Vec<DefId>, restart: &mut Vec<String>, reached: &mut Reached, base: &IncludeBase, out: &mut Outcome) {
    let Reached { visible_crates, body_defs, set_names, placed_names, removed: RemovedImpls { std_crates, .. }, moving, .. } = reached;
    let mut scanned = 0usize;
    let mut placed_scanned = false;
    if reload_trace() && (!set_names.is_empty() || !placed_names.is_empty()) {
        let s = |n: &[u8]| String::from_utf8_lossy(n).into_owned();
        eprintln!("reload-trace: edit names {:?} {:?}", set_names.iter().map(|n| s(n)).collect::<Vec<_>>(), placed_names.iter().map(|(n, r)| (s(n), *r)).collect::<Vec<_>>());
    }
    loop {
        if set_names.len() > scanned || !placed_scanned {
            let names: Vec<(&[u8], NameReach)> = set_names[scanned..].iter().map(|n| (n.as_slice(), NameReach::Any))
                .chain(placed_names.iter().filter(|_| !placed_scanned).map(|(n, r)| (n.as_slice(), *r))).collect();
            scanned = set_names.len();
            placed_scanned = true;
            let mut seen: std::collections::HashSet<DefId> = std::collections::HashSet::new();
            if !names.is_empty() {
                for d in u.ident_copy_defs() {
                    let def = u.prog.def(d);
                    if visible_crates[def.krate as usize] && !std_crates.contains(&def.krate)
                        && matches!(def.kind, DefKind::Fn | DefKind::AssocFn) && seen.insert(d)
                        && !body_defs.contains(&d) && def_is_bound(&u.prog, d) && item_or_impl_mentions(&u.prog, d, &names) {
                        body_defs.push(d);
                    }
                }
            }
            // (no name, as in an edit of bodies alone: no item mentions one)
            for f in u.fns.iter().take(if names.is_empty() { 0 } else { usize::MAX }) {
                trace_count("slot_visits", 1);
                if let FnKey::Inst(d, _) = f.key() {
                    if !visible_crates[u.prog.def(*d).krate as usize] { continue; }
                    // (a fn returning an opaque type with a slot: compiled code built for the type
                    // it returns calls it, or will)
                    if (f.is_compiled() || f.meta().rir.is_some() || defines_opaque(&u.prog, *d)) && !std_crates.contains(&u.prog.def(*d).krate) && matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) && seen.insert(*d) {
                        if !body_defs.contains(d) && def_is_bound(&u.prog, *d) && item_or_impl_mentions(&u.prog, *d, &names) {
                            body_defs.push(*d);
                        }
                    }
                }
            }
        }
        // Removed functions keep their old slots for code in flight. In particular, generated
        // child styles name their own entry: the dependency scan above must not schedule that
        // deleted body against the new namespace (or its retired lazy parse) when a child goes.
        // (a removed trait's provided methods go with it, and so do the items an edit drops from
        // a fn body it changes -- an inner struct's impl --, which no pair carries into the new
        // version: def_is_bound once it is committed)
        body_defs.retain(|d| {
            let def = u.prog.def(*d);
            !versions.iter().any(|(v, plan)| plan.removed.contains(d) || plan.removed.contains(&def.parent) || (def.file == v.old && !plan.pairs.iter().any(|&(old, _)| old == def.item.0)))
        });
        let versioned: Vec<u32> = versions.iter().map(|(v, _)| v.old).collect();
        let mut touch: Vec<u32> = Vec::new();
        let mut moves: Vec<DefId> = Vec::new();
        for &d in body_defs.iter() {
            let file = u.prog.def(d).file;
            if defines_opaque(&u.prog, d) {
                if moving.contains(&d) { continue; }
                moves.push(d);
            } else if versioned.contains(&file) || u.closures_of_slots(u.slots_of_defs([d])).is_empty() {
                continue;
            }
            if !versioned.contains(&file) && !touch.contains(&file) {
                if !own_source_file(&u.prog, file) {
                    restart.push(format!("`{}` is rebuilt with this edit, and its closures or async blocks (or the future it returns) need new code, but its file `{}` cannot take a new version live -- restart the app", u.prog.def_path(d), u.prog.file_paths[file as usize]));
                    continue;
                }
                touch.push(file);
            }
        }
        if !restart.is_empty() || (touch.is_empty() && moves.is_empty()) {
            break;
        }
        moving.extend_from_slice(&moves);
        trace_count("reversioned_files", touch.len());
        trace_count("moved_dependents", moves.len());
        for &file in &touch {
            let path = u.prog.file_paths[file as usize].clone();
            let src = { let pf = &u.prog.files[file as usize]; pf.src[..pf.src_len as usize].to_vec() };
            match u.prog.parse_version(file, &path, src) {
                Ok(v) => match classify_moving(&u.prog, file, &v.pf, &path, base, &moving) {
                    // (its text is the running one's: no change of its own but an include that moved)
                    Ok(mut plan) => {
                        plan.take_live_changes(&u.prog, changes, static_type_defs);
                        for &d in &plan.removed { set_names.push(def_name(&u.prog, d).into_bytes()); }
                        out.changed += plan.removed.len();
                        versions.push((v, plan));
                    }
                    Err(w) => restart.extend(w),
                },
                Err(e) => restart.push(format!("{}: a new version of this file (its closures and async blocks are rebuilt with the edit) did not parse: {} -- restart the app", path, e)),
            }
        }
        // the versions that already were in the transaction, with fns now moving
        for (v, plan) in versions.iter_mut() {
            if touch.contains(&v.old) || !moves.iter().any(|&d| u.prog.def(d).file == v.old) { continue; }
            match classify_moving(&u.prog, v.old, &v.pf, &v.path, base, &moving) {
                Ok(mut p) => {
                    // (its changes were taken already; a moving fn's text is unchanged: it had none)
                    p.changes.clear();
                    for &d in p.removed.iter().filter(|d| !plan.removed.contains(d)) {
                        set_names.push(def_name(&u.prog, d).into_bytes());
                        out.changed += 1;
                    }
                    *plan = p;
                }
                Err(w) => restart.extend(w),
            }
        }
        if !restart.is_empty() {
            break;
        }
    }
}

/// The coroutines slot `s` is code of, innermost first: the slots of the bodies making them.
fn coroutine_makers(u: &Unit, mut s: u32) -> Vec<u32> {
    let mut makers = Vec::new();
    loop {
        match *u.fns[s as usize].key() {
            FnKey::Plain(b) => s = b,
            FnKey::Closure(file, ce, parent) if u.tcx.coroutines.contains(&(file, ce)) => {
                makers.push(parent);
                s = parent;
            }
            _ => return makers,
        }
    }
}

/// The consts whose value depends on a changed one (with the fresh layouts' consts). `None`: one
/// of them is used in a type, `out` holds the restart.
pub(super) fn dependent_consts(u: &mut Unit, const_defs: &[DefId], fresh_consts: Vec<DefId>, visible_crates: &[bool], late_restart: &[String], t0: Instant, out: &mut Outcome) -> Option<Vec<DefId>> {
    // consts whose value depends on a changed one: the readers' slots (consts compiled as
    // initializers), what each value was computed from and, conservatively, every evaluated const
    // whose initializer names one
    let mut consts_hit: Vec<DefId> = const_defs.to_vec();
    for c in fresh_consts {
        if !consts_hit.contains(&c) {
            consts_hit.push(c);
        }
    }
    if !consts_hit.is_empty() { jit::settle_warm_values(u); }
    // a value from the disk cache with no list of what it was computed from: what its text reaches
    let unknown = u.const_readers.lock().unwrap_or_else(|e| e.into_inner()).unknown_values();
    let through = if unknown.is_empty() || consts_hit.is_empty() { None } else { consts_read_through(&u.prog, &consts_hit) };
    while !consts_hit.is_empty() {
        let mut grew = false;
        let names: Vec<Vec<u8>> = consts_hit.iter().map(|d| def_name(&u.prog, *d).into_bytes()).collect();
        let names: Vec<&[u8]> = names.iter().map(|n| n.as_slice()).collect();
        let readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut cands: Vec<DefId> = u.consts.keys().map(|(d, _)| *d).collect();
        // A linked reader can name an intermediate const never evaluated here.
        cands.extend(readers.consts().filter(|&d| matches!(u.prog.def(d).kind, DefKind::Const | DefKind::AssocConst)));
        let mut computed = readers.values_from(&consts_hit);
        computed.extend(unknown.iter().filter(|d| through.as_ref().is_none_or(|t| t.contains(d))));
        cands.extend(&computed);
        for d in &consts_hit {
            for &s in readers.of_const(*d) {
                if let FnKey::Inst(c, _) = u.fns[s as usize].key() {
                    if matches!(u.prog.def(*c).kind, DefKind::Const | DefKind::AssocConst | DefKind::Static) {
                        cands.push(*c);
                    }
                }
            }
        }
        cands.sort_unstable();
        cands.dedup();
        for c in cands {
            if !visible_crates[u.prog.def(c).krate as usize] { continue; }
            if consts_hit.contains(&c) || u.prog.def(c).kind == DefKind::Static {
                continue;
            }
            let via_slot = consts_hit.iter().any(|d| readers.of_const(*d).iter().any(|&s| matches!(u.fns[s as usize].key(), FnKey::Inst(x, _) if *x == c)));
            if via_slot || computed.contains(&c) || item_mentions(&u.prog, c, &names) {
                if u.tcx.const_was_evaluated(c) || pool_type_const(u, c) {
                    out.rung = Rung::Restart;
                    out.lines.extend(late_restart.iter().cloned());
                    let named = if u.prog.def(c).kind == DefKind::AnonConst { consts_hit[0] } else { c };
                    out.lines.push(format!("const `{}` depends on a changed const and is used in a type -- restart the app", def_name(&u.prog, named)));
                    out.ms[0] = ms(t0);
                    return None;
                }
                consts_hit.push(c);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    if let Some(d) = const_read_by_a_type(u, &consts_hit).or_else(|| consts_hit.iter().copied().find(|&d| pool_type_const(u, d))) {
        out.rung = Rung::Restart;
        out.lines.extend(late_restart.iter().cloned());
        out.lines.push(format!("const `{}` is used in a type (an array length or const generic argument): its users' types change -- restart the app", def_name(&u.prog, d)));
        out.ms[0] = ms(t0);
        return None;
    }
    if let Some(st) = static_of_changed_consts(u, &consts_hit) {
        out.rung = Rung::Restart;
        out.lines.extend(late_restart.iter().cloned());
        out.lines.push(format!("the initializer of `{}` reads a changed const, and `{}` already holds the value the old one made (an initializer runs once) -- restart the app", def_name(&u.prog, st), def_name(&u.prog, st)));
        out.ms[0] = ms(t0);
        return None;
    }
    Some(consts_hit)
}

/// The slots to rebuild for the changed bodies, consts and layouts, and what inlined them.
pub(super) fn select_slots(u: &mut Unit, body_defs: &[DefId], consts_hit: &[DefId], layout_defs: &[DefId], identities: &[crate::jit::Callee], pool_roots: &[u32]) -> Rebuild {
    // the slots to rebuild: every instance of a changed fn or const initializer, the readers of
    // every affected const, and (transitively) the callers that inlined any of them
    let n0 = u.fns.len();
    let mut slots: Vec<u32> = Vec::new();
    let mut fresh: Vec<u32> = Vec::new(); // slots of changed defs never compiled: compiled now too
    let mut flagged: Vec<u32> = Vec::new();
    {
        let readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
        for id in u.slots_of_defs(body_defs.iter().chain(consts_hit.iter()).copied()) {
            trace_count("slot_visits", 1);
            if u.fns[id as usize].is_compiled() { slots.push(id); } else { fresh.push(id); }
        }
        // A changed field list invalidates drop glue. Expanded derive bodies
        // are ordinary changed definitions above.
        if !layout_defs.is_empty() {
            let is_it = |t: TyId| matches!(u.tcx.tys.kind(t), crate::types::TyKind::Adt(d, _, _) if layout_defs.contains(d));
            for (i, f) in u.fns.iter().enumerate() {
                trace_count("slot_visits", 1);
                let hit = match f.key() {
                    FnKey::Glue(k, t) => *k == crate::jit::GLUE_DROP && is_it(*t),
                    _ => false,
                };
                if hit && !slots.contains(&(i as u32)) && !fresh.contains(&(i as u32)) {
                    if f.is_compiled() {
                        slots.push(i as u32);
                    } else if f.meta().rir.is_some() {
                        fresh.push(i as u32);
                    } else {
                        // Its hosts still contain the old glue after its own RIR was swept.
                        flagged.push(i as u32);
                    }
                }
            }
        }
        // A shared constant or pool proof can have thousands of readers.
        // Preserve first-seen order without scanning the growing patch per edge.
        let mut selected: crate::fxhash::HashSet<_> = Default::default();
        if !consts_hit.is_empty() || !pool_roots.is_empty() {
            selected.extend(slots.iter().chain(&fresh).chain(&flagged).copied());
        }
        // A coroutine's poll function goes with the bodies that make it. In place, its suspended
        // values resume in the new code (stage_build compares the state it saves); one whose owner
        // takes a new version keeps its code (skip_superseded) and is paired (rebind_suspended).
        let readers = consts_hit.iter().flat_map(|d| readers.of_const(*d)).chain(pool_roots).copied();
        for s in readers.flat_map(|s| std::iter::once(s).chain(coroutine_makers(u, s))) {
            if !selected.insert(s) { continue; }
            // a reader only ever inlined (never called) still holds the folded value in its RIR
            if u.fns[s as usize].is_compiled() {
                slots.push(s);
            } else if u.fns[s as usize].meta().rir.is_some() || u.coro_rir.get(&s).is_some() {
                // (or a coroutine made and not polled yet, lowered for its frame)
                fresh.push(s);
            } else {
                // A swept reader can still have copies in linked code.
                flagged.push(s);
            }
        }
    }
    // Callers that inlined a rebuilt slot (also one only ever inlined, never called),
    // and twins built from that slot's RIR. Expand both dependencies here so every
    // affected RIR/speculation is invalidated before any member of the group rebuilds.
    // Rebuild callers for their next entry.
    flagged.extend(slots.iter().chain(fresh.iter()).copied());
    let mut inlining_callers: Vec<u32> = Vec::new();
    let mut work: Vec<u32> = flagged.clone();
    let facts = fact_readers(u);
    // Seed the same transitive walk with hosts of slotless inputs. Keep
    // these edges intact until an edit succeeds, including across refusals.
    if !identities.is_empty() {
        u.fold_linked_copies();
        let mut hosts = Vec::new();
        for &c in identities { hosts.extend_from_slice(u.ident_copies_of(c)); }
        let summaries = u.summary_deps();
        for deps in [&summaries.nounwind, &summaries.nocapture] {
            for (&host, inputs) in deps {
                if inputs.iter().any(|c| identities.binary_search(c).is_ok()) { hosts.push(host); }
            }
        }
        hosts.sort_unstable();
        hosts.dedup();
        let flagged_set: crate::fxhash::HashSet<_> = flagged.iter().copied().collect();
        for host in hosts {
            if flagged_set.contains(&host) { continue; }
            if u.fns[host as usize].is_compiled() {
                inlining_callers.push(host);
                slots.push(host);
            } else {
                fresh.push(host);
            }
            work.push(host);
        }
    }
    let mut rebuild = Rebuild { n0, slots, fresh, flagged, inlining_callers, facts };
    walk_hosts(u, work, &mut rebuild);
    rebuild
}

/// All installed tiers use the same slot. Mode twins have separate slots.
/// Walk a Plain twin even when stage_build will rebuild it with its base.
pub(super) fn walk_hosts(u: &Unit, mut work: Vec<u32>, rebuild: &mut Rebuild) {
    let Rebuild { slots, fresh, flagged, inlining_callers, facts, .. } = rebuild;
    let mut seen: crate::fxhash::HashSet<_> = slots.iter().chain(fresh.iter()).chain(&work).copied().collect();
    let mut marked: crate::fxhash::HashSet<_> = flagged.iter().copied().collect();
    while let Some(s) = work.pop() {
        let mut deps = hosts_of(u, s, facts);
        let inl = deps.len();
        deps.extend(twins_of(u, s));
        for (k, d) in deps.into_iter().enumerate() {
            if k >= inl && marked.contains(&s) && marked.insert(d) { flagged.push(d); }
            if !seen.insert(d) { continue; }
            work.push(d);
            if k >= inl && !u.fns[d as usize].is_compiled() && matches!(*u.fns[d as usize].key(), FnKey::Plain(_)) { continue; }
            if u.fns[d as usize].is_compiled() {
                if k < inl { inlining_callers.push(d); }
                slots.push(d);
            } else {
                fresh.push(d);
            }
        }
    }
}

/// Discriminants and type-level constants computed by running code (RELOAD'): the edited enums'
/// running values, and the restarts where an edit reaches the code that computed one. A
/// constant naming an explicit discriminant joins `consts_hit`.
pub(super) unsafe fn computed_by_changed_code(up: *mut Unit, versions: &[(crate::program::FileVersion, Plan)], reached: &Reached, static_defs: &[DefId], consts_hit: &mut Vec<DefId>) -> (Vec<(DefId, Vec<u128>)>, Vec<String>) {
    let Reached { visible_crates, body_defs, set_names, placed_names, layout_defs, .. } = reached;
    let u = &mut *up;
    // Round-32 lead design: DefIds are retargeted by commit_version. Values
    // queried from an old AdtT after that point already belong to the new text.
    // RELOAD' (round 33): no discriminant is evaluated by running code in a transaction.
    // An edited enum is compared only when const folding gives all its old and new values;
    // an unedited enum computed by code keeps its values when nothing they depend on changes.
    let mut running_discriminants = Vec::new();
    let mut discr_restart: Vec<String> = Vec::new();
    for &d in layout_defs.iter() {
        if let Some(adt) = u.tcx.adts.get(&d) {
            if adt.is_enum {
                match adt.fold_discriminants(&u.tcx, &u.prog) {
                    Some(values) => running_discriminants.push((d, values)),
                    None => discr_restart.push(format!("enum `{}`: its declaration changed and a discriminant is computed by code -- restart the app", def_name(&u.prog, d))),
                }
                for variant in &adt.variants {
                    if let crate::tcx::VariantDiscr::Explicit(def) = variant.discr {
                        if !consts_hit.contains(&def) { consts_hit.push(def); }
                    }
                }
            }
        }
    }
    {
        let mut changed: Vec<DefId> = body_defs.iter().chain(consts_hit.iter()).chain(static_defs.iter()).chain(layout_defs.iter()).copied().collect();
        for (_, plan) in versions.iter() { changed.extend_from_slice(&plan.removed); }
        let names: Vec<(&[u8], NameReach)> = set_names.iter().map(|n| (n.as_slice(), NameReach::Any)).chain(placed_names.iter().map(|(n, r)| (n.as_slice(), *r))).collect();
        let mut enums: Vec<DefId> = u.tcx.adts.iter().filter(|(d, a)| a.is_enum && visible_crates[u.prog.def(**d).krate as usize] && !layout_defs.contains(d) && !changed.contains(d)).map(|(d, _)| *d).collect();
        enums.sort_unstable_by_key(|d| d.0);
        for d in enums {
            let u = &*up;
            let adt = &u.tcx.adts[&d];
            let mut code: Vec<DefId> = Vec::new();
            for v in &adt.variants {
                if let crate::tcx::VariantDiscr::Explicit(c) = v.discr {
                    if relax_types::const_eval::fold_without_execution(&u.tcx, &u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), c).is_none() { code.push(c); }
                }
            }
            if code.is_empty() { continue; }
            if item_mentions_at(&u.prog, d, &names) {
                discr_restart.push(format!("enum `{}`: a discriminant computed by code names an item this edit adds or removes -- restart the app", def_name(&u.prog, d)));
                continue;
            }
            for c in code {
                match initializer_deps_changed(up, (&*up).fn_id(FnKey::Inst(c, Vec::new())), &changed, &layout_defs) {
                    Ok(false) => {}
                    Ok(true) => discr_restart.push(format!("enum `{}`: a discriminant is computed by code this edit changes -- restart the app", def_name(&(*up).prog, d))),
                    Err(e) => discr_restart.push(format!("enum `{}`: a discriminant is computed by code whose dependencies are not known exactly ({}) -- restart the app", def_name(&(*up).prog, d), e)),
                }
            }
        }
    }
    trace_sub("gp_discriminants");
    // RELOAD' for constants: a constant a type uses whose value its initializer's code made
    // (not folded) is never evaluated again in a transaction; when what that code depends on
    // changes, the edit lands by a restart (the types sized by it hold the old value).
    {
        let mut changed: Vec<DefId> = body_defs.iter().chain(consts_hit.iter()).chain(static_defs.iter()).chain(layout_defs.iter()).copied().collect();
        for (_, plan) in versions.iter() { changed.extend_from_slice(&plan.removed); }
        let u = &*up;
        let mut ran: Vec<(DefId, u32)> = Vec::new();
        for (d, args) in u.consts.keys() {
            if !matches!(u.prog.def(*d).kind, DefKind::Const | DefKind::AssocConst) || !visible_crates[u.prog.def(*d).krate as usize] || changed.contains(d) { continue; }
            for s in u.slots_of_defs([*d]) {
                if matches!(u.fns[s as usize].key(), FnKey::Inst(x, a) if x == d && a == args) && u.fns[s as usize].is_compiled() { ran.push((*d, s)); }
            }
        }
        ran.sort_unstable_by_key(|r| r.1);
        ran.dedup();
        for (c, s) in ran {
            if !(&*up).tcx.const_was_evaluated(c) { continue; }
            match initializer_deps_changed(up, s, &changed, &layout_defs) {
                Ok(false) => {}
                Ok(true) => discr_restart.push(format!("const `{}` is used in a type and its value is computed by code this edit changes -- restart the app", def_name(&(*up).prog, c))),
                Err(e) => discr_restart.push(format!("const `{}` is used in a type and its value is computed by code whose dependencies are not known exactly ({}) -- restart the app", def_name(&(*up).prog, c), e)),
            }
        }
    }
    (running_discriminants, discr_restart)
}
