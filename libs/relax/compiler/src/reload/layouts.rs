//! Type layout edits: structs and enums taking a new layout, and who can see it.

use super::*;

/// Constant-evaluated code using a field of `d` that leaves its slot: its value holds the old
/// layout or what the old type gave it, and it is not evaluated again. An initializer whose own
/// text changed is another edit's answer; a const fn counts when a constant-evaluated context names
/// it (at run time it is rebuilt like any fn). The restart line.
pub(super) fn const_code_using(u: &Unit, d: DefId, gone: &[u32], names: &[&[u8]], visible: &[bool], changes: &[Change]) -> Option<String> {
    use crate::def_collector::NodeId;
    let prog = &u.prog;
    // the skeleton's definitions, then the constants of the lazily parsed bodies (body-local): of
    // the bodies opened, and of those whose text names a field (opened here)
    let mut lazy = Vec::new();
    for i in 0..prog.defs.len() {
        let owner = DefId(i as u32);
        if !prog.fn_is_lazy(owner) || !visible.get(prog.def(owner).krate as usize).copied().unwrap_or(true) { continue; }
        if prog.body_defs.get(owner).is_none() && !lazy_item_mentions(prog, owner, names) { continue; }
        let Ok(b) = relax_front::def_collector::ensure_body_defs(prog, owner) else { continue };
        lazy.extend(b.defs.iter().enumerate().filter(|(_, d)| d.kind == DefKind::AnonConst).map(|(k, _)| DefId::body_local(owner, k as u16)));
    }
    for c in (0..prog.defs.len()).map(|i| DefId(i as u32)).chain(lazy) {
        let def = prog.def(c);
        if !visible.get(def.krate as usize).copied().unwrap_or(true) {
            continue;
        }
        let konst_fn = matches!(def.kind, DefKind::Fn | DefKind::AssocFn) && matches!(prog.files[def.file as usize].ast.item(def.item).kind, crate::ast::ItemKind::Fn(sig, _, _) if prog.files[def.file as usize].ast.fn_sig(sig).konst);
        let text_names = match def.kind {
            DefKind::AnonConst => match prog.def_node(c) {
                Some((file, NodeId::AnonConst(e) | NodeId::InlineConst(e))) => {
                    let pf = &prog.files[file as usize];
                    let x = pf.ast.expr(e);
                    // (a lazily parsed body's constant: its text may lie inside one skeleton token)
                    if c.is_body_local() { raw_span_mentions(pf, x.lo, pf.ast.expr_hi(e), names) }
                    else { toks(pf, x.lo, pf.ast.expr_hi(e), &[]).iter().any(|t| names.contains(t)) }
                }
                _ => true,
            },
            DefKind::Const | DefKind::AssocConst | DefKind::Static => item_mentions(prog, c, names),
            _ => konst_fn && item_mentions(prog, c, names),
        };
        if !text_names || changes.iter().any(|x| matches!(x, Change::Const(y) | Change::StaticInit(y) if *y == c)) {
            continue;
        }
        // an inline const of a fn this edit rebuilds (an `offset_of!` in it) is evaluated again
        // with the fn's new text
        if def.kind == DefKind::AnonConst {
            let mut owner = def.parent;
            while owner != crate::program::NO_DEF && matches!(prog.def(owner).kind, DefKind::AnonConst | DefKind::Closure) {
                owner = prog.def(owner).parent;
            }
            if changes.iter().any(|x| matches!(x, Change::Body(y) if *y == owner)) {
                continue;
            }
        }
        let body = u.tcx.typeck(prog, c);
        let Some((_, k)) = body.field_uses.iter().find(|(ud, k)| *ud == d && gone.contains(k)) else { continue };
        if konst_fn && !const_contexts_mention(prog, &[c]) {
            continue;
        }
        let field = u.tcx.adts.get(&d).and_then(|a| a.variants[0].fields.get(*k as usize)).map_or("?", |f| prog.syms.str(f.name));
        return Some(format!("`{}` is evaluated at compile time and uses field `{}` of `{}`, which leaves its slot in this edit: its value is not made again -- restart the app", prog.def_path(c), field, def_name(prog, d)));
    }
    None
}

/// The running struct `d` and its new version (`fresh`) in a live session, where every struct is
/// laid out as rustc lays it: the edit applies in place when no field moves (struct_change) --
/// the same field types in the same order, a field whose name changed renamed (its old name gone,
/// its new one new), its value kept. A field added, removed, retyped or moved changes the layout:
/// Err with the reason (restart rung).
///
/// `new_layout`: a struct no running value of is left (fresh_layout_struct, no_live_values),
/// which takes its new definition as it is.
pub(super) fn layout_edit(u: &Unit, d: DefId, fresh: &crate::tcx::AdtT, running_discriminants: &[u128], fresh_discriminants: &[u128], new_layout: bool) -> Result<(crate::tcx::AdtT, Vec<String>), String> {
    let old = u.tcx.adts.get(&d).ok_or("no running definition")?;
    let name = u.prog.def_path(d);
    if old.is_enum {
        return enum_edit(u, d, old, fresh, running_discriminants, fresh_discriminants);
    }
    if fresh.is_enum || fresh.n_generics != old.n_generics || fresh.variants.len() != 1 {
        return Err(format!("struct `{}`: its generics changed -- restart the app", name));
    }
    if new_layout {
        return Ok((fresh.clone(), vec![format!("struct `{}` takes its new layout: no running value of it is left, and the code using it is rebuilt", name)]));
    }
    if u.prog.crates[u.prog.def(d).krate as usize].rustc_laid {
        return Err(format!("struct `{name}` is a provided crate's, laid out by rustc into the loader (its values are rustc's bytes): it keeps its first layout -- restart the app"));
    }
    if let Some(change) = struct_change(u, old, fresh) {
        return Err(format!("struct `{name}`: {change}, and the values of `{name}` made before the edit would be read wrong -- restart the app"));
    }
    let notes = old.variants[0].fields.iter().zip(&fresh.variants[0].fields).filter(|(o, f)| o.name != f.name)
        .map(|(o, f)| format!("field `{}` of `{}` renamed to `{}` (value kept)", u.prog.syms.str(o.name), name, u.prog.syms.str(f.name))).collect();
    Ok((fresh.clone(), notes))
}

/// What the edit of struct `old` (its new version `fresh`) changes of its layout, as rustc lays it
/// out from its repr and its field types in order, said for the restart's reason; None: every
/// field keeps its type and place, a field whose name changed being a rename (its old name gone,
/// its new one new). (Names of tuple fields are their positions.)
pub(super) fn struct_change(u: &Unit, old: &crate::tcx::AdtT, fresh: &crate::tcx::AdtT) -> Option<String> {
    let repr = |a: &crate::tcx::AdtT| (a.is_union, a.repr_c, a.repr_transparent, a.repr_int, a.repr_align, a.repr_packed, a.valid_start(), a.valid_end(), a.no_niche, a.flags);
    if repr(old) != repr(fresh) {
        return Some("its repr changed".to_string());
    }
    let (was, now) = (&old.variants[0].fields, &fresh.variants[0].fields);
    let named = |n: u32| if n & 0x8000_0000 != 0 { (n & 0x7fff_ffff).to_string() } else { u.prog.syms.str(n).to_string() };
    if let Some(f) = now.iter().find(|f| !was.iter().any(|o| o.name == f.name)).filter(|_| now.len() > was.len()) {
        return Some(format!("field `{}` was added", named(f.name)));
    }
    if let Some(o) = was.iter().find(|o| !now.iter().any(|f| f.name == o.name)).filter(|_| now.len() < was.len()) {
        return Some(format!("field `{}` was removed", named(o.name)));
    }
    if now.len() != was.len() {
        return Some("its fields changed".to_string());
    }
    for (o, f) in was.iter().zip(now) {
        if o.ty != f.ty {
            return Some(match now.iter().find(|x| x.name == o.name) {
                Some(_) if o.name == f.name => format!("field `{}` changed its type", named(o.name)),
                _ => format!("field `{}` took the place of `{}` with another type", named(f.name), named(o.name)),
            });
        }
        if o.name != f.name && (now.iter().any(|x| x.name == o.name) || was.iter().any(|x| x.name == f.name)) {
            return Some(format!("field `{}` moved", named(f.name)));
        }
    }
    None
}

/// The tokens of the text `lo..hi` of an item: (`sig`) its signature, those before its first `{`
/// or `;`, or all.
pub(super) fn head_toks(pf: &crate::parser::ParsedFile, lo: u32, hi: u32, sig: bool) -> Vec<&[u8]> {
    if !sig {
        return toks(pf, lo, hi, &[]);
    }
    let mut out = Vec::new();
    for t in pf.toks.iter_from(first_tok_at(&pf.toks, lo)) {
        match pf.src.get(t.lo as usize..t.hi as usize) {
            Some(x) if t.hi <= hi && x != b"{" && x != b";" => out.push(x),
            _ => break,
        }
    }
    out
}

/// Use the same formatter as lower.rs's `type_name` intrinsic. Generic structs publish
/// each concrete instantiation known to the session, matching the widget registry's keys.


/// An enum's edit in a live session: the running variants keep their names, fields and order, and
/// their discriminants keep their order. A variant may be added anywhere, or a discriminant
/// change; where that goes (its tags, or a restart) is enum_place's, once the edit's text is
/// checked against it (its errors refuse the edit first).
pub(super) fn enum_edit(u: &Unit, d: DefId, old: &crate::tcx::AdtT, fresh: &crate::tcx::AdtT, running_discriminants: &[u128], fresh_discriminants: &[u128]) -> Result<(crate::tcx::AdtT, Vec<String>), String> {
    let name = u.prog.def_path(d);
    if !fresh.is_enum || fresh.n_generics != old.n_generics {
        return Err(format!("enum `{}`: its kind or its generics changed -- restart the app", name));
    }
    let at = running_variants_at(old, fresh).map_err(|v| match v {
        Some(v) => format!("enum `{}`: variant `{}` was removed; a running value may hold it{} -- restart the app", name, u.prog.syms.str(v), holders_note(u, d)),
        None => format!("enum `{}`: its running variants changed their order; values kept in that order (a sorted list, a `BTreeMap`) would be out of it -- restart the app", name),
    })?;
    for (vo, &j) in old.variants.iter().zip(&at) {
        let vn = &fresh.variants[j];
        let same_fields = vo.fields.len() == vn.fields.len() && vo.fields.iter().zip(vn.fields.iter()).all(|(a, b)| a.name == b.name && a.ty == b.ty);
        if vo.shape != vn.shape || !same_fields {
            return Err(format!("enum `{}`: variant `{}` changed its fields; running values would be read as the old ones -- restart the app", name, u.prog.syms.str(vo.name)));
        }
    }
    if fresh.variants.len() == at.len() && running_discriminants == fresh_discriminants {
        return Ok((old.clone(), Vec::new()));
    }
    // a derived `PartialOrd`/`Ord` orders variants by their discriminants: the running ones keep
    // theirs in the same order (a written-out discriminant can change it in place)
    if running_discriminants.len() == at.len() && fresh_discriminants.len() == fresh.variants.len() {
        let ty = fresh.repr_int.unwrap_or(crate::program::Prim::Isize);
        let bytes = u.tcx.tys.int_info(ty).0;
        let signed = |v: u128| crate::tcx::Discr { val: v, ty, bytes }.signed_value();
        let mut by_old: Vec<usize> = (0..at.len()).collect();
        by_old.sort_unstable_by_key(|&i| (signed(running_discriminants[i]), i));
        if let Some(w) = by_old.windows(2).find(|w| signed(fresh_discriminants[at[w[0]]]) >= signed(fresh_discriminants[at[w[1]]])) {
            return Err(format!("enum `{}`: the running variants' discriminants change their order (`{}` is no longer below `{}`); values kept in that order (a sorted list, a `BTreeMap`) would be out of it -- restart the app", name, u.prog.syms.str(old.variants[w[0]].name), u.prog.syms.str(old.variants[w[1]].name)));
        }
    }
    let notes = fresh.variants.iter().enumerate().filter(|(j, _)| !at.contains(j)).map(|(_, v)| format!("variant `{}` added to `{}`", u.prog.syms.str(v.name), name)).collect();
    Ok((fresh.clone(), notes))
}

/// Live sessions: how enum `d`'s edit goes in (`fresh`: its definition from enum_edit;
/// `running`, `after`: its discriminants before and after the edit). One that keeps every
/// variant and discriminant goes in as it is. One that adds a variant or changes a discriminant
/// is tried in up to three placements: (a) as rustc lays the new text out; (b) the running
/// variants' tags pinned (AdtT::tag_pin) and the added variants' tags just above theirs; (c) the
/// same, just below them (wrapping). repr(int), repr(C) and generic enums get (a) only: their
/// tags are their discriminants by contract, or not every instance is laid out to be checked.
/// A placement is taken when, over every type this process laid out that holds the enum by value
/// (enum_reach; the types the code from the disk cache holds it in were laid out before the
/// commit: lay_out_stored_holders): (i) values made before the edit read the same: each layout is the one they
/// were made with but for a wider valid range, and the enum's own instances may gain variants,
/// the running ones keeping their tags and fields; and (ii) each layout has the size,
/// alignment, offsets and number of spare values rustc gives the new text, so the program's own
/// `size_of` asserts hold. None taken: an enum no running value of is left (`new_layout`:
/// fresh_layout_enum, no_live_values) takes (a), with a note, and its users are rebuilt;
/// otherwise Err, the restart reason naming the type (a) changed. `unchecked`: a type the code
/// from the cache holds it in could not be laid out to check: no placement is taken but (a) for
/// an enum no running value of is left.
pub(super) fn enum_place(u: &mut Unit, d: DefId, old: &crate::tcx::AdtT, fresh: &crate::tcx::AdtT, running: &[u128], after: &[u128], new_layout: bool, unchecked: Option<&str>) -> Result<(crate::tcx::AdtT, Option<String>), String> {
    let added = fresh.variants.iter().find(|v| !old.variants.iter().any(|o| o.name == v.name)).map(|v| v.name);
    if added.is_none() && running == after {
        return Ok((fresh.clone(), None));
    }
    let name = u.prog.def_path(d);
    let change = match added {
        Some(v) => format!("variant `{}` was added", u.prog.syms.str(v)),
        None => "a running variant's discriminant changed".to_string(),
    };
    let restart = |why: &str| format!("enum `{name}`: {change}, and {why} -- restart the app");
    if u.prog.crates[u.prog.def(d).krate as usize].rustc_laid {
        return Err(restart("it is a provided crate's, whose values are rustc's bytes"));
    }
    if let Some(why) = unchecked {
        return match new_layout {
            true => Ok((fresh.clone(), Some(format!("enum `{name}` takes its new layout ({change}): no running value of it is left, and the code using it is rebuilt")))),
            false => Err(restart(why)),
        };
    }
    let at = match running_variants_at(old, fresh) {
        Ok(at) if running.len() == old.variants.len() && after.len() == fresh.variants.len() => at,
        _ => return Err(restart("the tags its running values hold are not known")),
    };
    let old_tags: Vec<u128> = old.tag_pin().map_or_else(|| running.to_vec(), |p| p.tags.clone());
    let reach = enum_reach(u, d);
    trace_sub("enum_reach");
    let is_inst: Vec<bool> = reach.iter().map(|(t, _)| matches!(u.tcx.tys.kind(*t), crate::types::TyKind::Adt(a, _, _) if *a == d)).collect();
    let mut cands = vec![fresh.clone()];
    let tagged = reach.iter().zip(&is_inst).any(|((_, l), &i)| i && l.enc == crate::layout::TagEnc::Direct);
    if tagged && !fresh.repr_c && fresh.repr_int.is_none() && fresh.n_generics == 0 {
        let ptr = u.tcx.tys.ptr_bytes;
        let (bytes, signed) = match old.tag_pin() {
            Some(p) => (p.bytes, p.signed),
            None => {
                let v: Vec<i128> = running.iter().map(|&x| crate::tcx::Discr { val: x, ty: crate::program::Prim::Isize, bytes: ptr }.signed_value()).collect();
                crate::layout::discr_int(v.iter().copied().min().unwrap_or(0), v.iter().copied().max().unwrap_or(0), 1)
            }
        };
        for below in [false, true] {
            if let Some(tags) = pinned_tags(&old_tags, &at, fresh.variants.len(), bytes, signed, below, ptr) {
                let mut c = fresh.clone();
                c.set_tag_pin(Some(crate::tcx::TagPin { bytes, signed, tags }));
                cands.push(c);
            }
        }
    }
    // how each is returned (a result of two words in registers, by its variants' scalars): the
    // code this edit does not rebuild keeps that
    let was_parts: Vec<_> = reach.iter().map(|(t, _)| crate::lower::ret_parts_in(u, &u.lay, *t)).collect();
    let running_adt = u.tcx.adts.get(&d).cloned();
    let mut rustc: Option<Vec<crate::layout::Layout>> = None;
    let mut why: Option<String> = None;
    let mut taken = None;
    for c in cands {
        let tags_now: Vec<u128> = c.tag_pin().map_or_else(|| after.to_vec(), |p| p.tags.clone());
        u.tcx.adts.insert(d, c.clone());
        let Some((lays, now_parts)) = probe_layouts(u, &reach) else {
            why.get_or_insert_with(|| "a type holding it cannot be laid out again to check it (a coroutine's frame or a closure's captures are not known here)".to_string());
            break;
        };
        let changed = reach.iter().zip(&lays).zip(&is_inst).find_map(|(((t, was), now), &inst)| {
            running_change(was, now, inst.then_some((&at[..], &old_tags[..], &tags_now[..])))
                .map(|w| format!("the values of `{}` made before the edit would be read wrong: {w}", crate::typeck::type_name(&u.prog, &u.tcx, *t)))
        }).or_else(|| reach.iter().zip(was_parts.iter().zip(&now_parts)).find(|(_, (was, now))| was != now)
            .map(|((t, _), _)| format!("the code using `{}` from before the edit would not fit: it would be returned otherwise", crate::typeck::type_name(&u.prog, &u.tcx, *t))));
        let as_rustc = rustc.as_ref().is_none_or(|r| r.iter().zip(&lays).all(|(r, l)| same_as_rustc(l, r)));
        match changed {
            None if as_rustc => {
                taken = Some(c);
                break;
            }
            Some(w) => {
                why.get_or_insert(w);
            }
            None => {}
        }
        if rustc.is_none() {
            rustc = Some(lays);
        }
    }
    match running_adt {
        Some(a) => { u.tcx.adts.insert(d, a); }
        None => { u.tcx.adts.remove(&d); }
    }
    trace_sub("enum_place");
    match taken {
        Some(c) => Ok((c, None)),
        None if new_layout => Ok((fresh.clone(), Some(format!("enum `{name}` takes its new layout ({change}): no running value of it is left, and the code using it is rebuilt")))),
        None => Err(restart(why.as_deref().unwrap_or("no placement keeps its running values"))),
    }
}

/// Live sessions: an enum whose edit may take rustc's layout of its new text when no running
/// value of it is left (enum_place): one of the program's own non-generic enums whose variant
/// list changed in the edit's text (names, order, or a discriminant written out).
pub(super) fn fresh_layout_enum(u: &Unit, d: DefId, versions: &[(crate::program::FileVersion, Plan)]) -> bool {
    let Some(adt) = u.tcx.adts.get(&d) else { return false };
    if adt.n_generics != 0 || u.prog.crates[u.prog.def(d).krate as usize].rustc_laid {
        return false;
    }
    let mut new = None;
    for (v, plan) in versions {
        for &(i, j) in &plan.pairs {
            if u.prog.item_defs.get(&(v.old, i)) == Some(&d) {
                new = enum_variant_names(&v.pf, &v.pf.ast.items[j as usize]);
            }
        }
    }
    let Some(new) = new else { return false };
    new.len() != adt.variants.len() || new.iter().zip(&adt.variants).any(|((n, written), v)| *n != u.prog.syms.str(v.name).as_bytes() || *written || matches!(v.discr, crate::tcx::VariantDiscr::Explicit(_)))
}

/// The tags of an enum's `n` variants after an in-place edit with the running ones pinned:
/// running variant `i`, now variant `at[i]`, keeps `old[i]`; the added ones take the values just
/// above the smallest wrapping range of the running tags at `bytes` (`below`: just below it),
/// in their order. A tag is kept as the enum's discriminant type (`ptr` bytes) holds it,
/// sign-extended from `bytes` when `signed`. None: the range leaves too few values.
pub(super) fn pinned_tags(old: &[u128], at: &[usize], n: usize, bytes: u32, signed: bool, below: bool, ptr: u32) -> Option<Vec<u128>> {
    let mask = |b: u32| if b >= 16 { u128::MAX } else { (1u128 << (b * 8)) - 1 };
    let m = mask(bytes);
    let (start, end) = crate::layout::tag_range(old, bytes);
    let free = start.wrapping_sub(end).wrapping_sub(1) & m;
    let k = n.checked_sub(at.len())? as u128;
    if k > free {
        return None;
    }
    let held = |t: u128| -> u128 {
        let v = if signed && bytes < 16 { (((t << (128 - bytes * 8)) as i128) >> (128 - bytes * 8)) as u128 } else { t };
        v & mask(ptr)
    };
    let mut tags: Vec<Option<u128>> = vec![None; n];
    for (i, &j) in at.iter().enumerate() {
        *tags.get_mut(j)? = Some(*old.get(i)?);
    }
    let mut next = if below { start.wrapping_sub(k) & m } else { end.wrapping_add(1) & m };
    for t in tags.iter_mut().filter(|t| t.is_none()) {
        *t = Some(held(next));
        next = next.wrapping_add(1) & m;
    }
    tags.into_iter().collect()
}

/// Live sessions: every type this process laid out whose values hold a value of enum `d` in
/// their own bytes (holds_by_value), with the layout values of it were made with
/// (Layouts::laid_out).
pub(super) fn enum_reach(u: &Unit, d: DefId) -> Vec<(TyId, &'static crate::layout::Layout)> {
    let mut memo = crate::fxhash::HashMap::default();
    u.lay.laid_out().into_iter().filter(|(t, _)| holds_by_value(u, *t, d, &mut memo, 0)).collect()
}

/// Live sessions, before an enum edit's commit: lays out, with the running definitions, every
/// type holding a value of enum `d` in its own bytes (holds_by_value) in the code this run did
/// not build: linked from the disk cache or placed from the startup image (its CodeKind origin),
/// or only inlined into such code. An earlier run built that code with these layouts and its
/// values have them, but this run may never have laid them out, and enum_place checks a
/// placement against the types this run laid out (enum_reach): a warm session gave a 1-byte enum
/// a 24-byte layout, and std's channel code over it, linked from the cache, read the new values
/// with the old one (a segfault in mpmc, 11-14). The types: each such slot's key's, and for a fn
/// of a crate that can name `d` (`visible`) or an instance over a type that names it, its body's
/// (type check of the running text) at the instance's arguments. Err: one that holds `d` cannot
/// be laid out here (a closure whose captures this run never lowered, a coroutine's frame).
pub(super) fn lay_out_stored_holders(u: &Unit, d: DefId, visible: &[bool]) -> Result<(), String> {
    use crate::jit::origin;
    let tys = &u.tcx.tys;
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let mut memo = crate::fxhash::HashMap::default();
    let mut seen: crate::fxhash::HashSet<TyId> = Default::default();
    // (each body's types once: its instances substitute their arguments)
    let mut bodies: crate::fxhash::HashMap<DefId, Vec<TyId>> = Default::default();
    let mut keys: Vec<(DefId, Vec<TyId>)> = Vec::new();
    let mut types: Vec<TyId> = Vec::new();
    {
        // the slots whose code came from the disk cache or the startup image, read with the code
        // tables' lock held for that alone: what follows asks type queries, which can evaluate a
        // const by running its initializer, whose lazy compile installs code (index_code takes the
        // lock to write it: under this read, on this thread, it waited for good -- an app, 11-17)
        let mut stored: Vec<u32> = {
            let code = u.code.read().unwrap_or_else(|e| e.into_inner());
            u.fns.iter().enumerate().filter(|(i, f)| {
                let o = code.kind_of(f.code).origin;
                o == origin::CACHE || o == origin::IMAGE || (o == origin::UNKNOWN && u.has_copies(*i as u32))
            }).map(|(i, _)| i as u32).collect()
        };
        stored.extend(pool_holders(u));
        let mut done: crate::fxhash::HashSet<u32> = Default::default();
        for i in stored {
            // a closure's body is checked with its owner's
            let mut k = i;
            while let FnKey::Closure(_, _, p) | FnKey::Sandbox(p) | FnKey::Plain(p) | FnKey::Ctfe(p) = *u.fns[k as usize].key() {
                k = p;
            }
            if !done.insert(k) {
                continue;
            }
            match u.fns[k as usize].key() {
                FnKey::Inst(fd, args) => {
                    types.extend(args.iter().copied());
                    let names = args.iter().any(|a| ty_holds(u, *a, &[d], 0));
                    let krate = u.prog.def(*fd).krate as usize;
                    if matches!(u.prog.def(*fd).kind, DefKind::Fn | DefKind::AssocFn) && def_is_bound(&u.prog, *fd) && !u.prog.crates[krate].rustc_laid && (names || visible.get(krate).copied().unwrap_or(true)) {
                        keys.push((*fd, args.clone()));
                    }
                }
                FnKey::Glue(_, t) => types.push(*t),
                FnKey::Shim(sh) => types.extend(sh.args.iter().copied()),
                _ => {}
            }
        }
    }
    if keys.is_empty() && types.is_empty() {
        return Ok(());
    }
    for (fd, args) in keys {
        let body = bodies.entry(fd).or_insert_with(|| {
            let b = u.tcx.typeck(&u.prog, fd);
            let mut v: Vec<TyId> = b.expr_ty.iter().chain(b.pat_ty.iter()).copied().collect();
            v.sort_unstable_by_key(|t| t.0);
            v.dedup();
            v
        });
        types.extend(body.iter().map(|&t| tys.subst(t, &args)));
    }
    types.sort_unstable_by_key(|t| t.0);
    types.dedup();
    let probe = u.lay.probe();
    for t in types {
        let t = tys.erase_regions(u.tcx.try_normalize_erasing_regions(&u.prog, env, t).unwrap_or(t));
        if !tys.is_concrete(t) || !seen.insert(t) || !holds_by_value(u, t, d, &mut memo, 0) {
            continue;
        }
        // (laid out apart first: a closure this run never lowered is missing there, where the
        // unit's layouts would derive its environment from the current text)
        let lcx = crate::layout::LayoutCx::new(&u.prog);
        probe.of(&lcx, &u.tcx, t);
        if !lcx.missing.borrow().is_empty() {
            return Err(format!("code from the disk cache holds its values in `{}`, which this run cannot lay out to check (a closure's captures or a coroutine's frame it never built)", crate::typeck::type_name(&u.prog, &u.tcx, t)));
        }
        u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t);
    }
    Ok(())
}

/// Whether a value of type `t` holds a value of ADT `d` in its own bytes: `d` itself, or a field
/// of an ADT, an element of a tuple or array, or a closure's capture that does (by value: what
/// a pointer points to is not held). `memo`: the answers so far.
pub(super) fn holds_by_value(u: &Unit, t: TyId, d: DefId, memo: &mut crate::fxhash::HashMap<TyId, bool>, depth: u32) -> bool {
    use crate::types::TyKind::*;
    if let Some(&held) = memo.get(&t) {
        return held;
    }
    if depth > 24 {
        return true;
    }
    let tys = &u.tcx.tys;
    let held = match tys.kind(t).clone() {
        Adt(a, args, _) => a == d || {
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            let args = tys.list(args).to_vec();
            let fields: Vec<TyId> = u.tcx.adts.get(&a).map_or(Vec::new(), |adt| adt.variants.iter().flat_map(|v| v.fields.iter().map(|f| f.ty)).collect());
            fields.into_iter().any(|f| {
                let f = tys.subst(f, &args);
                let f = u.tcx.try_normalize_erasing_regions(&u.prog, env, f).unwrap_or(f);
                holds_by_value(u, f, d, memo, depth + 1)
            })
        },
        Tuple(v) => tys.list(v).to_vec().into_iter().any(|x| holds_by_value(u, x, d, memo, depth + 1)),
        Array(x, _) => holds_by_value(u, x, d, memo, depth + 1),
        Closure(_, _, c) => holds_by_value(u, c.tupled_upvars_ty, d, memo, depth + 1),
        _ => false,
    };
    memo.insert(t, held);
    held
}

/// The layouts of `reach`'s types under the definitions the Tcx has now (a placement enum_place
/// tries), laid out apart from the running ones (Layouts::probe). None: one needs what is not
/// known there (a coroutine's frame, a closure's environment). With each, how it is returned
/// (lower's ret_parts).
pub(super) fn probe_layouts(u: &Unit, reach: &[(TyId, &'static crate::layout::Layout)]) -> Option<(Vec<crate::layout::Layout>, Vec<Option<Vec<crate::layout::Leaf>>>)> {
    let probe = u.lay.probe();
    reach.iter().map(|(t, _)| {
        let lcx = crate::layout::LayoutCx::new(&u.prog);
        let l = probe.of(&lcx, &u.tcx, *t).clone();
        let known = lcx.missing.borrow().is_empty();
        known.then(|| (l, crate::lower::ret_parts_in(u, &probe, *t)))
    }).collect()
}

/// How a value of a type, made with layout `was`, would be read wrong with layout `now`, or None:
/// the same bytes mean the same, and its valid range only grew (the types holding it in their
/// spare values are checked themselves). `inst`: the type is an instance of the edited enum,
/// with where each running variant is now, the running variants' tags and the tags now: it may
/// gain variants, the running ones keeping their tags and fields.
pub(super) fn running_change(was: &crate::layout::Layout, now: &crate::layout::Layout, inst: Option<(&[usize], &[u128], &[u128])>) -> Option<String> {
    use crate::layout::TagEnc;
    if was.size != now.size {
        return Some(format!("it would change from {} to {} bytes", was.size, now.size));
    }
    if was.align != now.align {
        return Some(format!("its alignment would change from {} to {}", was.align, now.align));
    }
    if was.tag != now.tag {
        return Some("its tag would change".to_string());
    }
    if was.fields != now.fields {
        return Some("its fields would move".to_string());
    }
    match inst {
        Some((at, old_tags, tags)) => {
            if was.variant_fields.iter().enumerate().any(|(i, f)| at.get(i).and_then(|&j| now.variant_fields.get(j)) != Some(f)) {
                return Some("a running variant's fields would move".to_string());
            }
            match (was.enc, now.enc) {
                (TagEnc::Direct, TagEnc::Direct) => {
                    let m = match was.tag {
                        Some((_, relax_backend::rir::Mem::Int(n, _))) if n < 16 => (1u128 << (n as u32 * 8)) - 1,
                        _ => u128::MAX,
                    };
                    if (0..at.len()).any(|i| old_tags.get(i).map(|t| t & m) != tags.get(at[i]).map(|t| t & m)) {
                        return Some("a running variant would get another tag".to_string());
                    }
                }
                (a, b) if a == b && at.iter().enumerate().all(|(i, &j)| i == j) => {}
                _ => return Some("its variants would be marked otherwise".to_string()),
            }
        }
        None => {
            if was.variant_fields != now.variant_fields {
                return Some("a variant's fields would move".to_string());
            }
            if was.enc != now.enc {
                return Some("its variants would sit in other spare values".to_string());
            }
        }
    }
    if was.leaves != now.leaves || was.uninhabited != now.uninhabited {
        return Some("it would be passed otherwise".to_string());
    }
    let grew = match (was.niche, now.niche) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(o), Some(n)) => {
            let m = if n.bytes >= 16 { u128::MAX } else { (1u128 << (n.bytes * 8)) - 1 };
            let len = n.end.wrapping_sub(n.start) & m;
            let off = o.start.wrapping_sub(n.start) & m;
            o.off == n.off && o.bytes == n.bytes && off.checked_add(o.end.wrapping_sub(o.start) & m).is_some_and(|e| e <= len)
        }
    };
    (!grew).then(|| "values it may hold would become spare ones".to_string())
}

/// Whether `l` lays its type out as rustc does (`r`: the new text with no pinned tags) in all
/// that code can see: size, alignment, offsets and the number of spare values outer types use.
pub(super) fn same_as_rustc(l: &crate::layout::Layout, r: &crate::layout::Layout) -> bool {
    let spare = |l: &crate::layout::Layout| l.niche.map_or(0, |n| n.available());
    l.size == r.size && l.align == r.align && l.fields == r.fields && l.variant_fields == r.variant_fields && spare(l) == spare(r)
}

/// Live sessions (M10): whether a value of type `t` can hold a value of one of the ADTs `s`, by
/// value or behind a pointer, as far as its type shows: through ADT arguments, references,
/// pointers, arrays, slices, tuples, fn pointers and fn items (their signatures), closures (their
/// captures, signature and owner's generic arguments; a coroutine's saved locals too), a trait
/// object's arguments, an alias's arguments, and an opaque
/// type's hidden type (as its defining fn's check found it; one not found counts as holding one).
/// Trait objects made from one are asked apart (no_live_values: the vtables).
pub(super) fn ty_holds(u: &Unit, t: TyId, s: &[DefId], depth: u32) -> bool {
    use crate::types::TyKind::*;
    if depth > 24 {
        return true;
    }
    let tys = &u.tcx.tys;
    let any = |l: crate::types::TyList| tys.list(l).iter().any(|a| ty_holds(u, *a, s, depth + 1));
    match tys.kind(t).clone() {
        Adt(d, args, _) => s.contains(&d) || any(args),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => ty_holds(u, x, s, depth + 1),
        Tuple(v) => any(v),
        FnPtr(ps, r, _, _) => any(ps) || ty_holds(u, r, s, depth + 1),
        FnDef(d, args, _) => any(args) || u.tcx.fn_item_sig(&u.prog, d).is_some_and(|g| g.params(&u.tcx.tys).iter().chain([&g.ret]).any(|p| ty_holds(u, *p, s, depth + 1))),
        // (a closure's `parent_args` is its owner fn as a FnDef: its generic arguments are the
        // closure's, its signature is not -- an owner returning the closure, `-> impl Fn`, leads
        // back to it, and the depth cap answered that cycle with a holder)
        Closure(file, expr, c) => {
            let owner = match tys.kind(c.parent_args).clone() {
                FnDef(_, args, _) => any(args),
                _ => ty_holds(u, c.parent_args, s, depth + 1),
            };
            owner || [c.closure_sig_as_fn_ptr_ty, c.tupled_upvars_ty].into_iter().any(|x| ty_holds(u, x, s, depth + 1))
                // a coroutine also keeps the locals live across its suspension points (an awaited
                // future's, and so on); not known: counted as holding one
                || u.tcx.is_coroutine(t) && coroutine_saved(u, file, expr, c.parent_args).map_or(true, |v| v.iter().any(|x| ty_holds(u, *x, s, depth + 1)))
        }
        Dyn(_, args, bounds, ..) => any(args) || tys.list(bounds).iter().any(|b| ty_holds(u, b.1, s, depth + 1)),
        Alias(_, a) => any(a.args) || match a.kind {
            crate::types::AliasTyKind::Opaque { def_id } => opaque_hidden(u, def_id).map_or(true, |h| ty_holds(u, h, s, depth + 1)),
            _ => false,
        },
        _ => false,
    }
}

/// The types of the locals coroutine `(file, expr)` (of the fn `owner`, a FnDef) keeps across its
/// suspension points -- its witness, rustc's coroutine_hidden_types -- with the owner's arguments
/// (built on demand). None: not known.
pub(super) fn coroutine_saved(u: &Unit, file: u32, expr: u32, owner: TyId) -> Option<Vec<TyId>> {
    let crate::types::TyKind::FnDef(def, args, regions) = *u.tcx.tys.kind(owner) else { return None };
    let mut hidden = u.tcx.coroutine_hidden_types.get(&(file, expr));
    if hidden.is_none() {
        relax_types::borrowck::driver::ensure_coroutine_witnesses(&u.prog, &u.tcx, def);
        hidden = u.tcx.coroutine_hidden_types.get(&(file, expr));
    }
    // (one of an older version of its owner's file, where an edit of another item moved the
    // owner: its witness is the same coroutine's in the version the owner is in now)
    if hidden.is_none() {
        if let Some(now) = moved_coroutine(u, def, file, expr) {
            hidden = u.tcx.coroutine_hidden_types.get(&now);
        }
    }
    let full = u.tcx.complete_args(&u.prog, def, u.tcx.tys.list(args), regions);
    Some(hidden?.iter().map(|&t| u.tcx.instantiate_ty(&u.prog, def, &full, t)).collect())
}

/// Coroutine `(file, expr)` of fn `def`, which an edit of other items of its file moved to the
/// file's current version with its text the same (retarget_file; its running code still makes
/// values of the old version's coroutine type): the same coroutine there -- the def's async body,
/// or the async block at the same place in its text. None: the def's text changed.
pub(super) fn moved_coroutine(u: &Unit, def: DefId, file: u32, expr: u32) -> Option<(u32, u32)> {
    let now = u.prog.def(def).file;
    if now == file || (file as usize) >= u.prog.files.len() {
        return None;
    }
    let (was, is) = (&u.prog.files[file as usize], &u.prog.files[now as usize]);
    // (item_defs keeps the older version's entries: retarget_file adds the new ones)
    let a = (0..was.ast.items.len() as u32).find(|&i| u.prog.item_defs.get(&(file, i)) == Some(&def))?;
    let (ia, ib) = (&was.ast.items[a as usize], &is.ast.items[u.prog.def(def).item.0 as usize]);
    if was.src.get(ia.lo as usize..ia.hi as usize)? != is.src.get(ib.lo as usize..ib.hi as usize)? {
        return None;
    }
    let body = u.tcx.typeck(&u.prog, def);
    if expr & crate::tcx::ASYNC_FN_BODY != 0 {
        return body.body.map(|b| (now, crate::tcx::ASYNC_FN_BODY | b.0));
    }
    let e = crate::ast::ExprId(expr);
    if !was.ast.has_expr(e) {
        return None;
    }
    // (the same bytes: the expression at the same offset from the item's start)
    let x = was.ast.expr(e);
    let (lo, hi) = (x.lo - ia.lo + ib.lo, was.ast.expr_hi(e) - ia.lo + ib.lo);
    (0..body.expr_ty.len()).map(|i| body.expr_at(i)).find(|&n| {
        is.ast.has_expr(n) && { let y = is.ast.expr(n); y.lo == lo && is.ast.expr_hi(n) == hi && std::mem::discriminant(&y.kind()) == std::mem::discriminant(&x.kind()) }
    }).map(|n| (now, n.0))
}

/// The hidden type of opaque type `o`, as the check of the fn defining it found it.
pub(super) fn opaque_hidden(u: &Unit, o: DefId) -> Option<TyId> {
    let mut f = u.prog.def(o).parent;
    for _ in 0..8 {
        if f == crate::program::NO_DEF {
            return None;
        }
        if matches!(u.prog.def(f).kind, DefKind::Fn | DefKind::AssocFn) {
            break;
        }
        f = u.prog.def(f).parent;
    }
    if !matches!(u.prog.def(f).kind, DefKind::Fn | DefKind::AssocFn) || !def_is_bound(&u.prog, f) {
        return None;
    }
    u.tcx.typeck(&u.prog, f).hidden_types.iter().find(|(k, _)| **k == o).map(|(_, t)| *t)
}

/// Live sessions (M10): struct `d` with the ADTs whose fields hold it (ty_holds), and theirs: the
/// types whose layout follows `d`'s, and every type a value of `d` can be held in.
pub(super) fn holding_adts(u: &Unit, d: DefId) -> Vec<DefId> {
    holding_any(u, vec![d])
}

/// As `holding_adts`, of every ADT in `s`.
pub(super) fn holding_any(u: &Unit, mut s: Vec<DefId>) -> Vec<DefId> {
    loop {
        let n = s.len();
        for (a, adt) in u.tcx.adts.iter() {
            if !s.contains(a) && adt.variants.iter().any(|v| v.fields.iter().any(|f| ty_holds(u, f.ty, &s, 0))) {
                s.push(*a);
            }
        }
        if s.len() == n {
            return s;
        }
    }
}

/// Live sessions: a struct whose edit may take rustc's layout of its new text, because no running
/// value of it is left (no_live_values) and every user of its layout is rebuilt with the edit
/// (fresh_users): one of the program's own non-generic structs whose fields in the edit's text
/// are no rename of the running ones (one added, removed, retyped or moved: struct_change).
pub(super) fn fresh_layout_struct(u: &Unit, d: DefId, versions: &[(crate::program::FileVersion, Plan)]) -> bool {
    let Some(adt) = u.tcx.adts.get(&d) else { return false };
    if adt.is_enum || adt.n_generics != 0 || u.prog.crates[u.prog.def(d).krate as usize].rustc_laid {
        return false;
    }
    for (v, plan) in versions {
        for &(i, j) in &plan.pairs {
            if u.prog.item_defs.get(&(v.old, i)) != Some(&d) {
                continue;
            }
            let old_pf = &u.prog.files[v.old as usize];
            let (was, now) = (struct_fields(old_pf, &old_pf.ast.items[i as usize]), struct_fields(&v.pf, &v.pf.ast.items[j as usize]));
            return was.len() != now.len() || was.iter().zip(&now).any(|(o, f)| o.1 != f.1 || (o.0 != f.0 && (now.iter().any(|x| x.0 == o.0) || was.iter().any(|x| x.0 == f.0))));
        }
    }
    false
}

/// Why struct `d` takes no new layout in a running program none of whose threads can be listed.
pub(super) fn unread_threads(u: &Unit, d: DefId) -> Option<String> {
    (!u.unentered && !crate::inspect::instrument::lists_program()).then(|| format!("struct `{}` changed its layout, and the threads running here cannot be read to see that none holds a value of it in the old one -- restart the app", def_name(&u.prog, d)))
}

/// Live sessions (M10), for a struct that takes its new layout (fresh_layout_struct; `s`: it and
/// the ADTs holding it, holding_adts): where a running value of it may be, as the restart's reason.
/// A static or thread-local the run knows (placed, or with its place reserved) whose type can hold
/// one; a trait object made from a type that can (its vtable, made this run or by the stored code
/// this run linked: the object may be alive); a static of a crate that can name it (`visible`) whose value was computed from its
/// layout (value_reads_layout: it is not evaluated again).
/// Values behind pointers converted to other types, and frames, are asked apart (raw_builder; the
/// frames at the install). None: no running value of it is left.
/// Code that never ran made no trait object: the makers of its vtables are rebuilt with the edit
/// (rebuild_fresh_users).
pub(super) fn no_live_values(u: &Unit, d: DefId, s: &[DefId], visible: &[bool]) -> Option<String> {
    let name = def_name(&u.prog, d);
    if let Some(why) = unread_threads(u, d) { return Some(why); }
    let h = Handlers::new(u, s);
    let held = |t: TyId| h.reaches(t);
    let mut at: Vec<DefId> = u.statics.keys().chain(u.tls_places.keys()).copied().collect();
    at.sort_unstable_by_key(|s| s.0);
    for st in at {
        if u.tcx.const_ty(&u.prog, st).map_or(true, held) {
            let mut n = st;
            while u.prog.syms.str(u.prog.def(n).name).starts_with("__") && u.prog.def(n).parent != crate::program::NO_DEF {
                n = u.prog.def(n).parent;
            }
            return Some(format!("struct `{}` changed its layout, and `{}` may hold values of it in the old one -- restart the app", name, u.prog.def_path(n)));
        }
    }
    let lowered = if u.unentered { Default::default() } else { stored_vtables(u) };
    if let Some(&(src, _)) = lowered.values().find(|(src, _)| held(*src)) {
        return Some(format!("struct `{}` changed its layout, and the running code made trait objects of {}, which may hold values of it in the old one -- restart the app", name, object_type_name(u, src)));
    }
    // the vtables of code linked from the disk cache or placed from the startup image are not in
    // Unit::vtables: the code each one holds says whose it is (a warm session took a struct's
    // new layout while a trait object the stored code made held a value of it, 11-14)
    if let Some((a, n)) = u.syms.vtable_objs().into_iter().find(|(a, _)| !u.unentered && !lowered.contains_key(a) && stored_vtable_holds(&h, *a)) {
        let of = stored_vtable_type_name(u, a).unwrap_or_else(|| format!("`{}`", vtable_name_types(&n).map_or_else(|| n.clone(), |t| t.0)));
        return Some(format!("struct `{}` changed its layout, and the running code made trait objects of {}, which may hold values of it in the old one -- restart the app", name, of));
    }
    // a static is evaluated once: a value computed from the old layout (`size_of`) stays
    // (in the crates that can name it: `visible`)
    let mut placed: Vec<DefId> = u.statics.keys().copied().filter(|st| visible[u.prog.def(*st).krate as usize]).collect();
    placed.sort_unstable_by_key(|s| s.0);
    if let Some((st, from)) = placed.into_iter().find_map(|st| value_reads_layout(u, st, &[], &h).map(|f| (st, f))) {
        let via = if from == st { String::new() } else { format!(" (through `{}`)", u.prog.def_path(from)) };
        return Some(format!("struct `{}` changed its layout, and the value of `{}` was computed from the old one{} -- restart the app", name, u.prog.def_path(st), via));
    }
    None
}

/// Live sessions (M10): whether the vtable at `a`, one this run did not lower (linked from the
/// disk cache, placed from the startup image), is of a type that can hold a value of one of the
/// ADTs `s` (ty_holds), as the code it holds shows (syms::data_thunks: its entries and its
/// supertraits'): the drop glue's type, a method instance's generic arguments and receiver, a
/// shim's arguments (the closure type of a call through `dyn FnOnce`), and for a closure's body
/// what it captures and its owner's generic arguments. A slot whose identity did not decode says nothing.
pub(super) fn stored_vtable_holds(h: &Handlers, a: u64) -> bool {
    let (u, s) = (h.u, h.held);
    let held = |t: &TyId| ty_holds(u, *t, s, 0);
    let mut thunks = Vec::new();
    crate::syms::data_thunks(u, a, &mut thunks);
    thunks.into_iter().any(|mut sl| {
        let mut owner = false;
        loop {
            match u.fns[sl as usize].key() {
                FnKey::Closure(file, e, p) => {
                    if closure_holds(h, *file, *e, *p) { break true; }
                    owner = true;
                    sl = *p;
                }
                FnKey::Sandbox(p) | FnKey::Plain(p) | FnKey::Ctfe(p) => sl = *p,
                FnKey::Inst(f, args) => break args.iter().any(held) || !owner && u.tcx.fn_sig(&u.prog, *f).is_some_and(|g| g.params(&u.tcx.tys).first().is_some_and(held)),
                FnKey::Glue(k, t) => break *k != crate::jit::GLUE_UNNAMED && held(t),
                FnKey::Shim(sh) => break sh.args.iter().any(held),
            }
        }
    })
}

/// Whether the closure or coroutine body `e` of `file`, in the code of slot `owner`, captures or
/// keeps a value of one of the ADTs `h` asks for (one whose type is not known counts as holding one).
fn closure_holds(h: &Handlers, file: u32, e: u32, owner: u32) -> bool {
    let (u, s) = (h.u, h.held);
    let Some((f, args)) = slot_instance(u, owner) else { return true };
    // (the owner's arguments alone can bring one where no name of one is seen)
    if !h.visible()[u.prog.def(f).krate as usize] { return false; }
    if e & crate::tcx::ASYNC_FN_BODY != 0 {
        let owner = u.tcx.tys.intern(crate::types::TyKind::FnDef(f, u.tcx.tys.mk_list(&args), crate::types::RegionArgsId::EMPTY));
        return coroutine_saved(u, file, e, owner).is_none_or(|v| v.iter().any(|t| ty_holds(u, *t, s, 0)));
    }
    let body = u.tcx.typeck(&u.prog, f);
    body.file != file || !body.closures.contains(&e) || ty_holds(u, body.ty(crate::ast::ExprId(e)), s, 0)
}

/// Live sessions (M10): whether the value of constant or static `c` at `args` was computed from the
/// layout of one of the ADTs `h` asks for: its checked body handles a value of one (`size_of::<S>()`,
/// a value built and read) or uses one's fields (`offset_of!`), or a `const fn` its evaluation
/// ran (its certificate's bodies) does or was instantiated over one. Some: the body that does.
pub(super) fn value_reads_layout(u: &Unit, c: DefId, args: &[TyId], h: &Handlers) -> Option<DefId> {
    let reads = |f: DefId, args: &[TyId]| h.instance(f, args) || u.tcx.typeck(&u.prog, f).field_uses.iter().any(|(ud, _)| h.held.contains(ud));
    if reads(c, args) {
        return Some(c);
    }
    let cert = u.const_certs.get(&(c, args.to_vec()))?;
    cert.keys.iter().find_map(|k| match k {
        FnKey::Inst(f, args) if *f != c && matches!(u.prog.def(*f).kind, DefKind::Fn | DefKind::AssocFn) && def_is_bound(&u.prog, *f) => {
            (args.iter().any(|a| h.reaches(*a)) || reads(*f, args)).then_some(*f)
        }
        _ => None,
    })
}

/// Live sessions: who handles values of the ADTs `held`, also where no type written down shows it.
/// Code reads its types at its instance's arguments: `S::Item` is one of `held` in `f::<Three>`, and
/// a `Keep<Three>` holds one in a field of that type, though neither key names it (`ty_holds`). Code
/// lowered in place of a call has no edge to a slot whose key would. The answers are kept: made for
/// one state of the program.
pub(super) struct Handlers<'a> {
    u: &'a Unit,
    held: &'a [DefId],
    /// per type: whether it reaches one of `held`
    types: std::cell::RefCell<crate::fxhash::HashMap<TyId, bool>>,
    /// per ADT: whether the type of a field, its own or one further in, holds a projection
    projecting: std::cell::RefCell<crate::fxhash::HashMap<DefId, bool>>,
    /// per body: None, it handles one at any arguments; else its types that the arguments decide
    bodies: std::cell::RefCell<crate::fxhash::HashMap<DefId, Option<std::rc::Rc<[TyId]>>>>,
    /// whether any projection yields one (any_yields)
    yielded: std::cell::OnceCell<bool>,
    visible: std::cell::OnceCell<Vec<bool>>,
}

impl<'a> Handlers<'a> {
    pub(super) fn new(u: &'a Unit, held: &'a [DefId]) -> Self {
        Handlers { u, held, types: Default::default(), projecting: Default::default(), bodies: Default::default(), yielded: Default::default(), visible: Default::default() }
    }

    /// Whether a value of the concrete type `t` can hold a value of one of `held`: `ty_holds`, with
    /// its projections and its fields' resolved.
    pub(super) fn reaches(&self, t: TyId) -> bool {
        // past this many types, one that grows with each field: counted as holding one
        const MANY: usize = 1 << 14;
        let known = |t: TyId| self.types.borrow().get(&t).copied();
        if let Some(held) = known(t) {
            return held;
        }
        let (u, tys) = (self.u, &self.u.tcx.tys);
        let mut seen: crate::fxhash::HashSet<TyId> = Default::default();
        let mut work = vec![self.resolved(t)];
        let held = loop {
            let Some(x) = work.pop() else { break false };
            let Some(x) = x else { break true };
            if known(x) == Some(false) || !seen.insert(x) {
                continue;
            }
            if known(x) == Some(true) || seen.len() > MANY || ty_holds(u, x, self.held, 0) {
                break true;
            }
            // (a part is resolved with the whole: alone it may lack its binder)
            ty_parts(u, x, &mut |p| work.push(Some(p)));
            if let crate::types::TyKind::Adt(d, args, _) = *tys.kind(x) {
                if self.projects(d) {
                    work.extend(field_types(u, d).map(|f| self.resolved(tys.subst(f, tys.list(args)))));
                }
            }
        };
        let mut types = self.types.borrow_mut();
        if !held {
            types.extend(seen.into_iter().map(|x| (x, false)));
        }
        types.insert(t, held);
        held
    }

    /// Whether the code of `f` at `args` can handle a value of one of `held`.
    pub(super) fn instance(&self, f: DefId, args: &[TyId]) -> bool {
        self.open_types(f).is_none_or(|open| open.iter().any(|&t| self.reaches(self.u.tcx.tys.subst(t, args))))
    }

    /// Whether the code of `f` (None: glue) can at arguments that name the items `named` (None: it
    /// has none), none of them held: `f` or a fn among them does at any arguments (a closure or a
    /// future names its fn), or a projection, their own or a field's, may yield one.
    fn any_named(&self, f: Option<DefId>, named: Option<&[DefId]>, p: &PoolCode) -> bool {
        let kind = |d: DefId| self.u.prog.def(d).kind;
        let yielded = |open: bool| open && *self.yielded.get_or_init(|| self.any_yields(p));
        let any = |d: DefId| match kind(d) {
            // (a fn of a crate that cannot name one is written with none)
            DefKind::Fn | DefKind::AssocFn => (self.visible()[self.u.prog.def(d).krate as usize] || yielded(true))
                && self.open_types(d).is_none_or(|open| yielded(!open.is_empty())),
            DefKind::Variant => self.held.contains(&self.u.prog.def(d).parent),
            DefKind::ForeignFn => true,
            _ => yielded(self.projects(d)),
        };
        match (f, named) {
            (Some(f), None) if matches!(kind(f), DefKind::Fn | DefKind::AssocFn) => self.instance(f, &[]),
            (Some(f), _) if !matches!(kind(f), DefKind::Fn | DefKind::AssocFn) => true,
            (f, named) => f.is_some_and(any) || named.unwrap_or_default().iter().any(|&d| any(d)),
        }
    }

    /// The crates that can name one of `held`.
    fn visible(&self) -> &[bool] {
        self.visible.get_or_init(|| crates_seeing_edit(&self.u.prog, self.held.iter().map(|d| self.u.prog.def(*d).file)))
    }

    /// Whether some projection resolves to a type holding one: an impl's associated type is written
    /// with it, or may be (one with no type to ask, a default, a source file not read).
    fn any_yields(&self, p: &PoolCode) -> bool {
        let prog = &self.u.prog;
        if !p.impls_known() { return true; }
        let visible = self.visible();
        let written = (0..prog.defs.len() as u32).map(DefId).filter(|&d| prog.def(d).kind == DefKind::AssocTy);
        written.chain(prog.impl_trait_in_trait_data.keys().copied()).any(|d| {
            let def = prog.def(d);
            if !visible[def.krate as usize] || !prog.is_current_version(def.file) { return false; }
            if prog.def(def.parent).kind == DefKind::Trait && !prog.impl_trait_in_trait_data.contains_key(&d) {
                let ast = &prog.files[def.file as usize].ast;
                return ast.as_alias(&ast.item(def.item).kind).is_none_or(|a| a.ty.get().is_some());
            }
            self.u.tcx.type_of(prog, d).map_or(true, |t| ty_holds(self.u, t, self.held, 0))
        })
    }

    /// The installed code without a name that may (PoolCode): `slots` cannot tell of it. What is not
    /// asked within NAMING counts as such.
    pub(super) fn unnamed(&self) -> Vec<u32> {
        PoolCode::new(self.u, self.held).map_or_else(Vec::new, |p| p.unnamed_users(&|f, named| self.any_named(f, named, &p)))
    }

    fn open_types(&self, f: DefId) -> Option<std::rc::Rc<[TyId]>> {
        let known = self.bodies.borrow().get(&f).cloned();
        known.unwrap_or_else(|| {
            let types = body_types(self.u, f);
            let open = (!types.iter().any(|t| ty_holds(self.u, *t, self.held, 0)))
                .then(|| types.into_iter().filter(|t| self.open(*t)).collect());
            self.bodies.borrow_mut().insert(f, open.clone());
            open
        })
    }

    /// The slots whose code can handle a value of one of `held`: by the types of their key, by those
    /// of their body at its arguments, or by code they hold a copy of (hosts_of_unslotted). Not
    /// code in flight only (`removed`: in_flight_only).
    pub(super) fn slots(&self, removed: &[DefId]) -> crate::fxhash::HashSet<u32> {
        let u = self.u;
        let visible = self.visible();
        let handles = |i: u32| match u.fns[i as usize].key() {
            FnKey::Glue(crate::jit::GLUE_UNNAMED, _) => false,
            FnKey::Glue(_, t) => self.reaches(*t),
            FnKey::Shim(sh) => sh.args.iter().any(|a| self.reaches(*a)),
            FnKey::Inst(d, args) => args.iter().any(|a| self.reaches(*a)) || {
                let (f, def) = (&u.fns[i as usize], u.prog.def(*d));
                // (a crate that cannot name one meets it only through an impl its arguments bring)
                matches!(def.kind, DefKind::Fn | DefKind::AssocFn)
                    && (visible[def.krate as usize] || args.iter().any(|a| names_crate(u, *a, visible)))
                    && (f.is_compiled() || f.meta().rir.is_some() || u.has_copies(i) || !u.closures_of_slots([i]).is_empty())
                    && self.instance(*d, args)
            },
            _ => false,
        };
        let copied = copied_handlers(u, self.held, || PoolCode::new(u, self.held).map_or_else(Vec::new, |p| p.hosts_of_unslotted(&|f, named| self.any_named(f, named, &p))));
        (0..u.fns.len() as u32).filter(|&i| handles(i)).chain(copied).filter(|&i| !in_flight_only(u, i, removed)).collect()
    }

    /// None: still under a binder that is not its fn's, so its projections cannot be resolved.
    fn resolved(&self, t: TyId) -> Option<TyId> {
        let (u, tys) = (self.u, &self.u.tcx.tys);
        if !has_alias(u, t) {
            return Some(t);
        }
        // (a signature's type is under the binder of its late-bound regions)
        let t = tys.instantiate_bound_regions(t, |_| crate::types::RegionId::ERASED);
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        (!tys.has_escaping_bound_vars(t)).then(|| u.tcx.try_normalize_erasing_regions(&u.prog, env, t).unwrap_or(t))
    }

    /// Whether what `t` holds may not show in it: a projection, or a field's.
    fn open(&self, t: TyId) -> bool {
        let mut open = has_alias(self.u, t) || matches!(*self.u.tcx.tys.kind(t), crate::types::TyKind::Adt(d, ..) if self.projects(d));
        if !open {
            ty_parts(self.u, t, &mut |p| open = open || self.open(p));
        }
        open
    }

    fn projects(&self, d: DefId) -> bool {
        let known = |d: DefId| self.projecting.borrow().get(&d).copied();
        if let Some(open) = known(d) {
            return open;
        }
        let mut seen: crate::fxhash::HashSet<DefId> = Default::default();
        seen.insert(d);
        let mut work: Vec<TyId> = field_types(self.u, d).collect();
        let open = loop {
            let Some(t) = work.pop() else { break false };
            if has_alias(self.u, t) {
                break true;
            }
            if let crate::types::TyKind::Adt(a, ..) = *self.u.tcx.tys.kind(t) {
                match known(a) {
                    Some(true) => break true,
                    None if seen.insert(a) => work.extend(field_types(self.u, a)),
                    _ => {}
                }
            }
            ty_parts(self.u, t, &mut |p| work.push(p));
        };
        let mut projecting = self.projecting.borrow_mut();
        if !open {
            projecting.extend(seen.into_iter().map(|a| (a, false)));
        }
        projecting.insert(d, open);
        open
    }
}

fn has_alias(u: &Unit, t: TyId) -> bool {
    u.tcx.tys.flags(t).intersects(crate::types::TypeFlags::HAS_ALIAS)
}

/// The declared types of ADT `d`'s fields.
fn field_types(u: &Unit, d: DefId) -> impl Iterator<Item = TyId> + '_ {
    u.tcx.adts.get(&d).into_iter().flat_map(|adt| adt.variants.iter().flat_map(|v| v.fields.iter().map(|f| f.ty)))
}

/// The types `t` is written with, one level in, as ty_holds walks them.
fn ty_parts(u: &Unit, t: TyId, each: &mut dyn FnMut(TyId)) {
    use crate::types::TyKind::*;
    let tys = &u.tcx.tys;
    match tys.kind(t).clone() {
        Adt(_, args, _) | FnDef(_, args, _) | Tuple(args) => tys.list(args).iter().for_each(|a| each(*a)),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => each(x),
        FnPtr(ps, r, _, _) => {
            tys.list(ps).iter().for_each(|a| each(*a));
            each(r);
        }
        Closure(file, expr, c) => {
            [c.parent_args, c.closure_sig_as_fn_ptr_ty, c.tupled_upvars_ty].into_iter().for_each(&mut *each);
            if u.tcx.is_coroutine(t) {
                coroutine_saved(u, file, expr, c.parent_args).into_iter().flatten().for_each(each);
            }
        }
        Dyn(_, args, bounds, ..) => {
            tys.list(args).iter().for_each(|a| each(*a));
            tys.list(bounds).iter().for_each(|b| each(b.1));
        }
        Alias(_, a) => tys.list(a.args).iter().for_each(|a| each(*a)),
        _ => {}
    }
}

/// Whether type `t` names an item of one of the `visible` crates: an impl there can say what a
/// projection of it is.
fn names_crate(u: &Unit, t: TyId, visible: &[bool]) -> bool {
    use crate::types::TyKind::*;
    let mut named = match *u.tcx.tys.kind(t) {
        Adt(d, ..) | FnDef(d, ..) | Dyn(d, ..) | Foreign(d) => visible[u.prog.def(d).krate as usize],
        Closure(file, ..) => visible[u.prog.file_crate[file as usize] as usize],
        _ => false,
    };
    if !named {
        ty_parts(u, t, &mut |p| named = named || names_crate(u, p, visible));
    }
    named
}

/// Every type the code of `f` is lowered with, at its own parameters and once each: its
/// signature's, and its checked body's expressions, patterns, locals, adjustments, and calls,
/// also those a `for`, a `?` or an operator stands for.
fn body_types(u: &Unit, f: DefId) -> Vec<TyId> {
    let body = u.tcx.typeck(&u.prog, f);
    let mut types: Vec<TyId> = body.expr_ty.iter().chain(body.pat_ty.iter()).chain(body.inline_const_types.values()).copied().collect();
    types.extend(body.locals.iter().map(|l| l.ty).chain(body.awaits.iter().map(|a| a.1)).chain([body.ret]));
    if let Some(sig) = u.tcx.fn_sig(&u.prog, f) {
        types.extend(sig.params(&u.tcx.tys).iter().chain([&sig.ret]));
    }
    for a in body.adjustments.values() {
        types.extend(a.operand.iter().chain(a.value.iter()).map(|a| a.target));
    }
    types.extend(body.closure_sigs.values().map(|s| s.liberated));
    types.extend(body.call_traits.values().flat_map(|c| [c.self_ty, c.tupled_args]));
    types.extend(body.for_into.values().chain(body.try_branch.values()).map(|x| x.2));
    let calls = body.res_args.values().copied().chain(body.methods.values().chain(body.binops.values()).map(|m| m.args))
        .chain([&body.ov_index, &body.mutable_index, &body.std_index, &body.for_next, &body.try_from_residual].into_iter().flat_map(|t| t.values().map(|x| x.1)))
        .chain(body.for_into.values().chain(body.try_branch.values()).map(|x| x.1));
    for l in calls {
        types.extend(u.tcx.tys.list(l));
    }
    types.sort_unstable_by_key(|t| t.0);
    types.dedup();
    types
}

/// Live sessions (M10): whether the code of `f` (its signature and its checked body: body_types)
/// can handle a value of one of `s` (ty_holds) at any arguments: it is built for their layouts.
/// Some: the first such type. One its arguments decide: `Handlers`.
pub(super) fn body_holds(u: &Unit, f: DefId, s: &[DefId]) -> Option<TyId> {
    body_types(u, f).into_iter().find(|t| ty_holds(u, *t, s, 0))
}

/// The statics and thread-locals of the running program whose type holds `d` (where a value of
/// it may live), for a note: ` (`A`, `B` hold values of it)`, or empty.
pub(super) fn holders_note(u: &Unit, d: DefId) -> String {
    // (a `thread_local!`'s storage is a static of its expansion: named by the item it declares)
    let named = |mut s: DefId| {
        while u.prog.syms.str(u.prog.def(s).name).starts_with("__") && u.prog.def(s).parent != crate::program::NO_DEF {
            s = u.prog.def(s).parent;
        }
        def_name(&u.prog, s)
    };
    let mut names: Vec<String> = u.statics.keys().chain(u.tls_places.keys()).filter(|&&s| u.tcx.const_ty(&u.prog, s).is_some_and(|t| ty_mentions(u, t, &[d], 0))).map(|&s| named(s)).collect();
    names.sort_unstable();
    names.dedup();
    if names.is_empty() {
        return String::new();
    }
    let more = names.len() > 4;
    names.truncate(4);
    format!(" (`{}`{} hold{} values of it)", names.join("`, `"), if more { " and others" } else { "" }, if names.len() == 1 && !more { "s" } else { "" })
}

/// Where each running variant of `old` is in `fresh`, by name; Err(Some(name)): one is gone,
/// Err(None): they changed their order among themselves.
pub(super) fn running_variants_at(old: &crate::tcx::AdtT, fresh: &crate::tcx::AdtT) -> Result<Vec<usize>, Option<crate::program::Sym>> {
    let mut at = Vec::with_capacity(old.variants.len());
    for vo in &old.variants {
        match fresh.variants.iter().position(|vn| vn.name == vo.name) {
            Some(j) => at.push(j),
            None => return Err(Some(vo.name)),
        }
    }
    if at.windows(2).any(|w| w[0] >= w[1]) {
        return Err(None);
    }
    Ok(at)
}

/// The variant names of enum item `it` (with whether one has an explicit discriminant), or None.
pub(super) fn enum_variant_names<'a>(pf: &'a crate::parser::ParsedFile, it: &crate::ast::Item) -> Option<Vec<(&'a [u8], bool)>> {
    let crate::ast::ItemKind::Enum(r) = &it.kind else { return None };
    Some(pf.ast.list(pf.ast.row(*r).variants).iter().map(|v| (pf.text(v.name).as_bytes(), v.disc.is_some())).collect())
}

/// Live sessions (M10), before the commit of an edit of enum `d` that moves where its running
/// variants are or a discriminant (a variant added before running ones; a discriminant written
/// out): code that ran and read them as numbers -- an `as` cast, `mem::discriminant`,
/// `discriminant_value`, a derived `Hash` (it hashes the discriminant) -- may have kept what
/// it made (a hash table's keys, an index), which the new numbers read differently: the restart
/// rung, naming it. A derived `PartialEq`, `PartialOrd` or `Ord` of the enum compares them only:
/// equal stays equal and the running variants keep their order, by position and by discriminant
/// (enum_edit), and its new text is rebuilt. None: nothing that ran reads them, or the edit keeps them.
pub(super) fn enum_numbers_read(u: &Unit, d: DefId, versions: &[(crate::program::FileVersion, Plan)], visible: &[bool]) -> Option<String> {
    let old = u.tcx.adts.get(&d)?;
    let mut new: Option<Vec<(&[u8], bool)>> = None;
    for (v, plan) in versions {
        for &(i, j) in &plan.pairs {
            if u.prog.item_defs.get(&(v.old, i)) == Some(&d) {
                new = enum_variant_names(&v.pf, &v.pf.ast.items[j as usize]);
            }
        }
    }
    let new = new?;
    // (a running variant gone or out of order: enum_edit's restart at the commit)
    let at: Vec<usize> = old.variants.iter().map(|vo| new.iter().position(|(m, _)| *m == u.prog.syms.str(vo.name).as_bytes())).collect::<Option<_>>()?;
    let positions_move = at.iter().enumerate().any(|(i, &j)| i != j);
    let written = new.iter().any(|v| v.1) || old.variants.iter().any(|v| matches!(v.discr, crate::tcx::VariantDiscr::Explicit(_)));
    if !positions_move && !written {
        return None;
    }
    let name = def_name(&u.prog, d);
    let fieldless = old.variants.iter().all(|v| v.fields.is_empty());
    let prog = &u.prog;
    let is_it = |t: TyId| matches!(u.tcx.tys.kind(t), crate::types::TyKind::Adt(a, _, _) if *a == d);
    // the impl `f` is a method of, when it is a derived one of this enum: its trait's name
    let derived_of_it = |f: DefId| -> Option<&'static str> {
        let imp = prog.def(f).parent;
        if imp == crate::program::NO_DEF || prog.def(imp).kind != DefKind::Impl || !relax_types::lint::is_automatically_derived(prog, imp) {
            return None;
        }
        if !u.tcx.impl_self(&u.prog, imp).is_some_and(|t| is_it(t)) {
            return None;
        }
        let tr = prog.syms.str(prog.def(u.tcx.impl_trait(&u.prog, imp)?).name);
        Some(["PartialEq", "PartialOrd", "Ord", "Hash"].into_iter().find(|k| *k == tr).unwrap_or("other"))
    };
    // `at_it`: the instance's type arguments name the enum
    let reads = |f: DefId, at_it: bool| -> bool {
        let pf = &prog.files[prog.def(f).file as usize];
        let it = pf.ast.item(prog.def(f).item);
        let text = toks(pf, it.lo, it.hi, &[]);
        let cast = fieldless && text.iter().any(|t| *t == b"as");
        let call = text.iter().any(|t| *t == b"discriminant_value" || *t == b"discriminant");
        if !cast && !call {
            return false;
        }
        if !def_is_bound(prog, f) {
            // code an earlier edit replaced: its text is all there is to go by
            return call || text.iter().any(|t| *t == name.as_bytes());
        }
        let body = u.tcx.typeck(prog, f);
        let bpf = &prog.files[body.file as usize];
        (0..body.expr_ty.len()).any(|i| {
            let e = body.expr_at(i);
            match bpf.ast.expr(e).kind() {
                crate::ast::ExprKind::Cast(x, _) => cast && body.has_expr(x) && is_it(body.ty(x)),
                crate::ast::ExprKind::Call(callee, xs) if call => {
                    let named = matches!(body.res.get(&callee.0), Some(relax_types::typeck::Res::Def(c)) if matches!(prog.syms.str(prog.def(*c).name), "discriminant_value" | "discriminant"));
                    named && (at_it || bpf.ast.list(xs).first().is_some_and(|&x| body.has_expr(x) && ty_mentions(u, body.ty(x), &[d], 0)))
                }
                _ => false,
            }
        })
    };
    let moves = if positions_move { "a variant added before running ones moves their positions and discriminants" } else { "a discriminant written out may change" };
    let mut seen: crate::fxhash::HashSet<(DefId, bool)> = Default::default();
    for (i, f) in u.fns.iter().enumerate() {
        let FnKey::Inst(fd, args) = f.key() else { continue };
        if !(f.is_compiled() || f.meta().rir.is_some() || u.has_copies(i as u32)) {
            continue;
        }
        let fd = *fd;
        if !visible.get(prog.def(fd).krate as usize).copied().unwrap_or(true) {
            // the library's `mem::discriminant` at it
            if matches!(prog.syms.str(prog.def(fd).name), "discriminant" | "discriminant_value") && args.iter().any(|t| ty_mentions(u, *t, &[d], 0)) {
                return Some(format!("enum `{}`: {}, and `{}` read them as numbers in the running code: what it made of them may be kept -- restart the app", name, moves, u.prog.def_path(fd)));
            }
            continue;
        }
        let at_it = args.iter().any(|t| ty_mentions(u, *t, &[d], 0));
        if !matches!(prog.def(fd).kind, DefKind::Fn | DefKind::AssocFn) || !seen.insert((fd, at_it)) {
            continue;
        }
        let derived = derived_of_it(fd);
        if derived == Some("Hash") {
            return Some(format!("enum `{}`: {}, and its derived `Hash` (which hashes the discriminant) ran: a hash table may hold the hashes it made -- restart the app", name, moves));
        }
        if matches!(derived, Some("PartialEq" | "PartialOrd" | "Ord")) || !reads(fd, at_it) {
            continue;
        }
        return Some(format!("enum `{}`: {}, and `{}` read them as numbers in the running code: what it made of them may be kept (a hash, an index) -- restart the app", name, moves, u.prog.def_path(fd)));
    }
    // a constant evaluated from them holds the old number
    for i in 0..prog.defs.len() {
        let c = DefId(i as u32);
        let def = prog.def(c);
        if !matches!(def.kind, DefKind::Const | DefKind::AssocConst | DefKind::AnonConst | DefKind::Static) || !visible.get(def.krate as usize).copied().unwrap_or(false) {
            continue;
        }
        let ran = if def.kind == DefKind::Static { u.statics.get(&c).is_some_and(|&a| a != 0) } else { u.tcx.const_was_evaluated(c) };
        if ran && reads(c, false) {
            return Some(format!("enum `{}`: {}, and `{}` was evaluated from them: its value holds the old number -- restart the app", name, moves, u.prog.def_path(c)));
        }
    }
    None
}

/// Whether the text `lo..hi` of `pf` has one of `names` as a word (raw bytes: a skeleton lex's
/// lazily parsed body is one token, its identifiers unlexed; comments and strings count too).
/// Text the file does not hold whole: yes.
pub(super) fn raw_span_mentions(pf: &crate::parser::ParsedFile, lo: u32, hi: u32, names: &[&[u8]]) -> bool {
    let bytes = pf.bytes(lo, hi);
    if bytes.is_empty() && hi > lo { return true; }
    bytes.split(|b| !(*b == b'_' || b.is_ascii_alphanumeric())).any(|w| !w.is_empty() && names.contains(&w))
}

/// item_mentions of a lazily parsed fn: by its raw text (its body may be one skeleton token).
pub(super) fn lazy_item_mentions(prog: &crate::program::Program, d: DefId, names: &[&[u8]]) -> bool {
    let def = prog.def(d);
    let pf = &prog.files[def.file as usize];
    let it = pf.ast.item(def.item);
    raw_span_mentions(pf, it.lo, it.hi, names)
}

pub(super) fn item_mentions(prog: &crate::program::Program, d: DefId, names: &[&[u8]]) -> bool {
    let def = prog.def(d);
    let pf = &prog.files[def.file as usize];
    let it = pf.ast.item(def.item);
    toks(pf, it.lo, it.hi, &[]).iter().any(|t| names.contains(t))
}

/// Promotion reads the value-based qualifs of named consts. Find their readers even when
/// the reader never ran (no lowering slot), or names another const that reads this one.
pub(super) fn const_qualif_readers(u: &Unit, edited: &[DefId], visible: &[bool], changed_bodies: &[DefId]) -> Vec<DefId> {
    use crate::fxhash::HashSet;
    use relax_types::mir::transform::qualifs::ConstQualifsProvider;
    let prog = &u.prog;
    let provider = relax_types::mir::build::driver::BuildProvider { prog, tcx: &u.tcx, memo: Default::default() };
    let mut pending: HashSet<_> = edited.iter().copied().filter(|&d| !provider.mir_const_qualif(d)
        .is_ok_and(|q| !q.has_mut_interior && !q.needs_drop && !q.needs_non_const_drop && !q.not_sync)).collect();
    let mut readers = Vec::new();
    if pending.is_empty() { return readers; }
    let mut seen = pending.clone();
    // Only these changed bodies have their own borrow check before installation.
    if crate::jit::CHECK_FIRST.load(Ordering::Relaxed) {
        seen.extend(changed_bodies.iter().copied().filter(|d| crate::borrowck::event::admit(prog, prog.def(*d).krate)));
    }
    while !pending.is_empty() {
        // An import can rename a macro, and a macro can use a renamed const or macro.
        let mut names = pending.iter().map(|&d| def_name(prog, d).into_bytes()).collect();
        loop {
            names = through_imports(prog, names);
            let before = names.len();
            let refs: Vec<_> = names.iter().map(Vec::as_slice).collect();
            names = through_macros(prog, visible, &refs);
            if names.len() == before { break; }
        }
        let names: HashSet<&[u8]> = names.iter().map(Vec::as_slice).collect();
        let mut next = HashSet::default();
        let mut scanned = 0;
        let mut passed = 0;
        let mut typechecked = 0;
        for (i, def) in prog.defs.iter().enumerate() {
            let d = DefId(i as u32);
            if !visible[def.krate as usize] || !matches!(def.kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::AssocConst)
                || seen.contains(&d) || !prog.is_current_version(def.file) || crate::borrowck::body::CheckedBody::item(prog, d).is_none() { continue; }
            scanned += 1;
            let pf = &prog.files[def.file as usize];
            let it = pf.ast.item(def.item);
            // Ordinary source has to spell the const, an alias or a macro that reaches it.
            // Generated code and items that can inherit a block-local rename need resolution.
            if it.hi <= pf.src_len && !prog.block_owner.contains_key(&def.scope) {
                if let Ok(src) = std::str::from_utf8(pf.bytes(it.lo, it.hi)) {
                    // Rust's whitespace includes the left-to-right and right-to-left marks.
                    let separator = |c: char| c.is_ascii_punctuation() && c != '_' || c.is_whitespace() || matches!(c, '\u{200e}' | '\u{200f}');
                    if !src.split(separator).any(|word| names.contains(word.as_bytes())) { continue; }
                }
                passed += 1;
            }
            typechecked += 1;
            let body = u.tcx.typeck_unstored(prog, d);
            if !body.res.values().chain(body.pat_res.values()).chain(body.fmt_named.values())
                .any(|r| matches!(r, crate::typeck::Res::Def(c) if pending.contains(c))) { continue; }
            seen.insert(d);
            if matches!(def.kind, DefKind::Const | DefKind::AssocConst) { next.insert(d); } else { readers.push(d); }
        }
        trace_count("const_qualif_def_visits", prog.defs.len());
        trace_count("const_qualif_defs_scanned", scanned);
        trace_count("const_qualif_text_passed", passed);
        trace_count("const_qualif_typechecked", typechecked);
        pending = next;
    }
    trace_count("const_qualif_readers", readers.len());
    readers
}

/// Where a mention of a name an edit adds can resolve to the added item.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum NameReach {
    /// anywhere
    Any,
    /// as a member only: a method call (`.name(`, `.name::<`) or a path through a type
    /// (`::name`). An inherent impl's method or associated item: a bare word of that name is a
    /// local or a fn of a module, and `.name` with no call after it a field, never it
    Member,
    /// in a path only, never after a `.` (a method call or a field): an item of a module
    Path,
}

/// Whether token texts `ts` mention one of `names` where it can reach (NameReach).
pub(super) fn mentions_at(ts: &[&[u8]], names: &[(&[u8], NameReach)]) -> bool {
    ts.iter().enumerate().any(|(i, t)| names.iter().any(|&(n, r)| n == *t && match r {
        NameReach::Any => true,
        NameReach::Member => {
            // (`::` may be one token or two)
            let path = i > 0 && (ts[i - 1] == b"::" || ts[i - 1] == b":" && i > 1 && ts[i - 2] == b":");
            let call = ts.get(i + 1).is_some_and(|n| *n == b"(" || *n == b"::" || *n == b":");
            path || i > 0 && ts[i - 1] == b"." && call
        }
        NameReach::Path => i == 0 || ts[i - 1] != b".",
    }))
}

/// item_mentions, where an impl's item also names what its impl's header names: its `Self`
/// (a method's match on `Self` sees its enum's new variants). Each name counts where it can
/// reach (NameReach).
pub(super) fn item_or_impl_mentions(prog: &crate::program::Program, d: DefId, names: &[(&[u8], NameReach)]) -> bool {
    if item_mentions_at(prog, d, names) { return true; }
    let p = prog.def(d).parent;
    if p == crate::program::NO_DEF || prog.def(p).kind != DefKind::Impl { return false; }
    let pf = &prog.files[prog.def(p).file as usize];
    let it = pf.ast.item(prog.def(p).item);
    let hi = pf.src.get(it.lo as usize..it.hi as usize).and_then(|t| t.iter().position(|b| *b == b'{')).map_or(it.hi, |at| it.lo + at as u32);
    mentions_at(&toks(pf, it.lo, hi, &[]), names)
}

/// item_mentions, each name counting where it can reach (NameReach).
pub(super) fn item_mentions_at(prog: &crate::program::Program, d: DefId, names: &[(&[u8], NameReach)]) -> bool {
    let def = prog.def(d);
    let pf = &prog.files[def.file as usize];
    let it = pf.ast.item(def.item);
    mentions_at(&toks(pf, it.lo, it.hi, &[]), names)
}

/// Whether inherent impl `r` (added to a file version at `at`) is of a struct, enum or union the
/// same edit adds beside it: its self type is a one-segment path naming one of them.
pub(super) fn impl_of_added_type(pf: &crate::parser::ParsedFile, r: crate::ast::Row<crate::ast::ImplItem>, at: Result<u32, DefId>, added: &[(u32, Result<u32, DefId>)]) -> bool {
    let na = &pf.ast;
    let crate::ast::Ty::Path(p) = na.ty(na.row(r).self_ty) else { return false };
    let segs = na.segs(p.segs);
    if !p.no_qself() || segs.len() != 1 || at.is_err() { return false; }
    let name = na.seg_name(segs[0]);
    let name = &pf.src[name.lo as usize..name.hi as usize];
    added.iter().any(|&(k, where_)| {
        let it = &na.items[k as usize];
        where_ == at && matches!(it.kind, crate::ast::ItemKind::Struct(_) | crate::ast::ItemKind::Enum(_) | crate::ast::ItemKind::Union(_))
            && &pf.src[it.name.lo as usize..it.name.hi as usize] == name
    })
}

pub(super) fn def_name(prog: &crate::program::Program, d: DefId) -> String {
    prog.syms.str(prog.def(d).name).to_string()
}

/// The checks `makepad check` and the app check at boot run on a type-checked body after its
/// types (check.rs body_errors, in its order): type privacy, then E0004 / E0005 and the binding
/// conflicts of `x @ pat`. For the crates whose errors refuse live edits (borrowck admit); run
/// mode's unsafety errors are typeck's own (type_queries check_body). An internal failure of the
/// pattern analysis reports nothing, as in a check.
pub(super) fn mir_phase_errors(prog: &Program, tcx: &crate::tcx::Tcx, d: DefId) -> Vec<String> {
    if !crate::borrowck::event::admit(prog, prog.def(d).krate) { return Vec::new(); }
    let _quiet = crate::lint::Suppress::new();
    let body = tcx.typeck(prog, d);
    if !body.errors.is_empty() { return body.errors.to_vec(); }
    let privacy = relax_types::privacy_types::check_body(prog, tcx, &body);
    if !privacy.is_empty() { return privacy; }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| relax_types::pattern_analysis::check_body(prog, tcx, &body))) {
        Ok(r) if !r.errors.is_empty() => r.errors.into_iter().chain(r.at_patterns).collect(),
        Ok(r) => r.at_patterns,
        Err(_) => Vec::new(),
    }
}
