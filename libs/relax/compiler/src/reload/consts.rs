//! What reads a changed const or static: types, const contexts, initializers.

use super::*;

// Lead decision 51: classify both versions using the definition collector's
// owners (rustc_resolve/src/def_collector.rs:423-448 @8d1a764). Even unchanged inline
// constants in a changed body require full invalidation; do not compare tokens.
pub(super) fn ctfe_relevant_bodies(prog: &Program, file: u32, changed: &[DefId]) -> bool {
    for &index in prog.defs_in_file(file) {
        let def = DefId(index);
        if !changed_body_owner(prog, def, changed) { continue; }
        match prog.def(def).kind {
            DefKind::Const | DefKind::AssocConst | DefKind::Static => return true,
            DefKind::AnonConst | DefKind::OpaqueTy => {
                if prog.def_node(def).is_some_and(|(owner_file, _)| owner_file == file) { return true; }
            }
            _ => {},
        }
    }
    for &owner in changed {
        if prog.opaque_types_defined_by.get(&owner).is_some_and(|defs| !defs.is_empty()) { return true; }
        // a lazily parsed body's constants are body-local (its definitions, opened here: the
        // edit's own body)
        if prog.fn_is_lazy(owner) && prog.def(owner).file == file
            && relax_front::def_collector::ensure_body_defs(prog, owner).is_ok_and(|b| b.file == file && b.defs.iter().any(|d| d.kind == DefKind::AnonConst)) { return true; }
    }
    false
}

/// An edited initializer already made the value of `d` or a static inside it (a `thread_local!` key's).
pub(super) fn initializer_restart(u: &Unit, versions: &[(crate::program::FileVersion, Plan)], d: DefId) -> Option<String> {
    let s = u.statics.keys().chain(u.tls_places.keys()).copied().find(|&s| changed_body_owner(&u.prog, s, &[d]))?;
    Some(format!("{}the initializer of `{}` changed, and `{}` already holds the value the old one made (an initializer runs once) -- restart the app", new_pos(u, versions, d), def_name(&u.prog, d), def_name(&u.prog, s)))
}

/// Every constant-evaluated context that reads one of `hit` by name, directly or through the consts
/// and const fns it names (`const_contexts_reading`, so aliases and macro text count). None: it
/// cannot say. Same-named items count: a false restart, never stale code.
pub(super) fn consts_read_through(prog: &Program, hit: &[DefId]) -> Option<crate::fxhash::HashSet<DefId>> {
    let mut found = crate::fxhash::HashSet::default();
    let mut next = hit.to_vec();
    while !next.is_empty() {
        let reads = const_contexts_reading(prog, &next)?;
        next = reads.into_iter().filter(|d| found.insert(*d) && matches!(prog.def(*d).kind, DefKind::Const | DefKind::AssocConst | DefKind::Fn | DefKind::AssocFn)).collect();
    }
    Some(found)
}

/// Whether a type reads `hit`: an array length, repeat count, const argument or discriminant, or a
/// type or impl header naming it as a generic argument. A body naming it lands: its keys show it.
pub(super) fn read_in_a_type(prog: &Program, hit: &[DefId]) -> bool {
    consts_read_through(prog, hit).is_none_or(|found| found.iter().any(|c| matches!(prog.def(*c).kind,
        DefKind::AnonConst | DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::TypeAlias | DefKind::AssocTy | DefKind::Impl)))
}

/// One of `hit` a type reads: it was evaluated, or `read_in_a_type`. Types have no key of their own,
/// and a warm run evaluated only what it checked.
pub(super) fn const_read_by_a_type(u: &Unit, hit: &[DefId]) -> Option<DefId> {
    let prog = &u.prog;
    if let Some(&d) = hit.iter().find(|d| u.tcx.const_was_evaluated(**d)) { return Some(d); }
    if !read_in_a_type(prog, hit) { return None; }
    hit.iter().copied().find(|d| read_in_a_type(prog, &[*d])).or(hit.first().copied())
}

/// A static with storage whose initializer reads one of `hit`: its running value is the old text's.
pub(super) fn static_of_changed_consts(u: &Unit, hit: &[DefId]) -> Option<DefId> {
    let mut live = u.statics.iter().filter(|(_, &a)| a != 0).map(|(d, _)| *d).peekable();
    live.peek()?;
    let found = consts_read_through(&u.prog, hit)?;
    live.find(|d| found.contains(d))
}

pub(super) fn changed_body_owner(prog: &Program, mut def: DefId, changed: &[DefId]) -> bool {
    while def != crate::program::NO_DEF {
        if changed.contains(&def) { return true; }
        def = prog.def(def).parent;
    }
    false
}

/// Whether const `d`'s cached values belong to a publication's `scope` (None: every crate).
pub(super) fn in_scope(prog: &Program, scope: Option<&[bool]>, d: DefId) -> bool {
    scope.map_or(true, |v| v.get(prog.def(d).krate as usize).copied().unwrap_or(true))
}

/// Lead decision 52 (R2): whether a constant-evaluated context can read one of the changed
/// const or static `items`: a const fn body, a const/associated-const initializer, an anon
/// const (array length, repeat count, const argument) or inline const in a crate that can see
/// them, and for a changed *const* also a static initializer (as the lead specified). A static
/// initializer naming a changed *static* is not such a context: a static's storage is made
/// once (jit::Unit::static_addr) by running its own initializer after installation, and no
/// reload re-evaluates the storage of an existing static -- the full path changes nothing
/// there. Conservative and by name: every identifier equal to an item's name or to a `use`
/// alias renaming one, in the source of a file of those crates or in the text of a macro
/// expansion or materialized generated body (ParsedFile::exp_map, followed to its call site),
/// counts when it lies inside such a context (including the expressions of a materialized
/// generated body). Text no definition holds (a cfg-disabled generated item) is never
/// evaluated, and a generated body never materialized was never evaluated either.
pub(super) fn const_contexts_mention(prog: &Program, items: &[DefId]) -> bool {
    const_contexts_reading(prog, items).is_none_or(|found| !found.is_empty())
}

/// `names` and what else can call those items: a `use` renaming one, a type alias whose text names one.
pub(super) fn renames_of(prog: &Program, mut names: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let aliases: Vec<DefId> = (0..prog.defs.len()).map(|i| DefId(i as u32)).filter(|d| prog.def(*d).kind == DefKind::TypeAlias).collect();
    let mut idents: Vec<Vec<u8>> = names.iter().filter(|n| n.first().is_some_and(|b| *b == b'_' || b.is_ascii_alphabetic())).cloned().collect();
    loop {
        let refs: Vec<&[u8]> = idents.iter().map(|n| n.as_slice()).collect();
        let mut more: Vec<Vec<u8>> = prog.imports.iter().filter(|im| !im.glob).filter_map(|im| {
            let (bind, last) = (im.bind?, im.segs.last()?.1);
            (bind != last && refs.contains(&prog.syms.str(last).as_bytes())).then(|| prog.syms.str(bind).as_bytes().to_vec())
        }).collect();
        more.extend(aliases.iter().filter(|a| item_mentions(prog, **a, &refs)).map(|a| def_name(prog, *a).into_bytes()));
        more.retain(|n| !names.contains(n));
        more.sort_unstable();
        more.dedup();
        if more.is_empty() {
            return names;
        }
        names.extend(more.iter().cloned());
        idents.extend(more);
    }
}

/// Include the names under which imports re-export these names, following chains of renames.
pub(super) fn through_imports(prog: &Program, mut names: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    loop {
        let before = names.len();
        for im in &prog.imports {
            let (Some(bind), Some(&(_, last))) = (im.bind, im.segs.last()) else { continue };
            if im.glob || bind == last { continue; }
            let (b, l) = (prog.syms.str(bind).as_bytes(), prog.syms.str(last).as_bytes());
            if names.iter().any(|n| n == l) && !names.iter().any(|n| n == b) { names.push(b.to_vec()); }
        }
        if names.len() == before { return names; }
    }
}

/// The definitions of the contexts `const_contexts_mention` counts; None: it cannot say.
pub(super) fn const_contexts_reading(prog: &Program, items: &[DefId]) -> Option<crate::fxhash::HashSet<DefId>> {
    use crate::def_collector::NodeId;
    let mut found = crate::fxhash::HashSet::default();
    let visible = prog.crates_seeing_files(items.iter().map(|d| prog.def(*d).file));
    let all = through_imports(prog, items.iter().map(|d| def_name(prog, *d).into_bytes()).collect());
    let consts = through_imports(prog, items.iter().filter(|d| matches!(prog.def(**d).kind, DefKind::Const | DefKind::AssocConst | DefKind::Fn | DefKind::AssocFn)).map(|d| def_name(prog, *d).into_bytes()).collect());
    // the constant-evaluated contexts, per file: (lo, hi, whether static names count, whose); and the
    // ranges of every other item of those files (text there is not a context's, unless a
    // context range inside it holds it)
    let mut contexts: crate::fxhash::HashMap<u32, Vec<(u32, u32, bool, DefId)>> = Default::default();
    let mut others: crate::fxhash::HashMap<u32, Vec<(u32, u32)>> = Default::default();
    for i in 0..prog.defs.len() {
        let d = DefId(i as u32);
        let def = prog.def(d);
        if !visible.get(def.krate as usize).copied().unwrap_or(true) { continue; }
        if items.contains(&d) || matches!(def.kind, DefKind::Static | DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::Trait
            | DefKind::Impl | DefKind::TypeAlias | DefKind::Fn | DefKind::AssocFn | DefKind::AssocTy | DefKind::MacroRules) {
            let it = prog.files[def.file as usize].ast.item(def.item);
            others.entry(def.file).or_default().push((it.lo, it.hi));
        }
        if items.contains(&d) { continue; }
        // a type's own text names a const only as a generic argument, an array length or a
        // discriminant; an impl's only in its header
        if matches!(def.kind, DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::TypeAlias | DefKind::AssocTy | DefKind::Impl) {
            let pf = &prog.files[def.file as usize];
            let it = pf.ast.item(def.item);
            let hi = if def.kind != DefKind::Impl { it.hi } else {
                pf.src.get(it.lo as usize..it.hi as usize).and_then(|t| t.iter().position(|b| *b == b'{')).map_or(it.hi, |at| it.lo + at as u32)
            };
            contexts.entry(def.file).or_default().push((it.lo, hi, true, d));
            continue;
        }
        let statics_count = match def.kind {
            DefKind::Const | DefKind::AssocConst | DefKind::AnonConst => true,
            DefKind::Static => false,
            DefKind::Fn | DefKind::AssocFn => match prog.files[def.file as usize].ast.item(def.item).kind {
                crate::ast::ItemKind::Fn(sig, _, _) if prog.files[def.file as usize].ast.fn_sig(sig).konst => true,
                _ => continue,
            },
            _ => continue,
        };
        if def.kind == DefKind::AnonConst {
            match prog.def_node(d) {
                Some((file, NodeId::AnonConst(e) | NodeId::InlineConst(e))) => {
                    let (lo, hi) = prog.files[file as usize].ast.expr_span(e);
                    contexts.entry(file).or_default().push((lo, hi, true, d));
                }
                _ => return None,
            }
            continue;
        }
        let pf = &prog.files[def.file as usize];
        let it = pf.ast.item(def.item);
        contexts.entry(def.file).or_default().push((it.lo, it.hi, statics_count, d));
    }
    // the constants of the lazily parsed bodies (body-local): of the bodies opened, and of those
    // whose text names one of the items (opened here; the others' constants name none)
    let named: Vec<&[u8]> = all.iter().map(|n| n.as_slice()).collect();
    for i in 0..prog.defs.len() {
        let owner = DefId(i as u32);
        if !prog.fn_is_lazy(owner) || items.contains(&owner) || !visible.get(prog.def(owner).krate as usize).copied().unwrap_or(true) { continue; }
        if prog.body_defs.get(owner).is_none() && !super::layouts::lazy_item_mentions(prog, owner, &named) { continue; }
        let Ok(b) = relax_front::def_collector::ensure_body_defs(prog, owner) else { return None };
        for (k, node) in b.nodes.iter().enumerate() {
            if let NodeId::AnonConst(e) | NodeId::InlineConst(e) = *node {
                let (lo, hi) = prog.files[b.file as usize].ast.expr_span(e);
                contexts.entry(b.file).or_default().push((lo, hi, true, DefId::body_local(owner, k as u16)));
            }
        }
    }
    let ident = |b: u8| b == b'_' || b.is_ascii_alphanumeric();
    // A const fn of an inherent impl goes by its type: `OnceLock::new` is not this `new`. What may
    // name its type (its impl's header, `Self`, a renaming of those) counts; None: any mention counts.
    // (No path reaches a const fn through a generic parameter: const trait calls are unstable.)
    let owners = |name: &str| -> Option<Vec<Vec<u8>>> {
        let mut named = items.iter().filter(|d| prog.syms.str(prog.def(**d).name) == name).peekable();
        named.peek()?;
        let mut owners = vec![b"Self".to_vec()];
        for d in named {
            let parent = prog.def(*d).parent;
            if prog.def(*d).kind != DefKind::AssocFn || parent == crate::program::NO_DEF || prog.def(parent).kind != DefKind::Impl { return None; }
            let pf = &prog.files[prog.def(parent).file as usize];
            let it = pf.ast.item(prog.def(parent).item);
            let hi = pf.src.get(it.lo as usize..it.hi as usize).and_then(|t| t.iter().position(|b| *b == b'{')).map_or(it.hi, |at| it.lo + at as u32);
            owners.extend(toks(pf, it.lo, hi, &[]).into_iter().map(|t| t.to_vec()));
        }
        Some(renames_of(prog, owners))
    };
    for (&file, ranges) in &contexts {
        let pf = &prog.files[file as usize];
        let other: &[(u32, u32)] = others.get(&file).map_or(&[], |v| v.as_slice());
        let src: &[u8] = &pf.src[..];
        // (source text is UTF-8; text that is not counts as a mention)
        let Ok(text) = std::str::from_utf8(src) else { return None };
        let mut calls: Vec<(u32, u32, u32)> = pf.exp_map.iter().collect();
        calls.sort_unstable();
        for name in &all {
            let Ok(name) = std::str::from_utf8(name) else { return None };
            let is_const = consts.iter().any(|n| n.as_slice() == name.as_bytes());
            let owners = owners(name);
            for (start, _) in text.match_indices(name) {
                let end = start + name.len();
                if (start > 0 && ident(src[start - 1])) || (end < src.len() && ident(src[end])) { continue; }
                // another item's definition under this name reads nothing
                let before = src[..start].trim_ascii_end();
                if [&b"fn"[..], b"const", b"static"].iter().any(|k| before.ends_with(k) && before.len() < start && !before[..before.len() - k.len()].last().is_some_and(|b| ident(*b))) { continue; }
                if let Some(owners) = owners.as_ref().filter(|_| start >= 2 && &src[start - 2..start] == b"::") {
                    let path = src[..start - 2].iter().rposition(|b| !ident(*b)).map_or(0, |at| at + 1);
                    let q = &src[path..start - 2];
                    if !q.is_empty() && !owners.iter().any(|o| o.as_slice() == q) { continue; }
                }
                // a context holds it, or another item, or it is expansion text followed back to
                // its call site; text no context, item or call site holds is no definition's
                // (a cfg-disabled generated item, module-level text) and is never evaluated
                let mut at = start as u32;
                let mut steps = 0;
                loop {
                    let mut held = false;
                    for &(lo, hi, statics_count, d) in ranges {
                        if at >= lo && at < hi && (statics_count || is_const) { held = true; found.insert(d); }
                    }
                    if held { break; }
                    if at < pf.src_len || other.iter().any(|&(lo, hi)| at >= lo && at < hi) { break; }
                    let j = calls.partition_point(|c| c.0 <= at);
                    match j.checked_sub(1).map(|j| calls[j]) {
                        Some((x, y, call)) if at >= x && at < y && steps < 64 => { at = call; steps += 1; }
                        _ => break,
                    }
                }
            }
        }
    }
    Some(found)
}

/// Lead decision 52 (R2 (a)): an initializer made only of literals -- arrays, repeats with a
/// literal count, tuples, struct literals without a base or omitted fields, negation and
/// shared borrows of such values -- folds without executing code: no call, no path to another
/// value, no block. (fold_without_execution covers scalar results only; generated shader
/// position tables are arrays of struct literals.)
pub(super) fn literal_initializer(pf: &crate::parser::ParsedFile, e: crate::ast::ExprId, depth: u32) -> bool {
    use crate::ast::{ExprKind, UnOp};
    if depth > 64 { return false; }
    match pf.ast.expr(e).kind() {
        ExprKind::Lit(_) => true,
        ExprKind::Paren(x) | ExprKind::Unary(UnOp::Neg, x) | ExprKind::AddrOf(false, false, x) => literal_initializer(pf, x, depth + 1),
        ExprKind::Tuple(xs) | ExprKind::Array(xs) => pf.ast.list(xs).iter().all(|&x| literal_initializer(pf, x, depth + 1)),
        ExprKind::Repeat(x, n) => matches!(pf.ast.expr(n).kind(), ExprKind::Lit(_)) && literal_initializer(pf, x, depth + 1),
        ExprKind::Struct(row) => {
            let row = pf.ast.row(row);
            row.base.is_none() && !row.rest() && pf.ast.list(row.fields()).iter().all(|f| literal_initializer(pf, f.expr, depth + 1))
        }
        _ => false,
    }
}
