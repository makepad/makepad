//! Stored code and values of retired versions: closures, vtables, type queries.

use super::*;

/// A frame's slot runs text the program no longer has (JP-L F2): a fn an edit removed or
/// replaced (its def stays in a version of its file that is no longer current), or a closure or
/// coroutine inside one, up the chain of its parents; a twin as its slot. Or a closure a patch
/// kept on its old code while its parent stays (Unit::kept_old). Such a slot is never checked
/// against the new definitions, so a layout patch cannot know what its frame holds. The answer
/// names the fn and its version, or the patch that kept it. Glue and shims are code of types,
/// not text: None.
pub(crate) fn retired_text(u: &Unit, id: u32) -> Option<String> {
    let mut s = id;
    for _ in 0..64 {
        if s as usize >= u.fns.len() {
            return None;
        }
        if let Some(&(gen, why)) = u.kept_old.get(&s) {
            return Some(format!("in the code patch gen {gen} kept it on ({why})"));
        }
        match &u.fns[s as usize].key {
            FnKey::Inst(d, _) => {
                // (a body-local definition is in its skeleton owner's text: named by it, not opened)
                let d = &d.skeleton();
                if d.0 as usize >= u.prog.defs.len() {
                    return None;
                }
                let file = u.prog.def(*d).file;
                if u.prog.is_current_version(file) {
                    return None;
                }
                let (k, now) = u.prog.version_number(file);
                let path = u.prog.file_paths.get(file as usize).map_or("?", |p| p.rsplit('/').next().unwrap_or(p));
                return Some(format!("in text an edit retired (`{}` of version {k} of {path}; the program's is version {now})", def_name(&u.prog, *d)));
            }
            FnKey::Closure(_, _, parent) => s = *parent,
            FnKey::Sandbox(t) | FnKey::Plain(t) | FnKey::Ctfe(t) => s = *t,
            _ => return None,
        }
    }
    None
}

/// What of retired text a value of type `t` can still run (JP-L T3c, K2 and K3): a closure a
/// patch kept on its old code (Unit::kept_at), or a fn item or closure of a fn the program no
/// longer has (retired_text's binding rule), held by value or behind a pointer, through ADT
/// and closure arguments, captures, tuples, arrays, slices, fn pointers, trait-object and alias
/// arguments. Some: what it is, for the refusal; a type nested past the cap counts as one.
pub(super) fn retired_in(u: &Unit, t: TyId, depth: u32) -> Option<String> {
    retired_hit(u, t, depth).map(|h| h.0)
}

/// How likely a value of closure slot `k` is to exist, as a rank (lower first): its first code
/// came from a call (its parent's code ran and called it), it has code, then by slot.
pub(super) fn closure_rank(u: &Unit, k: u32) -> u64 {
    let f = &u.fns[k as usize];
    ((!f.first_by_call.load(Ordering::Acquire)) as u64) << 33 | ((!f.compiled) as u64) << 32 | k as u64
}

/// retired_in with the rank of what it found (closure_rank; a fn item or an unnamed closure after
/// every named one): a check that finds several says the likeliest.
pub(super) fn retired_hit(u: &Unit, t: TyId, depth: u32) -> Option<(String, u64)> {
    use crate::types::TyKind::*;
    const UNNAMED: u64 = 3 << 32;
    if depth > 16 {
        return Some(("a value nested too deep to read".to_string(), UNNAMED));
    }
    let tys = &u.tcx.tys;
    let any = |l: crate::types::TyList| tys.list(l).iter().find_map(|a| retired_hit(u, *a, depth + 1));
    let gone = |d: DefId| { let d = d.skeleton(); (d.0 as usize) < u.prog.defs.len() && !u.prog.is_current_version(u.prog.def(d).file) };
    match tys.kind(t).clone() {
        Adt(_, args, _) => any(args),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => retired_hit(u, x, depth + 1),
        Tuple(v) => any(v),
        FnPtr(ps, r, _, _) => any(ps).or_else(|| retired_hit(u, r, depth + 1)),
        FnDef(d, args, _) => if gone(d) { Some((format!("`{}`, of text an edit retired", u.prog.def_path(d)), UNNAMED)) } else { any(args) },
        Closure(file, expr, c) => {
            if u.kept_at.contains(&(file, expr)) {
                let kept = u.kept_old.iter().filter(|e| matches!(u.fns[*e.0 as usize].key, FnKey::Closure(f, x, _) if (f, x) == (file, expr))).min_by_key(|e| *e.0);
                return Some(match kept {
                    Some((k, (gen, why))) => (format!("{}, which patch gen {gen} kept on its old code ({why})", slot_shown(u, *k)), closure_rank(u, *k)),
                    None => ("a closure a patch kept on its old code".to_string(), UNNAMED),
                });
            }
            match tys.kind(c.parent_args).clone() {
                FnDef(d, _, _) if gone(d) => {
                    // (a closure has a slot per parent slot that lowered it: the one with code)
                    let slot = u.closures_of_files(&[file]).into_iter().filter(|&k| matches!(u.fns[k as usize].key, FnKey::Closure(f, e, _) if (f, e) == (file, expr))).min_by_key(|&k| (!u.fns[k as usize].compiled, k));
                    return Some(match slot {
                        Some(k) => (format!("{}, of text an edit retired", slot_shown(u, k)), closure_rank(u, k)),
                        None => (format!("a closure of `{}`, of text an edit retired", u.prog.def_path(d)), UNNAMED),
                    });
                }
                FnDef(_, args, _) => if let Some(x) = any(args) { return Some(x) },
                _ => {}
            }
            retired_hit(u, c.tupled_upvars_ty, depth + 1)
        }
        Dyn(_, args, bounds, ..) => any(args).or_else(|| tys.list(bounds).iter().find_map(|b| retired_hit(u, b.1, depth + 1))),
        Alias(_, a) => any(a.args),
        _ => None,
    }
}

/// Slot `s`'s hosts: the slots whose code took its body in, as a copy (`inlined_into`) or as an
/// answer read from it without a copy (`facts`: a callee's nocapture or nounwind answer,
/// Unit::fact_deps). A change of its body builds them again, as their next call needs: a caller's
/// sibling call made on a callee keeping no copy of a frame address would hand a dangling one to
/// a new body that keeps it, and a call made on a callee that cannot unwind has no landing for a
/// new body that panics.
///
/// A host linked from the disk cache or the startup image also stood on the answers of callees
/// this session has not compiled, whose own answers no list here names yet. Such a host is one of
/// `s`'s when `s` is in a file its answers reach (`DepGraph::summary_file_hosts`) and one of its
/// direct nounwind callees is still unbuilt: the chain from it to `s` passes through that callee.
/// Once every direct callee is built or linked, their own lists carry the chain and the file is
/// not asked.
pub(super) fn hosts_of(u: &Unit, s: u32, facts: &crate::fxhash::HashMap<u32, Vec<u32>>) -> Vec<u32> {
    let mut v = u.fns[s as usize].history().inlined_into.clone();
    let coarse = !u.fact_deps.summary_file_hosts.is_empty();
    if facts.get(&s).is_none() && !coarse {
        return v;
    }
    let mut have: crate::fxhash::HashSet<u32> = v.iter().copied().collect();
    if let Some(r) = facts.get(&s) {
        v.extend(r.iter().copied().filter(|&c| have.insert(c)));
    }
    if coarse {
        if let Some(file) = slot_source_file(u, s).and_then(|f| u.prog.file_paths.get(f as usize)) {
            let hosts = u.fact_deps.summary_hosts_for_file(crate::jit::DepGraph::file_path_hash(file));
            v.extend(hosts.iter().copied().filter(|&h| h != s && have.insert(h)));
        }
    }
    v
}

/// The source file slot `s`'s body is in (a twin's: its base's). None: a shim or glue.
fn slot_source_file(u: &Unit, mut s: u32) -> Option<u32> {
    loop {
        if s as usize >= u.fns.len() {
            return None;
        }
        match &u.fns[s as usize].key {
            FnKey::Plain(b) | FnKey::Sandbox(b) | FnKey::Ctfe(b) => s = *b,
            FnKey::Inst(d, _) => return Some(u.prog.def(*d).file),
            FnKey::Closure(file, ..) => return Some(*file),
            _ => return None,
        }
    }
}

/// Per slot, the slots whose build stood on an answer read from its body (`Unit::fact_deps`'
/// nocapture, nounwind and callee-summary lists the other way round; each reader once, in slot
/// order): one pass per patch.
pub(super) fn fact_readers(u: &Unit) -> crate::fxhash::HashMap<u32, Vec<u32>> {
    let mut m: crate::fxhash::HashMap<u32, Vec<u32>> = Default::default();
    for deps in [&u.fact_deps.nocapture, &u.fact_deps.nounwind, &u.fact_deps.ip_summary] {
        for (&caller, deps) in deps {
            for &d in deps {
                m.entry(d).or_default().push(caller);
            }
        }
    }
    for v in m.values_mut() {
        v.sort_unstable();
        v.dedup();
    }
    m
}

/// The code to build again for the closures and async bodies `rebind` pairs (old, new), each old
/// one marked patched first (never inlined again: a build calls it, and its forwarder runs the new
/// version): every slot that inlined one (`inlined_into`: its RIR or code holds a copy) or stood on an
/// answer read from its body (`hosts_of`: the forwarder runs another body), their
/// twins built from their RIR, and theirs in turn -- a slot `rebuilt` already holds included (built
/// before the pairing, it may have taken the copy in again). Not the old closures of the rebuilt
/// parents (rebound: their code is a forwarder; kept: their own old code) nor those parents (their
/// new code lowers the new closures).
pub(super) fn rebound_hosts(u: &Unit, rebind: &[(u32, u32)], rebuilt: &[u32]) -> Vec<u32> {
    let parent = |c: u32| match u.fns[c as usize].key { FnKey::Closure(_, _, p) => Some(p), _ => None };
    let olds: Vec<u32> = u.closures_of_slots(rebuilt.iter().copied()).into_iter().filter(|&c| !lowered_now(u, c)).chain(rebind.iter().map(|x| x.0)).collect();
    let mut seen: crate::fxhash::HashSet<u32> = olds.iter().copied().collect();
    seen.extend(olds.iter().filter_map(|&c| parent(c)));
    for &(o, _) in rebind {
        u.fns[o as usize].patched.store(true, Ordering::Relaxed);
    }
    let mut hosts = Vec::new();
    let mut work: Vec<u32> = rebind.iter().map(|x| x.0).collect();
    let facts = if work.is_empty() { Default::default() } else { fact_readers(u) };
    while let Some(s) = work.pop() {
        let mut deps = hosts_of(u, s, &facts);
        // (a rebound version's own twins are other builds of its old body, not hosts)
        if !rebind.iter().any(|x| x.0 == s) {
            deps.extend(crate::sandbox::twin_of(u, s));
            deps.extend(crate::ctfe_twin::twin_of(u, s));
            deps.extend(u.plain_twin_of(s));
        }
        for d in deps {
            if seen.insert(d) {
                hosts.push(d);
                work.push(d);
            }
        }
    }
    hosts
}

/// K2: frame slot `slot` (a twin as its slot) can still call code of retired text after the
/// install: its key's types (an instance's generic arguments, a closure's owner's, a shim's, a
/// glue's type) hold one (retired_in): a generic `pump::<F>` over a kept closure.
pub(crate) fn over_retired(u: &Unit, slot: u32) -> Option<String> {
    key_types(u, slot).into_iter().find_map(|t| retired_in(u, t, 0))
}

/// The types slot `slot`'s code was built over: an instance's generic arguments (a closure's:
/// its owner's), a shim's, a glue's type; a twin's are its slot's.
pub(super) fn key_types(u: &Unit, slot: u32) -> Vec<TyId> {
    let mut s = slot;
    for _ in 0..64 {
        if s as usize >= u.fns.len() {
            break;
        }
        match &u.fns[s as usize].key {
            FnKey::Inst(_, args) => return args.clone(),
            FnKey::Shim(sh) => return sh.args.clone(),
            FnKey::Glue(_, t) => return vec![*t],
            FnKey::Closure(_, _, parent) => s = *parent,
            FnKey::Sandbox(t) | FnKey::Plain(t) | FnKey::Ctfe(t) => s = *t,
        }
    }
    Vec::new()
}

/// A trait object the running code made of a type in which `ty_hit` finds something (the
/// vtables this run lowered, by their source type), or whose code `slot_hit` finds it in (those
/// linked from the disk cache or placed from the startup image, by the slots they hold: their
/// source type is not kept): the object's type and what was found. `ty_hit` ranks what it finds
/// (lower first, 0: take it): of several lowered vtables the lowest, then by the object's type.
/// Only trait objects that were made count (their vtables' made cells, MadeVtables): one only
/// code that never ran would make holds nothing, so nothing waits for a restart for it.
pub(super) fn stored_in_objects(u: &Unit, ty_hit: &dyn Fn(TyId) -> Option<(String, u64)>, slot_hit: &dyn Fn(u32) -> Option<String>) -> Option<(String, String)> {
    let lowered = u.vtables.snapshot();
    // the source types a trait object of which was made, as any of its traits (an upcast reaches
    // the supertraits' vtables through it): a type ty_hit can hit holds code an edit retires, so
    // every coercion of it sets its vtable's made cell (lower.rs note_made)
    let made_src: crate::fxhash::HashSet<TyId> = lowered.iter().filter(|(_, &a)| u.syms.data_at(a).is_some_and(|s| u.syms.is_made(s))).map(|((src, _), _)| *src).collect();
    let mut best: Option<(u64, String, String)> = None;
    for (src, _) in lowered.keys() {
        if !made_src.contains(src) && may_hold_code(&u.tcx.tys, *src, 0) {
            continue;
        }
        let Some((h, rank)) = ty_hit(*src) else { continue };
        let of = object_type_name(u, *src);
        if best.as_ref().is_none_or(|b| (rank, &of) < (b.0, &b.1)) {
            best = Some((rank, of, h));
        }
        if rank == 0 {
            break;
        }
    }
    if let Some((_, of, h)) = best {
        return Some((of, h));
    }
    let lowered: crate::fxhash::HashSet<u64> = lowered.values().copied().collect();
    let cached = u.syms.vtable_objs();
    let mut made = MadeVtables::default();
    let mut thunks = Vec::new();
    for (a, n) in &cached {
        let a = *a;
        if lowered.contains(&a) || !made.is_made(u, &cached, a) {
            continue;
        }
        thunks.clear();
        crate::syms::data_thunks(u, a, &mut thunks);
        if let Some(h) = thunks.iter().find_map(|&sl| slot_hit(sl)) {
            let of = stored_vtable_type_name(u, a).unwrap_or_else(|| format!("`{}`", vtable_name_types(n).map_or_else(|| n.clone(), |t| t.0)));
            return Some((of, h));
        }
    }
    None
}

/// Whether trait objects with a vtable the disk cache or the startup image linked may exist, by
/// address: its made cell is set (code made one, a twin that can make one was built, or linked
/// data points at it), or a made vtable points at it (a supertrait's, which an upcast reaches), or
/// it has no cell and none points at it (its makers set none: a type that holds no code an edit
/// retires). A vtable only code that never ran would make is not. Asked per patch, per vtable.
#[derive(Default)]
pub(super) struct MadeVtables {
    /// vtable -> the vtables that point at it (made on first need: one pass over them all)
    pub(super) parents: Option<crate::fxhash::HashMap<u64, Vec<u64>>>,
}

impl MadeVtables {
    pub(super) fn is_made(&mut self, u: &Unit, all: &[(u64, String)], a: u64) -> bool {
        self.made_in(u, all, a, 0)
    }

    pub(super) fn made_in(&mut self, u: &Unit, all: &[(u64, String)], a: u64, depth: u32) -> bool {
        let Some(s) = u.syms.data_at(a) else { return true };
        if u.syms.is_made(s) {
            return true;
        }
        let parents = self.parents.get_or_insert_with(|| {
            let mut m: crate::fxhash::HashMap<u64, Vec<u64>> = Default::default();
            let mut sup = Vec::new();
            for (p, _) in all {
                sup.clear();
                crate::syms::vtable_supers(u, *p, &mut sup);
                for &x in &sup {
                    m.entry(x).or_default().push(*p);
                }
            }
            m
        });
        let ps = parents.get(&a).cloned().unwrap_or_default();
        if ps.is_empty() {
            return !u.syms.has_made_cell(s);
        }
        // (a trait's supertraits are few and acyclic: the depth only guards a malformed chain)
        depth < 64 && ps.into_iter().any(|p| self.made_in(u, all, p, depth + 1))
    }
}

/// Whether a value of type `t` can hold code an edit can retire: a closure or a fn item, by the
/// walk retired_hit makes (a type nested past its cap counts). A coercion of such a value to a
/// trait object sets the vtable's made cell (lower.rs note_made); one of any other type sets
/// none, and its trait objects count as made (stored_in_objects).
pub(crate) fn may_hold_code(tys: &crate::types::Types, t: TyId, depth: u32) -> bool {
    use crate::types::TyKind::*;
    if depth > 16 {
        return true;
    }
    let any = |l: crate::types::TyList| tys.list(l).iter().any(|a| may_hold_code(tys, *a, depth + 1));
    match tys.kind(t).clone() {
        Closure(..) | FnDef(..) => true,
        Adt(_, args, _) => any(args),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => may_hold_code(tys, x, depth + 1),
        Tuple(v) => any(v),
        FnPtr(ps, r, _, _) => any(ps) || may_hold_code(tys, r, depth + 1),
        Dyn(_, args, bounds, ..) => any(args) || tys.list(bounds).iter().any(|b| may_hold_code(tys, b.1, depth + 1)),
        Alias(_, a) => any(a.args),
        _ => false,
    }
}

/// K3: a value that can run code of retired text may be stored where no frame shows it, so a
/// layout patch cannot know what that code holds: a trait object made of a type holding one
/// (retired_in; the vtables this run lowered, and those linked from the disk cache or placed from
/// the startup image, by the code they hold), or a retired slot whose address is taken (a fn
/// pointer to a removed fn, a closure coerced to one). Decided before the threads are paused.
pub(super) fn kept_stored(u: &Unit) -> Option<String> {
    let ty_hit = |t: TyId| retired_hit(u, t, 0);
    let slot_hit = |sl: u32| retired_text(u, sl).map(|r| format!("{} {r}", slot_shown(u, sl))).or_else(|| over_retired(u, sl));
    if let Some((of, x)) = stored_in_objects(u, &ty_hit, &slot_hit) {
        return Some(format!("the running code made trait objects of {of}, which hold {x}"));
    }
    let taken = u.code.read().unwrap_or_else(|e| e.into_inner()).taken_slots();
    taken.into_iter().find_map(|sl| retired_text(u, sl).map(|r| format!("the address of {} is taken, and a stored pointer can still run it {r}", slot_shown(u, sl))))
}

/// The def of closure slot `c`'s owning fn: up its parents to the instance (a twin as its slot).
pub(super) fn closure_owner_def(u: &Unit, c: u32) -> Option<DefId> {
    let mut s = c;
    for _ in 0..64 {
        match &u.fns[s as usize].key {
            FnKey::Closure(_, _, p) => s = *p,
            FnKey::Sandbox(t) | FnKey::Plain(t) | FnKey::Ctfe(t) => s = *t,
            // (a body-local definition's owning fn is its skeleton owner)
            FnKey::Inst(d, _) => { let d = d.skeleton(); return ((d.0 as usize) < u.prog.defs.len()).then_some(d) }
            _ => return None,
        }
    }
    None
}

/// Closure slot `c` is what a lowering of its owning fn makes today (JP-L T3c, state A): its key
/// is the file version its owner's def is in, and that version is current. Otherwise its key is
/// an older version: its parent's running code still makes it while no patch has rebuilt the
/// parent since its def moved on (state B: `retarget_file` moved the def, the text is the same),
/// or a patch superseded it (state C: a forwarder to a state-A closure, or a Unit::kept_old
/// entry). The rebind blocks pair state-A closures of a rebuilt parent with its others, and
/// kept_retired is the complement.
pub(crate) fn lowered_now(u: &Unit, c: u32) -> bool {
    let FnKey::Closure(file, _, _) = u.fns[c as usize].key else { return false };
    closure_owner_def(u, c).is_some_and(|d| {
        let now = u.prog.def(d).file;
        now == file && u.prog.is_current_version(now)
    })
}

/// Whether old closure `o` of a rebuilt parent, which the patch did not rebind, is now code of a
/// text the program no longer has while its owning fn stays the program's (Unit::kept_old): the
/// owner's def is bound in a current version, and `o` is not what its lowering makes
/// (lowered_now). An owner the patch removed or replaced: retired_text answers through the
/// owner, no entry.
pub(super) fn kept_retired(u: &Unit, o: u32) -> bool {
    let Some(d) = closure_owner_def(u, o) else { return false };
    def_is_bound(&u.prog, d) && u.prog.is_current_version(u.prog.def(d).file) && !lowered_now(u, o)
}

/// Rebuilt parents a patch left with a compiled old closure and no closure of their current
/// lowering (no closure at all in the new text, or the new lowering not made when the rebind
/// block decided: JP-L T3c correction 4). Read by tests and the hot-failure ledger.
pub(crate) static UNLOWERED_PARENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether `d` is still the program's (bound in its module, or in its impl's or bound trait's
/// item list): an edit that replaced or removed a fn unbinds it, while code in flight keeps its
/// slots. An item an edit dropped from a fn body it changed (an inner struct's impl) is left in
/// the version it came from, and is no longer the program's either.
pub(super) fn def_is_bound(prog: &crate::program::Program, d: DefId) -> bool {
    let def = prog.def(d);
    if !prog.is_current_version(def.file) {
        return false;
    }
    let parent = def.parent;
    if parent != crate::program::NO_DEF && prog.def(parent).kind == DefKind::Impl {
        return prog.impls.get(prog.def(parent).sub as usize).map_or(false, |i| i.items.contains(&d));
    }
    if parent != crate::program::NO_DEF && prog.def(parent).kind == DefKind::Trait {
        return prog.traits.get(prog.def(parent).sub as usize).is_some_and(|v| v.contains(&d)) && def_is_bound(prog, parent);
    }
    prog.mods.get(def.scope as usize).map_or(false, |m| m.values.get(&def.name) == Some(&d) || m.types.get(&def.name) == Some(&d))
}

/// The two types a vtable's data name gives (syms::VTABLE_NAME: `vtable:<type>#<hash>:<dyn
/// type>#<hash>`, jit.rs Unit::vtable), as printed, without their hashes.
pub(super) fn vtable_name_types(name: &str) -> Option<(String, String)> {
    let (t, dy) = crate::syms::vtable_name_parts(name)?;
    let bare = |t: &str| t.rsplit_once('#').map_or(t, |x| x.0).to_string();
    Some((bare(t), bare(dy)))
}

/// "T` as `dyn Tr" from a vtable's data name, for a message's backquotes.
pub(super) fn vtable_types(name: &str) -> String {
    match vtable_name_types(name) {
        Some((t, d)) => format!("{t}` as `{d}"),
        None => name.to_string(),
    }
}

/// A trait object's type as a person reads it in a restart's reason, in the program's own terms:
/// a closure (or async block) by the fn that defines it and where it is, any other type by its
/// path, in backquotes. Another crate's closure or type (std's thread start, an iterator adapter)
/// that holds one of the program's own is named by that one, then by itself: `the closure in
/// `app::main` at src/main.rs:12:24, passed to `std::thread::Builder::spawn_unchecked_``.
pub(super) fn object_type_name(u: &Unit, t: TyId) -> String {
    use crate::types::TyKind::*;
    match u.tcx.tys.kind(t).clone() {
        Closure(file, e, c) => {
            let owner = closure_owner(u, c.parent_args);
            closure_desc(u, file, e, owner.as_ref().map(|(d, args)| (*d, &args[..])), Some(c.tupled_upvars_ty))
        }
        Adt(d, args, _) if !own_def(u, d) => match u.tcx.tys.list(args).iter().find_map(|x| own_part(u, *x, 1)) {
            Some(inner) => format!("{}, inside `{}`", inner, crate::typeck::item_path(&u.prog, &u.tcx, d)),
            None => format!("`{}`", crate::typeck::type_name(&u.prog, &u.tcx, t)),
        },
        _ => format!("`{}`", crate::typeck::type_name(&u.prog, &u.tcx, t)),
    }
}

/// Whether `d` is of the program's own crates (the run's app crates: CrateInfo::validate).
pub(super) fn own_def(u: &Unit, d: DefId) -> bool {
    u.prog.crates.get(u.prog.def(d).krate as usize).is_some_and(|c| c.validate)
}

/// A closure type's defining fn and its instance's generic arguments (its `parent_args`).
pub(super) fn closure_owner(u: &Unit, parent_args: TyId) -> Option<(DefId, Vec<TyId>)> {
    match u.tcx.tys.kind(parent_args) {
        crate::types::TyKind::FnDef(d, args, _) => Some((*d, u.tcx.tys.list(*args).to_vec())),
        _ => None,
    }
}

/// Closure `e` of `file` (`owner` its defining fn with its instance's arguments, `upvars` what
/// it captures) in the program's own terms (object_type_name): a closure of another crate's fn
/// that holds one of the program's is named by that one, then as passed to its fn.
pub(super) fn closure_desc(u: &Unit, file: u32, e: u32, owner: Option<(DefId, &[TyId])>, upvars: Option<TyId>) -> String {
    if let Some((d, args)) = owner.filter(|(d, _)| !own_def(u, *d)) {
        if let Some(inner) = args.iter().copied().chain(upvars).find_map(|x| own_part(u, x, 1)) {
            return format!("{}, passed to `{}`", inner, crate::typeck::item_path(&u.prog, &u.tcx, d));
        }
    }
    closure_name(u, file, e, owner)
}

/// The program's own closure or type `t` is or holds, the outermost first (another crate's
/// wrappers peeled), named as object_type_name names it. None: it holds none.
pub(super) fn own_part(u: &Unit, t: TyId, depth: u32) -> Option<String> {
    use crate::types::TyKind::*;
    if depth > 16 {
        return None;
    }
    let tys = &u.tcx.tys;
    let first = |l: crate::types::TyList| tys.list(l).iter().find_map(|x| own_part(u, *x, depth + 1));
    match tys.kind(t).clone() {
        Closure(file, e, c) => {
            let owner = closure_owner(u, c.parent_args);
            match &owner {
                Some((d, args)) if own_def(u, *d) => Some(closure_name(u, file, e, Some((*d, &args[..])))),
                _ => owner.iter().flat_map(|(_, args)| args.iter().copied()).chain([c.tupled_upvars_ty]).find_map(|x| own_part(u, x, depth + 1)),
            }
        }
        Adt(d, args, _) => {
            if own_def(u, d) {
                Some(format!("`{}`", crate::typeck::type_name(&u.prog, &u.tcx, t)))
            } else {
                first(args)
            }
        }
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => own_part(u, x, depth + 1),
        Tuple(v) => first(v),
        FnDef(_, args, _) => first(args),
        _ => None,
    }
}

/// Closure (or async block) `e` of `file` as a person reads it: `the closure in `f` at
/// src/a.rs:12:9`, `f` its defining fn (with the generic arguments its instance has).
pub(super) fn closure_name(u: &Unit, file: u32, e: u32, owner: Option<(DefId, &[TyId])>) -> String {
    let in_fn = owner.map_or_else(String::new, |(d, args)| {
        let args = if args.is_empty() { String::new() } else { format!("::<{}>", args.iter().map(|a| crate::typeck::type_name(&u.prog, &u.tcx, *a)).collect::<Vec<_>>().join(", ")) };
        format!(" in `{}{}`", crate::typeck::item_path(&u.prog, &u.tcx, d), args)
    });
    // an async fn's body is named by its fn's place
    if e & crate::tcx::ASYNC_FN_BODY != 0 {
        let at = owner.map_or_else(|| "source position unknown".to_string(), |(d, _)| {
            let def = u.prog.def(d);
            u.pos_str(def.file, u.prog.files[def.file as usize].ast.item(def.item).lo)
        });
        return format!("the body{} at {}", in_fn, at);
    }
    let x = u.prog.files.get(file as usize).filter(|f| f.ast.has_expr(crate::ast::ExprId(e))).map(|f| f.ast.expr(crate::ast::ExprId(e)));
    let what = if x.is_some_and(|x| matches!(x.kind(), crate::ast::ExprKind::Async(..))) { "the async block" } else { "the closure" };
    let at = x.map_or_else(|| "source position unknown".to_string(), |x| u.pos_str(file, x.lo));
    format!("{}{} at {}", what, in_fn, at)
}

/// The type of the trait objects of vtable `a` (one this run did not lower) as a person reads it
/// (object_type_name), from the code it holds: its drop glue's type, else a closure's body or a
/// shim over a closure. None when its code does not say (the data name's type then).
pub(super) fn stored_vtable_type_name(u: &Unit, a: u64) -> Option<String> {
    let mut thunks = Vec::new();
    crate::syms::data_thunks(u, a, &mut thunks);
    let keys = || thunks.iter().map(|&s| &u.fns[s as usize].key);
    if let Some(t) = keys().find_map(|k| match k {
        FnKey::Glue(crate::jit::GLUE_DROP, t) => Some(*t),
        _ => None,
    }) {
        return Some(object_type_name(u, t));
    }
    keys().find_map(|k| match k {
        FnKey::Closure(file, e, p) => Some(closure_desc(u, *file, *e, slot_instance(u, *p), None)),
        FnKey::Shim(sh) => sh.args.iter().find(|t| matches!(u.tcx.tys.kind(**t), crate::types::TyKind::Closure(..))).map(|t| object_type_name(u, *t)),
        _ => None,
    })
}

/// A fn of a trait impl that stays (not in `removed`): its impl and the trait's item it implements.
pub(super) fn override_of(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: DefId, removed: &[DefId]) -> Option<(DefId, DefId)> {
    let def = prog.def(d);
    if def.kind != DefKind::AssocFn || def.parent == crate::program::NO_DEF || prog.def(def.parent).kind != DefKind::Impl || !tcx.impl_trait(prog, def.parent).is_some() || removed.contains(&def.parent) {
        return None;
    }
    Some((def.parent, *prog.trait_item_def_id.get(&d)?))
}

/// Slot `s` as a restart's reason names it: a closure (or async block) by the fn that makes it and
/// its place, a library's closure by the program's closure it carries (closure_desc), anything
/// else by its path in backticks. A closure's own name (`{closure#462}@21`) is the JIT's number.
pub(crate) fn slot_shown(u: &Unit, s: u32) -> String {
    match &u.fns[s as usize].key {
        FnKey::Closure(file, e, _) => closure_desc(u, *file, *e, slot_instance(u, s), None),
        _ => format!("`{}`", u.fns[s as usize].name),
    }
}

/// The instance slot `s` is code of (a closure's: its fn's).
pub(super) fn slot_instance(u: &Unit, s: u32) -> Option<(DefId, &[TyId])> {
    let mut k = s;
    for _ in 0..64 {
        match &u.fns[k as usize].key {
            FnKey::Closure(_, _, p) => k = *p,
            FnKey::Inst(d, args) => return Some((*d, args)),
            _ => return None,
        }
    }
    None
}

/// Whether slot `s` is code of a fn that is no longer the program's (`removed` by this edit, or
/// replaced by an earlier one), or a closure an earlier patch superseded (Unit::superseded): code
/// in flight, which keeps its slots and is never rebuilt against the new definitions (its old text
/// need not check against them).
pub(super) fn in_flight_only(u: &Unit, s: u32, removed: &[DefId]) -> bool {
    if u.superseded(s) {
        return true;
    }
    let Some((d, _)) = slot_instance(u, s) else { return false };
    let def = u.prog.def(d);
    if removed.contains(&d) {
        return true;
    }
    // a trait's provided method is its trait's
    if def.parent != crate::program::NO_DEF && u.prog.def(def.parent).kind == DefKind::Trait {
        return removed.contains(&def.parent) || !def_is_bound(&u.prog, d);
    }
    matches!(def.kind, DefKind::Fn | DefKind::AssocFn) && !def_is_bound(&u.prog, d)
}

/// Whether type `t` names an ADT of one of `crates`.
pub(super) fn ty_in_crates(u: &Unit, t: TyId, crates: &[u32], depth: u32) -> bool {
    use crate::types::TyKind::*;
    if depth > 16 {
        return true;
    }
    match u.tcx.tys.kind(t).clone() {
        Adt(d, args, _) => crates.contains(&u.prog.def(d).krate) || u.tcx.tys.list(args).iter().any(|a| ty_in_crates(u, *a, crates, depth + 1)),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => ty_in_crates(u, x, crates, depth + 1),
        Tuple(v) => u.tcx.tys.list(v).iter().any(|a| ty_in_crates(u, *a, crates, depth + 1)),
        Closure(..) | FnDef(..) | Dyn(..) | Alias(..) => true,
        _ => false,
    }
}

/// Whether `key` is an instance of crates no edit touched, so the disk cache's code for it is
/// this session's (its keys hold the crates' fingerprints from the run's start).
pub(super) fn unedited_inst(u: &Unit, key: &FnKey) -> bool {
    match key {
        FnKey::Inst(d, args) => {
            let ed = edited_crates();
            !ed.contains(&u.prog.def(*d).krate) && !args.iter().any(|a| ty_in_crates(u, *a, &ed, 0))
        }
        _ => false,
    }
}

/// Whether type `t` names one of the ADTs `ds` (by value, through references, generics, tuples).
pub(super) fn ty_mentions(u: &Unit, t: TyId, ds: &[DefId], depth: u32) -> bool {
    use crate::types::TyKind::*;
    if depth > 16 {
        return false;
    }
    match u.tcx.tys.kind(t).clone() {
        Adt(d, args, _) => ds.contains(&d) || u.tcx.tys.list(args).iter().any(|a| ty_mentions(u, *a, ds, depth + 1)),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => ty_mentions(u, x, ds, depth + 1),
        Tuple(v) => u.tcx.tys.list(v).iter().any(|a| ty_mentions(u, *a, ds, depth + 1)),
        _ => false,
    }
}

/// The ADTs type `t` names (as ty_mentions walks it).
pub(super) fn ty_adts(u: &Unit, t: TyId, out: &mut Vec<DefId>, depth: u32) {
    use crate::types::TyKind::*;
    if depth > 16 {
        return;
    }
    match u.tcx.tys.kind(t).clone() {
        Adt(d, args, _) => {
            if !out.contains(&d) {
                out.push(d);
            }
            for a in u.tcx.tys.list(args).iter() {
                ty_adts(u, *a, out, depth + 1);
            }
        }
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => ty_adts(u, x, out, depth + 1),
        Tuple(v) => for a in u.tcx.tys.list(v).iter() { ty_adts(u, *a, out, depth + 1) },
        _ => {}
    }
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&UNLOWERED_PARENTS, std::sync::atomic::AtomicU64::new(0));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An edit of a callee builds again every slot that stood on an answer read from it, though
    /// the callee holds no copy record of them: its nounwind answer (a new body that panics
    /// would unwind into a call with no landing) and its nocapture answer, beside the hosts that
    /// inlined it. A host linked from the cache whose answers reach the edited file through a
    /// callee not built this session is among them until that callee's own lists exist.
    #[test]
    fn dep_graph_separates_answer_readers_into_hosts() {
        isolated_test!(dep_graph_separates_answer_readers_into_hosts);
        let (mut u, [a, b, c, d, e, mid, host]) = crate::jit::tests::dep_fixture();
        let facts = fact_readers(&u);
        assert_eq!(hosts_of(&u, c, &facts), [a], "an edit of a nounwind callee builds its caller again");
        assert_eq!(hosts_of(&u, d, &facts), [a], "and an edit of a nocapture callee");
        assert_eq!(hosts_of(&u, b, &facts), [a], "and an edit of an inlined body, once");
        assert!(hosts_of(&u, e, &facts).is_empty(), "a callee that may unwind was assumed nothing of");
        assert!(!facts.contains_key(&b) && !facts.contains_key(&e));
        // both answers of one callee: the reader is named once
        u.fact_deps.record_nocapture(a, [c]);
        assert_eq!(fact_readers(&u).get(&c), Some(&vec![a]));
        // `host` is linked code: it stood on `mid` not unwinding, and `mid` (not built this
        // session) on callees in this file
        let file = crate::jit::DepGraph::file_path_hash(&u.prog.file_paths[slot_source_file(&u, c).unwrap() as usize]);
        u.restore_linked_summary_deps(host, &[mid], &[], &[file]);
        let facts = fact_readers(&u);
        assert_eq!(hosts_of(&u, c, &facts), [a, host], "the linked host is built again while its callee's answers are unknown");
        assert_eq!(hosts_of(&u, mid, &facts), [host], "its direct callee names it exactly");
        // `mid` is built: its own list carries the direct chain, and `host` stays covered by the
        // file backstop (needed for sealed callees, exact-slot cap overflow, and mixed-tier hops).
        u.fact_deps.record_nounwind(mid, [c]);
        let facts = fact_readers(&u);
        assert_eq!(hosts_of(&u, c, &facts), [a, mid, host]);
        assert_eq!(hosts_of(&u, mid, &facts), [host]);
        assert_eq!(hosts_of(&u, e, &facts), [host], "e shares the file covered by host's summary backstop");
        drop(u);
    }
}
