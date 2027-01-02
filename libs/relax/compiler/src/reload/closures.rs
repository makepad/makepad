//! Closure and coroutine pairing across versions, and compiling what a patch reaches.

use super::*;

/// RELOAD' (lead design, round 33): whether the running value an initializer slot made (an
/// executable discriminant, a constant whose value a type uses) may change with this
/// transaction, decided without running it. Its dependencies are
/// the transitive static callee set of its initializer slot -- each slot's direct calls before
/// inlining and the calls, fn values and thunks of its built RIR -- plus the constants a slot's
/// build read (their initializer slots, walked the same way), the statics it addresses and
/// the type arguments of every instance (a field-list edit of one changes what size_of and
/// field offsets fold to). Ok(true): one of them is in `changed`. Err: the set is not exactly
/// computable (an indirect call, a trait's associated constant, a RIR build failure).
pub(super) unsafe fn initializer_deps_changed(up: *mut Unit, root: u32, changed: &[DefId], layout_defs: &[DefId]) -> Result<bool, String> {
    use relax_backend::rir::{CallRef, Callee, Inst};
    let mut todo = vec![root];
    let mut seen: Vec<u32> = Vec::new();
    // the slot each one was reached from: an unknown dependency names the way it was reached
    let mut from: std::collections::HashMap<u32, u32> = Default::default();
    let path = |from: &std::collections::HashMap<u32, u32>, mut s: u32| -> String {
        let u = &*up;
        let mut names = vec![u.fns[s as usize].name().to_string()];
        while let Some(&p) = from.get(&s) {
            if names.len() > 12 { names.push("..".into()); break; }
            names.push(u.fns[p as usize].name().to_string());
            s = p;
        }
        names.reverse();
        names.join(" -> ")
    };
    while let Some(s) = todo.pop() {
        if seen.contains(&s) { continue; }
        seen.push(s);
        let u = &*up;
        let mut k = s;
        let hit = loop {
            match u.fns[k as usize].key() {
                FnKey::Inst(d, args) => break changed.contains(d) || args.iter().any(|t| ty_mentions(u, *t, layout_defs, 0)),
                FnKey::Glue(_, t) => break ty_mentions(u, *t, layout_defs, 0),
                FnKey::Shim(shim) => break shim.args.iter().any(|t| ty_mentions(u, *t, layout_defs, 0)),
                FnKey::Closure(_, _, parent) | FnKey::Sandbox(parent) | FnKey::Plain(parent) | FnKey::Ctfe(parent) => k = *parent,
            }
        };
        if hit { return Ok(true); }
        // a callee that never returns (`-> !`, a panic path) was not entered by an initializer
        // that completed: nothing it reaches is a dependency of the value (an indirect call in
        // core's panic machinery made every edit a restart: relax issue 137). An edit of the
        // callee itself is still one (`hit` above).
        let body = match *u.fns[s as usize].key() { FnKey::Ctfe(base) => base, _ => s };
        if let FnKey::Inst(d, _) = u.fns[body as usize].key() {
            if u.tcx.fn_sig(&u.prog, *d).is_some_and(|sig| matches!(u.tcx.tys.kind(sig.ret), crate::types::TyKind::Never)) {
                continue;
            }
        }
        if u.fns[s as usize].meta().rir.is_none() {
            jit::build_rir(up, s).map_err(|e| format!("`{}`: {}", (&*up).fns[s as usize].name(), e))?;
        }
        let u = &*up;
        let Some(rir) = u.fns[s as usize].meta().rir.clone() else { return Err(format!("`{}` has no RIR", u.fns[s as usize].name())) };
        fn reach(from: &mut std::collections::HashMap<u32, u32>, todo: &mut Vec<u32>, by: u32, c: u32) {
            from.entry(c).or_insert(by);
            todo.push(c);
        }
        for &c in &u.fns[s as usize].meta().calls { reach(&mut from, &mut todo, s, c); }
        for i in rir.blocks.iter().flat_map(|b| b.insts) {
            match i {
                // (SlotAddr is a frame slot of this code, not a fn slot)
                _ if let Some(c) = rir.ops.fn_slot(i) => reach(&mut from, &mut todo, s, c),
                _ if let Some(CallRef { callee: Callee::Indirect(_) | Callee::CIndirect(..), .. }) = rir.ops.as_call(i) => return Err(format!("an indirect call in `{}`, reached as {}", u.fns[s as usize].name(), path(&from, s))),
                Inst::Addr(_, sym) => match u.syms.kind(sym.id) {
                    Some(crate::syms::SymKind::Thunk(c)) => reach(&mut from, &mut todo, s, c),
                    Some(crate::syms::SymKind::Static(d)) if changed.contains(&d) => return Ok(true),
                    _ => {}
                },
                _ => {}
            }
        }
        let read: Vec<DefId> = u.const_readers.lock().unwrap_or_else(|e| e.into_inner()).of_slot(s).to_vec();
        for c in read {
            if changed.contains(&c) { return Ok(true); }
            if u.prog.def(c).kind == DefKind::AssocConst && u.prog.def(u.prog.def(c).parent).kind == DefKind::Trait {
                return Err(format!("`{}` reads a trait's associated constant", u.fns[s as usize].name()));
            }
            let keys: Vec<Vec<TyId>> = u.consts.keys().filter(|(x, _)| *x == c).map(|(_, a)| a.clone()).collect();
            for args in keys { reach(&mut from, &mut todo, s, u.fn_id(FnKey::Inst(c, args))); }
        }
    }
    Ok(false)
}

/// Slots referenced by compiled code (calls and fn values: table words and thunks).
pub(super) fn referenced_slots(relocs: &[relax_backend::rir::RelocAt], out: &mut Vec<u32>) {
    for r in relocs {
        match r.target {
            relax_backend::rir::Reloc::Slot(id) | relax_backend::rir::Reloc::Thunk(id) | relax_backend::rir::Reloc::Call(id) | relax_backend::rir::Reloc::Body(id) => out.push(id),
            _ => {}
        }
    }
}

/// The slots code reaches through the data it refers to: vtables, and initializers holding fns.
pub(super) fn data_slots(u: &Unit, relocs: &[relax_backend::rir::RelocAt], seen: &mut crate::fxhash::HashSet<u32>, out: &mut Vec<u32>) {
    let mut syms = Vec::new();
    for r in relocs {
        let relax_backend::rir::Reloc::Sym(s) = r.target else { continue };
        match u.syms.tier_slot(s.id) {
            Some(slot) => out.push(slot),
            None => syms.push(s),
        }
    }
    crate::syms::initial_thunks_seen(u, syms, true, out, seen);
}

pub(super) type Code = jit::StagedCode;

/// What an old closure's values need of the new closure they are paired with
/// ([`align_closures`] says which that is): its receiver, signature, owner and
/// the layout and ownership of its captures. Coroutines (async blocks and bodies) have none:
/// their suspended states keep the old poll code until coroutine versioning exists.
pub(super) fn closure_shape(u: &Unit, slot: u32) -> Option<(crate::types::ClosureArgs, crate::layout::ClosureStorage)> {
    let (file, ce, parent) = match u.fns[slot as usize].key() {
        FnKey::Closure(f, e, p) => (*f, *e, *p),
        _ => return None,
    };
    if ce & crate::tcx::ASYNC_FN_BODY != 0 || file == u32::MAX {
        return None;
    }
    let body = u.body_of(parent, file)?;
    let ast = &u.prog.files[file as usize].ast;
    if !matches!(ast.expr(crate::ast::ExprId(ce)).kind(), crate::ast::ExprKind::Closure { .. }) {
        return None;
    }
    if !body.has_expr(crate::ast::ExprId(ce)) {
        return None;
    }
    let ty = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), body.ty(crate::ast::ExprId(ce)));
    match u.tcx.tys.kind(ty).clone() {
        crate::types::TyKind::Closure(_, _, args) => {
            Some((args, crate::layout::ClosureStorage::for_codegen(&u.prog, &u.tcx, body, ce)))
        },
        _ => None,
    }
}

/// Why an old closure keeps its old code (the kept and held lines say it).
pub(super) const KEPT_NO_PLACE: &str = "the new text has no closure at its place";

pub(super) const KEPT_SHAPE: &str = "its captures or signature changed";

pub(super) const KEPT_UNMATCHED: &str = "no closure of the new text was matched to it";

pub(super) const KEPT_COUNT: &str = "the edit changed how many closures stand between its unchanged neighbours, so its new version is not known";

pub(super) const KEPT_UNDER_KEPT: &str = "the closure around it keeps its old code";

pub(super) const KEPT_REPEAT: &str = "its text occurs more than once in a block that declares items, where the same text can be other code";

/// The closures of one version of a fn item (its checked body for that file version): each
/// closure expression in ExprId order (source order among siblings), the smallest other closure
/// around it, and its text: its tokens over its whole span, nested closures included, as the
/// item classifier compares them (toks_norm: whitespace, comments and a macro expansion's form
/// do not count); and whether it stands in a block of the fn that declares items (its body
/// block aside), whose names its text may resolve to.
pub(super) struct ClosureTree {
    pub(super) exprs: Vec<u32>,
    pub(super) up: Vec<Option<usize>>,
    pub(super) texts: Vec<Vec<u8>>,
    pub(super) scoped: Vec<bool>,
}

impl ClosureTree {
    pub(super) fn of(u: &Unit, parent: u32, file: u32) -> Option<ClosureTree> {
        let body = u.body_of(parent, file)?;
        let pf = u.prog.files.get(file as usize)?;
        let (mut exprs, mut spans) = (Vec::new(), Vec::new());
        for i in 0..body.expr_ty.len() {
            let e = body.expr_at(i);
            if pf.ast.has_expr(e) {
                let x = pf.ast.expr(e);
                if matches!(x.kind(), crate::ast::ExprKind::Closure { .. }) {
                    exprs.push(e.0);
                    spans.push((x.lo, pf.ast.expr_hi(e)));
                }
            }
        }
        // (equal spans, a macro's: the later expression is the one around, as a closure's node
        // comes after its body's)
        let size = |i: usize| (spans[i].1.saturating_sub(spans[i].0), exprs[i]);
        let up = (0..exprs.len())
            .map(|c| (0..exprs.len()).filter(|&d| size(d) > size(c) && pf.expands_within(spans[c].0, spans[d].0, spans[d].1)).min_by_key(|&d| size(d)))
            .collect();
        let texts = spans.iter().map(|&(lo, hi)| toks_norm(pf, lo, hi, &[]).pop().unwrap_or_default()).collect();
        let blocks = spans.first().map_or_else(Vec::new, |&(at, _)| item_blocks(u, pf, file, at));
        let scoped = spans.iter().map(|&(lo, _)| blocks.iter().any(|&(bl, bh)| pf.expands_within(lo, bl, bh))).collect();
        Some(ClosureTree { exprs, up, texts, scoped })
    }

    pub(super) fn len(&self) -> usize {
        self.exprs.len()
    }

    pub(super) fn children(&self, of: Option<usize>) -> Vec<usize> {
        (0..self.len()).filter(|&i| self.up[i] == of).collect()
    }

    /// The closures inside closure `c`, in order.
    pub(super) fn inside(&self, c: usize) -> Vec<usize> {
        (0..self.len()).filter(|&i| { let mut a = self.up[i]; while let Some(x) = a { if x == c { return true; } a = self.up[x]; } false }).collect()
    }
}

/// The spans of the blocks that declare items in the fn item around byte `at` of file `file`
/// (its parse's index of them: Program::body_blocks), the fn's body block left out: its items
/// are in scope for every closure of the fn. Outside a fn body (a const's), every such block
/// of the file.
pub(super) fn item_blocks(u: &Unit, pf: &crate::parser::ParsedFile, file: u32, at: u32) -> Vec<(u32, u32)> {
    let Some(index) = u.prog.body_blocks(file).filter(|b| !b.is_empty()) else { return Vec::new() };
    let span = |b: crate::ast::BlockId| { let k = pf.ast.block(b); (k.lo, k.hi) };
    // the innermost fn body around `at`
    let body = pf.ast.items.iter()
        .filter_map(|it| match &it.kind { crate::ast::ItemKind::Fn(_, body, _) => body.get(), _ => None })
        .map(|b| (b, span(b)))
        .filter(|&(_, (lo, hi))| pf.expands_within(at, lo, hi))
        .min_by_key(|&(_, (lo, hi))| hi - lo);
    let Some((body, _)) = body else {
        return index.iter().filter(|(_, (items, _))| !items.is_empty()).map(|(&b, _)| span(crate::ast::BlockId(b))).collect();
    };
    let mut out = Vec::new();
    let mut todo: Vec<crate::ast::BlockId> = index.get(&body.0).map_or_else(Vec::new, |x| x.1.clone());
    while let Some(b) = todo.pop() {
        if let Some((items, below)) = index.get(&b.0) {
            if !items.is_empty() {
                out.push(span(b));
            }
            todo.extend(below.iter().copied());
        }
    }
    out
}

/// Which closure of the new version of a fn item each closure of an old version is (an index
/// into `new`), or why none is. Syntax only; the caller checks each pair's shape
/// ([`closure_shape`]). Per group of siblings (the closures with the same closure around them),
/// from the top level down:
/// - the same text pairs, at any place: the k-th old closure of a text with the k-th new one,
///   and the closures inside a pair with the ones at the same place inside it (the same text);
/// - then the rest by place: between the same two paired neighbours (or a group's start or
///   end), an equal number of old and new closures pair in order (their bodies changed), and
///   their own siblings are aligned the same way; a changed number keeps every old closure
///   there (which one became which is not known);
/// - a text that occurs more than once among the siblings on either side, one of them in a
///   block that declares items, pairs neither way: the same text there and elsewhere can be other
///   code (a name the block's items bind), so its closures are kept;
/// - a closure inside a kept one is kept.
pub(super) fn align_closures(old: &ClosureTree, new: &ClosureTree) -> Vec<Result<usize, &'static str>> {
    let mut out = vec![Err(KEPT_UNDER_KEPT); old.len()];
    let mut groups: Vec<(Option<usize>, Option<usize>)> = vec![(None, None)];
    while let Some((po, pn)) = groups.pop() {
        let (os, ns) = (old.children(po), new.children(pn));
        // a repeated text with one of its closures in a block that declares items
        let ambiguous = |t: &[u8]| {
            let (o, n) = (os.iter().filter(|&&x| old.texts[x] == t), ns.iter().filter(|&&x| new.texts[x] == t));
            (o.clone().count() > 1 || n.clone().count() > 1) && (o.clone().any(|&x| old.scoped[x]) || n.clone().any(|&x| new.scoped[x]))
        };
        let skip_old: Vec<bool> = os.iter().map(|&o| ambiguous(&old.texts[o])).collect();
        let skip_new: Vec<bool> = ns.iter().map(|&n| ambiguous(&new.texts[n])).collect();
        // the same text: the old one at position i to the new one at position pair[i]
        let mut pair: Vec<Option<usize>> = vec![None; os.len()];
        let mut taken: Vec<Option<usize>> = vec![None; ns.len()];
        for (i, &o) in os.iter().enumerate() {
            if skip_old[i] {
                out[o] = Err(KEPT_REPEAT);
                continue;
            }
            let k = os[..i].iter().filter(|&&x| old.texts[x] == old.texts[o]).count();
            if let Some(j) = (0..ns.len()).filter(|&j| new.texts[ns[j]] == old.texts[o]).nth(k) {
                pair[i] = Some(j);
                taken[j] = Some(i);
                out[o] = Ok(ns[j]);
                for (a, b) in old.inside(o).into_iter().zip(new.inside(ns[j])) {
                    out[a] = Ok(b);
                }
            }
        }
        // the rest by place: a gap is named by the paired old closures around it
        let gap_old = |i: usize| ((0..i).rev().find(|&k| pair[k].is_some()), (i + 1..os.len()).find(|&k| pair[k].is_some()));
        let gap_new = |j: usize| ((0..j).rev().find_map(|k| taken[k]), (j + 1..ns.len()).find_map(|k| taken[k]));
        let mut gaps: Vec<((Option<usize>, Option<usize>), Vec<usize>, Vec<usize>)> = Vec::new();
        for i in (0..os.len()).filter(|&i| pair[i].is_none() && !skip_old[i]) {
            let g = gap_old(i);
            match gaps.iter_mut().find(|x| x.0 == g) {
                Some(x) => x.1.push(os[i]),
                None => gaps.push((g, vec![os[i]], Vec::new())),
            }
        }
        for j in (0..ns.len()).filter(|&j| taken[j].is_none() && !skip_new[j]) {
            let g = gap_new(j);
            if let Some(x) = gaps.iter_mut().find(|x| x.0 == g) {
                x.2.push(ns[j]);
            }
        }
        for (_, olds, news) in gaps {
            if olds.len() == news.len() {
                for (a, b) in olds.into_iter().zip(news) {
                    out[a] = Ok(b);
                    groups.push((Some(a), Some(b)));
                }
            } else {
                for a in olds {
                    out[a] = Err(if news.is_empty() { KEPT_NO_PLACE } else { KEPT_COUNT });
                }
            }
        }
    }
    out
}

/// The versions of closure `slot`'s lineage that run its code: itself, the lineage's cell when
/// it jumps to `slot`, and the older versions that jump to that cell. A box made under any of
/// them runs `slot`'s code.
pub(super) fn lineage_of(u: &Unit, slot: u32) -> Vec<u32> {
    let FnKey::Closure(_, _, parent) = *u.fns[slot as usize].key() else { return vec![slot] };
    let sibs = u.closures_of_slots([parent]);
    let cells: Vec<u32> = sibs.iter().copied().filter(|&c| u.forward_of(c) == Some((slot, true))).collect();
    let mut v = vec![slot];
    v.extend(cells.iter().copied());
    v.extend(sibs.iter().copied().filter(|&c| matches!(u.forward_of(c), Some((t, false)) if cells.contains(&t))));
    v
}

/// The line of an old closure that keeps its code (`why` its new version does not take over).
/// When a trait object was made of a value holding it (a boxed handler or callback, a spawned
/// thread's entry), values of it may be stored and run the old code: the edit waits for a restart
/// for it ([`HELD`]: the restart is offered and `session view` lists it). A closure only called
/// in its parent's frame is not run again once its parent's new code runs: that line only says so.
pub(super) fn kept_closure_line(u: &Unit, slot: u32, why: &str) -> String {
    held_closure_line(u, slot, why).unwrap_or_else(|| match *u.fns[slot as usize].key() {
        FnKey::Closure(..) => format!("kept: closure {}{} keeps its old code where it runs on ({why})", u.fns[slot as usize].name(), closure_at(u, slot)),
        _ => format!("kept: closure {} keeps its old code ({why})", u.fns[slot as usize].name()),
    })
}

/// The [`HELD`] line of an old closure that keeps its code (`why`), when trait objects of a value
/// holding it were made (stored values of it may run the old code); None when none was.
pub(super) fn held_closure_line(u: &Unit, slot: u32, why: &str) -> Option<String> {
    let FnKey::Closure(_, _, parent) = *u.fns[slot as usize].key() else { return None };
    let at = closure_at(u, slot);
    // (by the trait objects made: of the source types of the vtables this run lowered, and by the
    // code those linked from the cache or the startup image hold, a warm session's; of every
    // version of its lineage that runs its code, as a box made under any of them does)
    let versions: Vec<(u32, (u32, u32))> = lineage_of(u, slot).into_iter().filter_map(|v| match *u.fns[v as usize].key() {
        FnKey::Closure(f, e, _) => Some((v, (f, e))),
        _ => None,
    }).collect();
    let ty_hit = |t: TyId| versions.iter().any(|x| holds_closure(&u.tcx.tys, t, x.1)).then(|| (String::new(), 0));
    let slot_hit = |sl: u32| (versions.iter().any(|x| x.0 == sl) || key_types(u, sl).into_iter().any(|t| versions.iter().any(|x| holds_closure(&u.tcx.tys, t, x.1)))).then(String::new);
    stored_in_objects(u, &ty_hit, &slot_hit).map(|_| format!("{HELD}stored values of a closure of `{}` ({}{at}) keep its old code ({why})", u.fns[parent as usize].name(), u.fns[slot as usize].name()))
}

/// " at <path>:<line>:<col> in `<fn>`": where closure `slot` is written (in the text it was
/// lowered from: for a kept one, the text before the edit) and the fn it is a closure of, so a
/// line that names it by its key (`{closure#<expr>}@<slot>`) can be read without the session.
/// "" for a coroutine body or a text without the expression.
pub(super) fn closure_at(u: &Unit, slot: u32) -> String {
    let FnKey::Closure(file, ce, parent) = *u.fns[slot as usize].key() else { return String::new() };
    let (Some(pf), Some(path)) = (u.prog.files.get(file as usize), u.prog.file_paths.get(file as usize)) else { return String::new() };
    if ce & crate::tcx::ASYNC_FN_BODY != 0 || !pf.ast.has_expr(crate::ast::ExprId(ce)) {
        return String::new();
    }
    let (l, c) = pf.line_col(pf.ast.expr(crate::ast::ExprId(ce)).lo);
    format!(" at {path}:{l}:{c} in `{}`", u.fns[parent as usize].name())
}

/// The kept closures with no trait object made when the last patch was decided (Unit::kept_old
/// without a HELD line), with why each is kept: an old frame, or kept code, can still make one
/// (`late_held` says them then).
pub(super) static LATE: std::sync::Mutex<Vec<(u32, &'static str)>> = std::sync::Mutex::new(Vec::new());

/// LATE holds some: a vtable's first trait object (lower.rs note_made) asks the live loop to look.
pub(super) static LATE_WATCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A vtable's first trait object was made while LATE_WATCH was set.
pub(super) static LATE_MADE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A vtable's first trait object (lower.rs rt_made_late, once per vtable): after a patch that
/// kept closures with no trait object made, the live loop looks at them. Atomics and a wake; a
/// real-time thread only marks it (the wake takes a lock on macOS), and the loop's next wake
/// looks. Cannot panic (a leaf runtime entry calls it).
pub(crate) fn made_late() {
    if LATE_WATCH.load(Ordering::Acquire) {
        LATE_MADE.store(true, Ordering::Release);
        if !crate::jit::realtime_thread_entry() {
            watch_events::kick();
        }
    }
}

/// After a patch transaction: the kept closures that wait for a trait object of theirs (LATE).
/// One held check per kept closure.
pub(super) fn note_late(u: &Unit) {
    let mut late: Vec<(u32, &'static str)> = u.kept_old.iter().map(|(&o, e)| (o, e.1)).filter(|&(o, why)| {
        !matches!(u.forward_of(o), Some((t, true)) if t != o) && held_closure_line(u, o, why).is_none()
    }).collect();
    late.sort_unstable();
    let mut cur = LATE.lock().unwrap_or_else(|e| e.into_inner());
    LATE_WATCH.store(!late.is_empty(), Ordering::Release);
    *cur = late;
}

/// The kept closures of LATE a trait object of which was made since their patch (by an old frame,
/// or kept code): their HELD lines with their files, each said once. Nothing unless a vtable's
/// first trait object was made since the last look.
pub(crate) unsafe fn late_held(up: *mut Unit) -> Vec<(String, String)> {
    if !LATE_MADE.swap(false, Ordering::AcqRel) {
        return Vec::new();
    }
    crate::owner::call(crate::owner::Class::Program, || {
        let u = &*up;
        let mut late = LATE.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        late.retain(|&(o, why)| match held_closure_line(u, o, why) {
            Some(l) => {
                let path = match *u.fns[o as usize].key() { FnKey::Closure(f, _, _) => u.prog.file_paths.get(f as usize).cloned().unwrap_or_default(), _ => String::new() };
                out.push((path, l));
                false
            }
            None => true,
        });
        LATE_WATCH.store(!late.is_empty(), Ordering::Release);
        out
    })
}

/// Whether a value of type `t` holds a value of closure `at` (its file and expression): the
/// closure itself, or a field, element or capture of `t` that holds it.
pub(super) fn holds_closure(tys: &crate::types::Types, t: TyId, at: (u32, u32)) -> bool {
    use crate::types::TyKind;
    match *tys.kind(t) {
        TyKind::Closure(file, ce, args) => (file, ce) == at || holds_closure(tys, args.tupled_upvars_ty, at),
        TyKind::Tuple(v) | TyKind::Adt(_, v, _) => tys.list(v).iter().any(|&x| holds_closure(tys, x, at)),
        TyKind::Array(e, _) | TyKind::Slice(e) => holds_closure(tys, e, at),
        _ => false,
    }
}

pub(super) unsafe fn compile_guarded(up: *mut Unit, id: u32) -> Result<Code, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| jit::compile_fn_with_features(up, id))) {
        Ok(r) => r.map(|(code, map, relocs, features)| (code, map, relocs, Some(features))),
        Err(p) => {
            let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".to_string());
            if p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() {
                std::panic::resume_unwind(p);
            }
            let u = &mut *up;
            u.fns[id as usize].set_building(false);
            Err(format!("internal compiler error in {}: {} -- Relax bug, report it", u.fns[id as usize].name(), msg))
        }
    }
}

/// A run-time module's load: compiles `roots` (its wrappers), the module code they reach and the
/// program functions that code calls directly, returning newly built code for install. Cached
/// twins are installed as their first call would install them. The program's own functions
/// beyond those compile as they always do (lazily, or already built): following them, or the
/// slots other threads create meanwhile, made a load during a cold start compile the starting
/// app's whole graph (17,317 slots, 1.6 s seen). Err: errors in functions `mine` claims; errors
/// in others are returned with them as their first call would report them. Called on the owner thread.
/// `own`: the module's functions (its twins and wrappers, or a trusted module's own code), whose
/// callees are followed.
pub(crate) unsafe fn compile_reachable(up: *mut Unit, roots: Vec<u32>, mine: &dyn Fn(&Unit, u32) -> bool, own: &dyn Fn(&Unit, u32) -> bool) -> Result<Vec<(u32, Result<Code, String>)>, Vec<String>> {
    compile_reachable_in(up, roots, Vec::new(), mine, PRECOMPILE_MAX * 4, Some(own), None, &mut jit::PatchFronts::new())
}

pub(crate) unsafe fn compile_reachable_from(up: *mut Unit, roots: Vec<u32>, seeds: Vec<u32>, mine: &dyn Fn(&Unit, u32) -> bool, cap: usize, n0: usize, fronts: &mut jit::PatchFronts) -> Result<Vec<(u32, Result<Code, String>)>, Vec<String>> {
    compile_reachable_in(up, roots, seeds, mine, cap, None, Some(n0), fronts)
}

/// As compile_reachable, also following the relocations of code built already (`seeds`), and
/// compiling at most `cap` functions. Works in waves: each wave's host functions build off the unit
/// for their back ends (jit::compile_batch_direct_o3); twins build on it. `fronts`: the edit's or the
/// load's, for all its batches. Reload supplies `n0` to follow only newly created slots; module loads have no such limit.
pub(super) unsafe fn compile_reachable_in(up: *mut Unit, roots: Vec<u32>, seeds: Vec<u32>, mine: &dyn Fn(&Unit, u32) -> bool, cap: usize, module: Option<&dyn Fn(&Unit, u32) -> bool>, n0: Option<usize>, fronts: &mut jit::PatchFronts) -> Result<Vec<(u32, Result<Code, String>)>, Vec<String>> {
    let mut out: Vec<(u32, Result<Code, String>)> = Vec::new();
    let mut seen: std::collections::HashSet<u32> = seeds.into_iter().collect();
    let mut frontier: Vec<u32> = roots;
    let mut data = crate::fxhash::HashSet::default();
    let mut errs = Vec::new();
    let threads = crate::unit_cache::frontend_workers();
    loop {
        let mut wave: Vec<u32> = Vec::new();
        for id in frontier.drain(..) {
            if !seen.insert(id) || n0.map_or(false, |n| (id as usize) < n) {
                continue;
            }
            let f = &(&*up).fns[id as usize];
            if f.is_compiled() || f.is_building() || f.is_inflight(std::sync::atomic::Ordering::Acquire) || matches!(*f.key(), FnKey::Ctfe(_)) || crate::sandbox::is_sandboxed_slot(&*up, id) {
                continue;
            }
            wave.push(id);
        }
        if wave.is_empty() {
            break;
        }
        if out.len() + wave.len() > cap {
            // (the edit's own new code is built whatever the bound: none of it waits for a call)
            let mut room = cap.saturating_sub(out.len());
            wave.retain(|&id| {
                let fits = room > 0;
                room = room.saturating_sub(1);
                fits || module.is_none() && mine(&*up, id)
            });
            if wave.is_empty() {
                break;
            }
        }
        // twins and module wrappers build under the lock (a twin's transform places sandbox
        // data; a wrapper's calls are redirected to twins), the rest off it
        let (twins, host): (Vec<u32>, Vec<u32>) = wave.into_iter().partition(|id| under_lock(&*up, *id));
        // code of crates no edit touched (std's monomorphisations a new derive reaches): from the
        // disk cache when it has them (its keys hold the crates' fingerprints from the run's
        // start, so an edited crate's code is never taken from it)
        let mut built: Vec<(u32, Result<Code, String>)> = Vec::new();
        let mut to_compile: Vec<u32> = Vec::new();
        for id in host {
            let cacheable = {
                let u = &*up;
                unedited_inst(u, u.fns[id as usize].key())
            };
            if let (true, Some(own)) = (cacheable, module) {
                // (as its first call would link it: with its tier and what it inlined)
                if let Some(refs) = jit::ready_first(up, id) {
                    jit::count_cache_ahead();
                    if own(&*up, id) { frontier.extend(refs); }
                } else {
                    to_compile.push(id);
                }
                continue;
            }
            match if cacheable { jit::cache_lookup(up, id) } else { None } {
                Some(c) => {
                    jit::count_cache_ahead();
                    built.push((id, Ok((c.0, c.1, c.2, None))));
                }
                None => to_compile.push(id),
            }
        }
        built.extend(jit::compile_batch_direct_o3(up, &to_compile, threads, fronts));
        for id in twins {
            // a module load's twin of code no edit touched comes from the disk cache when it
            // has it (an earlier run's build under this domain's policy), installed as its first
            // call would install it and followed as a built one is
            let cached = module.is_some() && {
                let u = &*up;
                match *u.fns[id as usize].key() {
                    FnKey::Sandbox(b) if (b as usize) < u.fns.len() => edited_crates().is_empty() || unedited_inst(u, u.fns[b as usize].key()),
                    _ => false,
                }
            };
            if cached {
                if let Some(refs) = jit::ready_first(up, id) {
                    jit::count_cache_ahead();
                    frontier.extend(refs);
                    continue;
                }
            }
            let r = compile_guarded(up, id);
            built.push((id, r));
        }
        if module.is_some() {
            frontier.extend(crate::sandbox::take_linked_refs(&*up));
        }
        for (id, r) in built {
            if matches!(*(&*up).fns[id as usize].key(), FnKey::Sandbox(_)) {
                frontier.extend(crate::sandbox::extra_refs(&*up, id));
                frontier.extend(crate::sandbox::extra_refs(&*up, u32::MAX));
            }
            // a module's load stops at the program functions its code calls
            let follow = module.map_or(true, |own| own(&*up, id));
            match &r {
                Ok(c) if follow => {
                    referenced_slots(&c.2, &mut frontier);
                    if module.is_none() { data_slots(&*up, &c.2, &mut data, &mut frontier); }
                }
                Ok(_) => {}
                Err(e) if mine(&*up, id) => errs.push(format!("{}: {}", (&*up).fns[id as usize].name(), e)),
                Err(_) => {}
            }
            out.push((id, r));
        }
        if !errs.is_empty() || module.is_some() && out.len() >= cap {
            break;
        }
    }
    if errs.is_empty() {
        Ok(out)
    } else {
        Err(errs)
    }
}

/// A sandboxed module's own functions: its twins and wrappers.
pub(crate) fn module_own(u: &Unit, id: u32) -> bool {
    !matches!(*u.fns[id as usize].key(), FnKey::Ctfe(_)) && under_lock(u, id)
}

/// Slots whose build must stay on the owner thread: sandbox/CTFE twins and module wrappers.
pub(super) fn under_lock(u: &Unit, id: u32) -> bool {
    match u.fns[id as usize].key() {
        FnKey::Sandbox(_) | FnKey::Ctfe(_) => true,
        FnKey::Inst(d, _) => crate::sandbox::is_wrapper_crate(u, u.prog.def(*d).krate),
        _ => false,
    }
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&LATE, std::sync::Mutex::new(Vec::new()));
    reset(&LATE_WATCH, std::sync::atomic::AtomicBool::new(false));
    reset(&LATE_MADE, std::sync::atomic::AtomicBool::new(false));
}
