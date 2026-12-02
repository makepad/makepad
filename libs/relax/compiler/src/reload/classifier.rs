//! Classifying each item of a new file version against the running one.

use super::*;

pub(crate) fn pair_items(old: &crate::parser::ParsedFile, new: &crate::parser::ParsedFile) -> (Vec<(u32, u32)>, Vec<u32>, Vec<u32>) {
    use crate::ast::ItemKind;
    let ko = item_keys_memo(old);
    let kn = item_keys_memo(new);
    // Repeats of a key are numbered in order (item_keys), so a block added before or between
    // `impl`s of one header renumbered the blocks after it, and each paired with its neighbour:
    // one block's methods became the other's (E0034, 11-16). Impls whose header repeats in either
    // version pair by the items they share instead, the rest of them in order.
    let base = |k: &str| -> String { k.rsplit_once('#').map_or(k, |x| x.0).to_string() };
    let impl_at = |pf: &crate::parser::ParsedFile, i: usize| matches!(pf.ast.items[i].kind, ItemKind::Impl(_));
    let mut groups: std::collections::BTreeMap<String, (Vec<usize>, Vec<usize>)> = Default::default();
    for (i, k) in ko.iter().enumerate() {
        if impl_at(old, i) {
            groups.entry(base(k)).or_default().0.push(i);
        }
    }
    for (j, k) in kn.iter().enumerate() {
        if impl_at(new, j) {
            groups.entry(base(k)).or_default().1.push(j);
        }
    }
    groups.retain(|_, (o, n)| o.len() > 1 || n.len() > 1);
    let grouped_old: crate::fxhash::HashSet<usize> = groups.values().flat_map(|g| g.0.iter().copied()).collect();
    let grouped_new: crate::fxhash::HashSet<usize> = groups.values().flat_map(|g| g.1.iter().copied()).collect();
    let mut by_key: crate::fxhash::HashMap<&str, u32> = Default::default();
    for (i, k) in kn.iter().enumerate() {
        if !grouped_new.contains(&i) {
            by_key.insert(k.as_str(), i as u32);
        }
    }
    let mut pairs = Vec::new();
    let mut removed = Vec::new();
    let mut used = vec![false; kn.len()];
    for (i, k) in ko.iter().enumerate() {
        if grouped_old.contains(&i) {
            continue;
        }
        match by_key.get(k.as_str()) {
            Some(&j) => {
                pairs.push((i as u32, j));
                used[j as usize] = true;
            }
            None => removed.push(i as u32),
        }
    }
    let kids = |pf: &crate::parser::ParsedFile, keys: &[String], i: usize| -> crate::fxhash::HashSet<String> {
        child_items(&pf.ast, &pf.ast.items[i].kind).iter().map(|c| keys[c.0 as usize].clone()).collect()
    };
    for (olds, news) in groups.values() {
        let ok: Vec<_> = olds.iter().map(|&i| kids(old, &ko, i)).collect();
        let nk: Vec<_> = news.iter().map(|&j| kids(new, &kn, j)).collect();
        let mut shared: Vec<(usize, usize, usize)> = Vec::new();
        for (a, ka) in ok.iter().enumerate() {
            for (b, kb) in nk.iter().enumerate() {
                let n = ka.intersection(kb).count();
                if n > 0 {
                    shared.push((n, a, b));
                }
            }
        }
        shared.sort_unstable_by_key(|&(n, a, b)| (std::cmp::Reverse(n), a, b));
        let (mut old_done, mut new_done) = (vec![false; olds.len()], vec![false; news.len()]);
        for (_, a, b) in shared {
            if !old_done[a] && !new_done[b] {
                old_done[a] = true;
                new_done[b] = true;
                pairs.push((olds[a] as u32, news[b] as u32));
            }
        }
        let rest_new: Vec<usize> = (0..news.len()).filter(|&b| !new_done[b]).collect();
        let mut rest_new = rest_new.into_iter();
        for a in (0..olds.len()).filter(|&a| !old_done[a]) {
            match rest_new.next() {
                Some(b) => {
                    new_done[b] = true;
                    pairs.push((olds[a] as u32, news[b] as u32));
                }
                None => removed.push(olds[a] as u32),
            }
        }
        for (b, done) in new_done.iter().enumerate() {
            if *done {
                used[news[b]] = true;
            }
        }
    }
    pairs.sort_unstable();
    removed.sort_unstable();
    let added = (0..kn.len() as u32).filter(|j| !used[*j as usize]).collect();
    (pairs, removed, added)
}

/// Adding or removing an expanded native derive only adds or removes an impl (a removed impl's
/// callers are checked with the edit: apply_locked). Changing marker/glue derives still takes
/// the existing conservative path. Accept only plain derive lists here; cfg_attr and qualified
/// paths need their own semantic attribute comparison.
pub(super) fn changed_expanded_derives(old: &crate::parser::ParsedFile, a: &crate::ast::Item, new: &crate::parser::ParsedFile, b: &crate::ast::Item) -> bool {
    fn attrs(pf: &crate::parser::ParsedFile, it: &crate::ast::Item) -> (Vec<Vec<Vec<u8>>>, Vec<Vec<u8>>) {
        let mut kept = Vec::new();
        let mut expanded = Vec::new();
        for attr in pf.ast.list(it.attrs) {
            let ts = pf.toks.range(attr.toks.lo as usize, attr.toks.hi as usize);
            let text: Vec<Vec<u8>> = ts.iter().map(|t| pf.bytes(t.lo, t.hi).to_vec()).collect();
            if text.first().map(Vec::as_slice) == Some(b"derive") && ts.iter().all(|t| matches!(t.kind, crate::lexer::T::Ident | crate::lexer::T::OpenParen | crate::lexer::T::CloseParen | crate::lexer::T::Comma)) {
                let mut markers = Vec::new();
                for (t, text) in ts.iter().zip(&text).skip(1) {
                    if t.kind != crate::lexer::T::Ident { continue; }
                    if crate::parser::derive::EXPANDED.iter().any(|n| n.as_bytes() == text) {
                        expanded.push(text.clone());
                    } else { markers.push(text.clone()); }
                }
                if !markers.is_empty() { kept.push(markers); }
            } else { kept.push(text); }
        }
        (kept, expanded)
    }
    let (ak, ae) = attrs(old, a);
    let (bk, be) = attrs(new, b);
    ak == bk && (be.iter().any(|n| !ae.contains(n)) || ae.iter().any(|n| !be.contains(n)))
}

/// Classifies the items of one file version against the running one.
/// Ok: the item pairing (old item -> new item) and the changes that apply live.
/// Err: the restart reasons (one line each).
pub(crate) fn classify(prog: &crate::program::Program, old_file: u32, new: &crate::parser::ParsedFile, path: &str, base: &IncludeBase) -> Result<Plan, Vec<String>> {
    classify_moving(prog, old_file, new, path, base, &[])
}

/// Whether `d` is a fn whose signature returns an opaque type (an async fn, or `-> impl Trait`):
/// the type its callers' code is built for (the coroutine or closure of its body, the
/// iterator its body builds) is made by its body.
pub(super) fn defines_opaque(prog: &crate::program::Program, d: DefId) -> bool {
    prog.opaque_types_defined_by.get(&d).is_some_and(|defs| !defs.is_empty())
}

/// `classify`, with the fns `moving` (of the running version) handled as a signature change: the
/// old fn goes, a new one comes from the new text, and its callers are rebuilt against it.
pub(super) fn classify_moving(prog: &crate::program::Program, old_file: u32, new: &crate::parser::ParsedFile, path: &str, base: &IncludeBase, moving: &[DefId]) -> Result<Plan, Vec<String>> {
    let _timing = crate::parse_work::time(6);
    use crate::ast::ItemKind;
    let old = &prog.files[old_file as usize];
    let (oa, na) = (&old.ast, &new.ast);
    let pos = |pf: &crate::parser::ParsedFile, at: u32| -> String {
        let (l, c) = pf.line_col(at);
        format!("{}:{}:{}", path, l, c)
    };
    let body_span = fn_body_span;
    let (mut pairs, mut removed, mut added) = pair_items(old, new);
    let old_exp = if base.is_empty() { ExpIncludes::none() } else { ExpIncludes::of(old, &prog.file_paths[old_file as usize]) };
    trace_sub("classify_pair");
    // a fn whose signature changed (M2/M4): the old fn goes and a new one with the new signature
    // comes (its own slots: frames of the old code in flight keep calling the old one), and every
    // fn naming it is type-checked and rebuilt against the new signature (apply: set_names).
    // A fn returning an opaque type whose body changed is one too: its callers' code is built
    // for the type its body makes (an async fn's coroutine: its poll code and state layout), and
    // the new body makes another one. So is a fn of `moving` (apply_locked: a rebuilt fn of that
    // kind whose own text is unchanged).
    {
        let skip_name = |pf: &crate::parser::ParsedFile, it: &crate::ast::Item| -> bool { pf.src[it.name.lo as usize..it.name.hi as usize].starts_with(b"__relax_") };
        let attr_toks = |pf: &crate::parser::ParsedFile, it: &crate::ast::Item| -> Vec<Vec<u8>> {
            pf.ast.list(it.attrs).iter().flat_map(|t| toks(pf, pf.toks.get(t.toks.lo as usize).map_or(0, |x| x.lo), pf.toks.get(t.toks.hi.saturating_sub(1) as usize).map_or(0, |x| x.hi), &[]).into_iter().map(|x| x.to_vec())).collect()
        };
        let old_reached = item_parents(old).1;
        let new_reached = item_parents(new).1;
        // A trait's fn is replaced when its signature changes or it gains or loses its default
        // body. Read each trait's members directly to include traits declared in fn bodies.
        let mut trait_members = vec![false; oa.items.len()];
        for item in &oa.items {
            if let ItemKind::Trait(r) = &item.kind {
                for member in oa.list(oa.row(*r).items) {
                    trait_members[member.0 as usize] = true;
                }
            }
        }
        let in_trait = |i: u32| trait_members[i as usize];
        let mut k = 0;
        while k < pairs.len() {
            let (i, j) = pairs[k];
            let (a, b) = (&oa.items[i as usize], &na.items[j as usize]);
            let moved = match (&a.kind, &b.kind) {
                // an edited `use`: its old imports go, the new ones resolve (M13)
                (ItemKind::Use { .. }, ItemKind::Use { .. }) => !same_toks(old, a.lo, a.hi, &[], new, b.lo, b.hi, &[]),
                // an edited type alias in a body (`type Found = ..;` in a fn): part of the edit of
                // the body holding it. It goes and a new one comes with that body
                // (Program::collect_new_body_blocks), and the body is checked against its type.
                (ItemKind::TypeAlias(_), ItemKind::TypeAlias(_)) => body_local_alias(old, &old_reached, i) && body_local_alias(new, &new_reached, j)
                    && !(attr_toks(old, a) == attr_toks(new, b) && same_toks(old, a.lo, a.hi, &[], new, b.lo, b.hi, &[])),
                (ItemKind::Fn(sa, _, _), ItemKind::Fn(sb, _, _)) if !skip_name(new, b) && attr_toks(old, a) == attr_toks(new, b) => {
                    let def = prog.item_defs.get(&(old_file, i)).copied();
                    let opaque = (oa.fn_sig(*sa).asyncness && na.fn_sig(*sb).asyncness) || def.is_some_and(|d| defines_opaque(prog, d));
                    match (body_span(old, &a.kind), body_span(new, &b.kind)) {
                        (Some((alo, ahi)), Some((blo, bhi))) => !same_toks(old, a.lo, alo, &[], new, b.lo, blo, &[])
                            || (opaque && !same_toks(old, alo, ahi, &[], new, blo, bhi, &[]))
                            || def.is_some_and(|d| moving.contains(&d)),
                        (None, None) if in_trait(i) => !same_toks(old, a.lo, a.hi, &[], new, b.lo, b.hi, &[]),
                        (Some(_), None) | (None, Some(_)) if in_trait(i) => true,
                        _ => false,
                    }
                }
                _ => false,
            };
            if moved {
                pairs.remove(k);
                removed.push(i);
                added.push(j);
            } else {
                k += 1;
            }
        }
    }
    let mut out = Vec::new();
    let mut why = Vec::new();
    // items added or removed (M13): free items (fns, consts, statics, types, impls) at module
    // level, and fns/consts of an existing inherent impl. The rest takes the restart rung.
    let (np, nreached) = item_parents(new);
    let (op, oreached) = item_parents(old);
    let fwd: std::collections::HashMap<u32, u32> = pairs.iter().map(|&(a, b)| (b, a)).collect();
    let mut plan_added: Vec<(u32, Result<u32, DefId>)> = Vec::new();
    let mut plan_removed: Vec<DefId> = Vec::new();
    let mut removed_uses: Vec<u32> = Vec::new();
    // A new module (inline or in a file) is collected and checked with every
    // other edit in the transaction, including callers saved before it existed.
    let addable = |pf: &crate::parser::ParsedFile, k: &ItemKind| matches!(k, ItemKind::Fn(sig, _, _) if pf.ast.fn_sig(*sig).lazy_body.is_some()) || matches!(k, ItemKind::Fn(_, body, _) if body.is_some()) || matches!(k, ItemKind::Const(..) | ItemKind::Static(..) | ItemKind::Struct(..) | ItemKind::Enum(..) | ItemKind::Union(..) | ItemKind::TypeAlias { .. } | ItemKind::Impl { .. } | ItemKind::Trait(..) | ItemKind::Use { .. } | ItemKind::Mod(_));
    let inherent_impl = |pf: &crate::parser::ParsedFile, i: u32| matches!(&pf.ast.items[i as usize].kind, ItemKind::Impl(r) if pf.ast.row(*r).trait_.is_none());
    // an item in a body (`use` in a fn or closure body, a nested fn, a const): part of the edit
    // of the item whose body holds it. In a paired item's body: its body is checked again, and
    // its blocks' items get their scopes when the version is committed
    // (Program::collect_new_body_blocks). In an added one's (also a fn replaced for a new
    // signature): collected with it (Program::add_items); in a removed one's: gone with it.
    // An item a macro call in the body made is at the call (its text is in the expansion).
    let holds = |pf: &crate::parser::ParsedFile, k: u32, at: u32| -> bool {
        let it = &pf.ast.items[k as usize];
        if !matches!(it.kind, ItemKind::Fn(..) | ItemKind::Const(..) | ItemKind::Static(..)) {
            return false;
        }
        let mut pos = at;
        for _ in 0..32 {
            if it.lo < pos && pos < it.hi {
                return true;
            }
            match pf.exp_map.iter_rev().find(|&(a, b, _)| a <= pos && pos < b) {
                Some((_, _, call)) if call != pos => pos = call,
                _ => break,
            }
        }
        false
    };
    let in_paired_body = |pf: &crate::parser::ParsedFile, side_new: bool, at: u32| -> bool {
        pairs.iter().any(|&(i, j)| holds(pf, if side_new { j } else { i }, at))
    };
    for &j in &added {
        let it = &na.items[j as usize];
        let name = String::from_utf8_lossy(&new.src[it.name.lo as usize..it.name.hi as usize]).into_owned();
        if !nreached[j as usize] && (in_paired_body(new, true, it.lo) || added.iter().any(|&k| k != j && holds(new, k, it.lo))) {
            continue;
        }
        // inside an added container: collected with it
        if let Some(p) = np[j as usize] {
            if added.contains(&p) {
                continue;
            }
        }
        let at: Option<Result<u32, DefId>> = if !nreached[j as usize] {
            None
        } else {
            match np[j as usize] {
                None if addable(new, &it.kind) => file_root_module(prog, old_file).map(Ok),
                Some(p) => match (&na.items[p as usize].kind, fwd.get(&p)) {
                    (ItemKind::Mod(crate::ast::Opt::Some(_)), Some(&op_)) if addable(new, &it.kind) => prog.item_defs.get(&(old_file, op_)).map(|d| Ok(prog.def(*d).sub)),
                    (ItemKind::Impl { .. }, Some(&op_)) if inherent_impl(new, p) && addable(new, &it.kind) && matches!(it.kind, ItemKind::Fn(..) | ItemKind::Const(..)) => prog.item_defs.get(&(old_file, op_)).map(|d| Err(*d)),
                    // a fn of a trait impl (an override of a provided method, or one replaced for
                    // a new signature): apply_locked resolves the instances the trait reaches anew
                    (ItemKind::Impl { .. }, Some(&op_)) if !inherent_impl(new, p) && addable(new, &it.kind) && matches!(it.kind, ItemKind::Fn(..)) => prog.item_defs.get(&(old_file, op_)).map(|d| Err(*d)),
                    // a trait's fn (required or provided, or one replaced for a new signature):
                    // after its other items; apply_locked checks the trait's impls and vtables
                    (ItemKind::Trait(..), Some(&op_)) if matches!(it.kind, ItemKind::Fn(..)) => prog.item_defs.get(&(old_file, op_)).map(|d| Err(*d)),
                    _ => None,
                },
                _ => None,
            }
        };
        // (a Drop impl changes needs_drop of its type: apply_locked rebuilds what dropped it)
        match at {
            Some(a) => plan_added.push((j, a)),
            None => {
                let shown = if name.is_empty() { String::from_utf8_lossy(&new.src[it.lo as usize..(it.hi as usize).min(it.lo as usize + 80)]).split_whitespace().collect::<Vec<_>>().join(" ") } else { format!("`{}`", name) };
                let place = if nreached[j as usize] { "" } else { " (inside a fn body)" };
                why.push(format!("{}: {} {} added here{} -- adding this kind of item is not applied live yet: restart the app", pos(new, it.lo), kind_name(&it.kind), shown, place))
            }
        }
    }
    // where a removed item was, in the new text: where the paired item after it in its container
    // starts, else at the end of the container (an impl's `}`), else where the item before it
    // ends; positions in an expansion are its call's
    let gone_at = |i: u32| -> String {
        let span = |pf: &crate::parser::ParsedFile, it: &crate::ast::Item| (pf.call_site(it.lo), pf.call_site(it.hi.saturating_sub(1)));
        let (lo, hi) = span(old, &oa.items[i as usize]);
        let olds: Vec<((u32, u32), u32)> = pairs.iter().map(|&(a, b)| (span(old, &oa.items[a as usize]), b)).collect();
        let inside = olds.iter().filter(|((a, z), _)| *a <= lo && hi <= *z && (*a, *z) != (lo, hi)).max_by_key(|((a, _), _)| *a).copied();
        let end = inside.map_or(u32::MAX, |((_, z), _)| z);
        let after = olds.iter().filter(|((a, _), _)| *a > hi && *a < end).min_by_key(|((a, _), _)| *a);
        let before = olds.iter().filter(|((_, z), _)| *z < lo).max_by_key(|((_, z), _)| *z);
        match (after, inside, before) {
            (Some((_, b)), _, _) => pos(new, span(new, &na.items[*b as usize]).0),
            (None, Some((_, b)), _) => pos(new, span(new, &na.items[b as usize]).1),
            (None, None, Some((_, b))) => pos(new, new.call_site(na.items[*b as usize].hi)),
            (None, None, None) => format!("{}:1:1", path),
        }
    };
    for &i in &removed {
        let it = &oa.items[i as usize];
        let name = String::from_utf8_lossy(&old.src[it.name.lo as usize..it.name.hi as usize]).into_owned();
        if !oreached[i as usize] && (in_paired_body(old, false, it.lo) || removed.iter().any(|&k| k != i && holds(old, k, it.lo))) {
            continue;
        }
        // inside a removed module: unbound with it (its impls leave the impl tables themselves)
        if let Some(p) = op[i as usize] {
            if removed.contains(&p) && !matches!(&oa.items[p as usize].kind, ItemKind::Impl { .. }) && !matches!(it.kind, ItemKind::Impl { .. }) {
                continue;
            }
        }
        // A removed impl (inherent or trait, a derive's too) goes with its items: apply_locked
        // takes it out of the impl tables and checks and rebuilds the code that called them. A
        // removed trait goes with its items too: unbound, it is in no scope, and the code naming
        // it or its items is checked and rebuilt (its impls must go with it, or they name it)
        let removable = |k: &ItemKind| addable(old, k) || matches!(k, ItemKind::Trait(..));
        let ok = oreached[i as usize]
            && match op[i as usize] {
                None => removable(&it.kind),
                Some(p) => match &oa.items[p as usize].kind {
                    ItemKind::Mod(crate::ast::Opt::Some(_)) => removable(&it.kind),
                    ItemKind::Impl(_) | ItemKind::Trait(..) if removed.contains(&p) => true,
                    ItemKind::Impl(r) if oa.row(*r).trait_.is_none() => matches!(it.kind, ItemKind::Fn(..) | ItemKind::Const(..)),
                    // a trait impl's fn (not one whose callers hold the future or `impl Trait`
                    // its body makes): the trait's provided one, if any, takes its place
                    ItemKind::Impl(_) => matches!(it.kind, ItemKind::Fn(..)) && !prog.item_defs.get(&(old_file, i)).is_some_and(|d| moving.contains(d)),
                    // a trait's fn: the code naming it is checked, and the trait's impls
                    ItemKind::Trait(..) => matches!(it.kind, ItemKind::Fn(..)),
                    _ => false,
                },
            };
        match (ok, prog.item_defs.get(&(old_file, i))) {
            (true, Some(&d)) => plan_removed.push(d),
            (true, None) if matches!(it.kind, ItemKind::Use { .. }) => removed_uses.push(it.lo),
            (true, None) => {} // never collected (cfg'd out)
            (false, Some(d)) if moving.contains(d) => why.push(format!("{}: fn `{}` is rebuilt with this edit and returns a future or `impl Trait` its body makes (its callers' code holds it), so it is replaced like a changed signature -- replacing a fn here (a trait impl's) is not applied live yet: restart the app", pos(old, it.lo), name)),
            _ => why.push(format!("{}: {} `{}` removed here -- removing this kind of item is not applied live yet: restart the app", gone_at(i), kind_name(&it.kind), name)),
        }
    }
    fn attr_text<'a>(pf: &'a crate::parser::ParsedFile, attrs: &[crate::ast::Attr]) -> Vec<&'a [u8]> {
        let mut text = Vec::new();
        for attr in attrs {
            let lo = pf.toks.get(attr.toks.lo as usize).map_or(0, |t| t.lo);
            let hi = pf.toks.get(attr.toks.hi.saturating_sub(1) as usize).map_or(0, |t| t.hi);
            text.extend(toks(pf, lo, hi, &[]));
        }
        text
    }
    let mut attributes_changed = attr_text(old, &oa.root_attrs) != attr_text(new, &na.root_attrs);
    // A derive's output is a function of its deriving item: while that item compares equal, its
    // impls and their items are unchanged, whatever form each version holds the expansion in.
    // Each item of a derived impl (the impl too) names its deriving item; only read on a mismatch.
    fn derived_from(pf: &crate::parser::ParsedFile) -> Vec<Option<usize>> {
        let owners = derive_owners(pf);
        let mut of: Vec<Option<usize>> = owners.iter().map(|o| o.as_ref().map(|o| o.0)).collect();
        for (x, o) in owners.iter().enumerate() {
            let Some((owner, _)) = o else { continue };
            for c in child_items(&pf.ast, &pf.ast.items[x].kind) { of[c.0 as usize] = Some(*owner); }
        }
        of
    }
    let derived_cell = std::cell::OnceCell::new();
    let derived = || derived_cell.get_or_init(|| (derived_from(old), derived_from(new), pairs.iter().copied().collect::<std::collections::HashMap<u32, u32>>()));
    for &(i, j) in &pairs {
        let (a, b) = (&oa.items[i as usize], &na.items[j as usize]);
        let name = String::from_utf8_lossy(&new.src[b.name.lo as usize..b.name.hi as usize]).into_owned();
        // (a container's items with their attributes: an item's attributes are classified with it)
        let holes = |pf: &crate::parser::ParsedFile, k: &ItemKind| -> Vec<(u32, u32)> {
            let module = matches!(k, ItemKind::Mod(_));
            child_items(&pf.ast, k).iter().map(|c| {
                let it = &pf.ast.items[c.0 as usize];
                let lo = lo_with_attrs(pf, it);
                let lo = if module { pf.ast.list(it.attrs).iter().filter_map(|t| pf.toks.get(t.toks.lo as usize).map(|x| x.lo)).fold(lo, u32::min) } else { lo };
                (lo, it.hi)
            }).collect()
        };
        // A module's body is its items, each paired, added or removed on its own as a file's
        // are. The text between them is not the module's: an item its cfg leaves out, an item
        // macro's call (its expansion is items), the `#[test]` a test build takes off a fn.
        // Compared as text, an edit of any of them restarted the app; the module's own text is
        // its head (its inner attributes are among its attributes).
        let body = |it: &crate::ast::Item| matches!(it.kind, ItemKind::Mod(crate::ast::Opt::Some(_))).then(|| vec![(it.name.hi, it.hi)]);
        let ha = body(a).unwrap_or_else(|| holes(old, &a.kind));
        let hb = body(b).unwrap_or_else(|| holes(new, &b.kind));
        // attributes are part of the item (cfg, derive, repr, inline)
        // normalized like signatures: an expansion region held as text in one version and as
        // tokens in the other compares alike (a generated `#[allow(..)]` on an app's derived
        // shader fns compared unequal, and the next edit of the file took the restart rung)
        fn attr_span(pf: &crate::parser::ParsedFile, t: &crate::ast::Attr) -> (u32, u32) { (pf.toks.get(t.toks.lo as usize).map_or(0, |x| x.lo), pf.toks.get(t.toks.hi.saturating_sub(1) as usize).map_or(0, |x| x.hi)) }
        fn attr_raw<'p>(pf: &'p crate::parser::ParsedFile, it: &crate::ast::Item) -> Vec<&'p [u8]> { pf.ast.list(it.attrs).iter().flat_map(|t| { let (lo, hi) = attr_span(pf, t); toks(pf, lo, hi, &[]) }).collect() }
        fn attr_norm(pf: &crate::parser::ParsedFile, it: &crate::ast::Item) -> Vec<Vec<u8>> { pf.ast.list(it.attrs).iter().flat_map(|t| { let (lo, hi) = attr_span(pf, t); toks_norm(pf, lo, hi, &[]) }).collect() }
        let attrs_same = attr_raw(old, a) == attr_raw(new, b) || attr_norm(old, a) == attr_norm(new, b);
        // a generated item's name differs between versions (it carries positions): compare
        // what follows it
        let skip_name = |pf: &crate::parser::ParsedFile, it: &crate::ast::Item| -> u32 { if pf.src[it.name.lo as usize..it.name.hi as usize].starts_with(b"__relax_") { it.name.hi } else { it.lo } };
        let (la, lb) = (skip_name(old, a), skip_name(new, b));
        // Placeholder IDs describe declarations, not body contents. An edited lazy file
        // produces a new provider; schedule its generated bodies without lowering them here.
        // The same text whose code includes a file that changed since the running code read it
        // changed too (include_str!: its body or initializer is classified as edited below).
        if attrs_same && same_toks(old, la, a.hi, &ha, new, lb, b.hi, &hb) && !includes_moved(old, &prog.file_paths[old_file as usize], a, base, &old_exp) {
            continue;
        }
        // derive output is expansion text: an authored item is never one
        if a.lo >= old.src_len && b.lo >= new.src_len {
            let (od, nd, to_new) = derived();
            if let (Some(oo), Some(no)) = (od[i as usize], nd[j as usize]) {
                let (ao, bo) = (&oa.items[oo], &na.items[no]);
                let (holes_o, holes_n) = (holes(old, &ao.kind), holes(new, &bo.kind));
                if to_new.get(&(oo as u32)) == Some(&(no as u32)) && (attr_raw(old, ao) == attr_raw(new, bo) || attr_norm(old, ao) == attr_norm(new, bo))
                    && same_toks(old, ao.lo, ao.hi, &holes_o, new, bo.lo, bo.hi, &holes_n) {
                    continue;
                }
            }
        }
        let def = prog.item_defs.get(&(old_file, i)).copied();
        attributes_changed |= !attrs_same;
        match (&a.kind, &b.kind) {
            (ItemKind::Fn(..), ItemKind::Fn(..)) if body_span(old, &a.kind).is_some() && body_span(new, &b.kind).is_some() => {
                let (body_a, body_b) = (body_span(old, &a.kind).unwrap().0, body_span(new, &b.kind).unwrap().0);
                // a generated fn (macro expansion text: the two versions may hold it as text or as
                // tokens) compares by its text, whitespace dropped
                let gen = name.starts_with("__relax_");
                let raw = |pf: &crate::parser::ParsedFile, lo: u32, hi: u32| -> Vec<u8> { norm_generated(&pf.src[lo as usize..hi as usize]).into_iter().filter(|c| !c.is_ascii_whitespace()).collect() };
                let sig_same = if gen { raw(old, la, body_a) == raw(new, lb, body_b) } else { same_toks(old, la, body_a, &[], new, lb, body_b, &[]) };
                if !attrs_same || !sig_same {
                    if reload_trace() {
                        let sh = |v: Vec<Vec<u8>>| v.iter().map(|x| String::from_utf8_lossy(x).into_owned()).collect::<Vec<_>>().join(" ");
                        eprintln!("reload: signature of `{}` (attrs same {}):\n  old: {}\n  new: {}", name, attrs_same, sh(toks_norm(old, la, body_a, &[])), sh(toks_norm(new, lb, body_b, &[])));
                        if !attrs_same {
                            let at = |v: &[Vec<u8>]| v.iter().map(|x| String::from_utf8_lossy(x).into_owned()).collect::<Vec<_>>().join(" ");
                            eprintln!("  old attrs: {}\n  new attrs: {}", at(&attr_norm(old, a)), at(&attr_norm(new, b)));
                        }
                    }
                    why.push(format!("{}: the signature of `{}` changed -- callers are not re-checked live yet: restart the app", pos(new, b.lo), name));
                    continue;
                }
                match def {
                    Some(d) if matches!(prog.def(d).kind, DefKind::Fn | DefKind::AssocFn) => {
                        if reload_trace() {
                            let (a, b) = (toks_norm(old, la, a.hi, &ha).concat(), toks_norm(new, lb, b.hi, &hb).concat());
                            let k = a.iter().zip(&b).position(|(a, b)| a != b).unwrap_or(a.len().min(b.len()));
                            let snippet = |bytes: &[u8]| {
                                let text = String::from_utf8_lossy(bytes);
                                let mut start = k.saturating_sub(15).min(text.len());
                                while !text.is_char_boundary(start) { start -= 1; }
                                text[start..].chars().take(60).collect::<String>()
                            };
                            eprintln!("reload: body of `{}` changed at byte {} of its text: old `{}` new `{}`", name, k, snippet(&a), snippet(&b));
                        }
                        out.push(Change::Body(d));
                    }
                    _ => why.push(format!("{}: fn `{}` has no definition to patch -- restart the app", pos(new, b.lo), name)),
                }
            }
            (ItemKind::Const(_, ea), ItemKind::Const(_, eb)) if ea.is_some() && eb.is_some() => {
                let (ea, eb) = (expr_at(old, a, oa.expr(ea.get().unwrap()).lo), expr_at(new, b, na.expr(eb.get().unwrap()).lo));
                if !attrs_same || toks_norm(old, la, ea, &[]) != toks_norm(new, lb, eb, &[]) {
                    if reload_trace() {
                        let sh = |v: Vec<Vec<u8>>| v.iter().map(|x| String::from_utf8_lossy(x).into_owned()).collect::<Vec<_>>().join(" ");
                        eprintln!("reload: type of const `{}` (attrs same {}; old {}..{} of {}, new {}..{} of {}):\n  old: {}\n  new: {}", name, attrs_same, la, ea, old.src_len, lb, eb, new.src_len,
                            sh(toks_norm(old, la, ea, &[])).chars().take(600).collect::<String>(), sh(toks_norm(new, lb, eb, &[])).chars().take(600).collect::<String>());
                    }
                    why.push(format!("{}: the type of const `{}` changed -- restart the app", pos(new, b.lo), name));
                    continue;
                }
                match def {
                    Some(d) => out.push(Change::Const(d)),
                    None => why.push(format!("{}: const `{}` has no definition to patch -- restart the app", pos(new, b.lo), name)),
                }
            }
            (ItemKind::Static(_, _, ea), ItemKind::Static(_, _, eb)) if ea.is_some() && eb.is_some() => {
                let (ea, eb) = (static_init_at(old, a, ea.get().unwrap()), static_init_at(new, b, eb.get().unwrap()));
                // Everything in the header through the name precedes the declared type.
                if !attrs_same || !same_toks(old, a.lo, a.name.hi, &[], new, b.lo, b.name.hi, &[]) {
                    why.push(format!("{}: static `{}` changed its declaration (attributes or mutability): its storage was made for the old one -- restart the app", pos(new, b.lo), name));
                    continue;
                }
                let Some(d) = def else {
                    why.push(format!("{}: static `{}` has no definition -- restart the app", pos(new, b.lo), name));
                    continue;
                };
                if toks_norm(old, a.name.hi, ea, &[]) != toks_norm(new, b.name.hi, eb, &[]) {
                    out.push(Change::Layout(d));
                    if toks_norm(old, ea, a.hi, &[]) == toks_norm(new, eb, b.hi, &[])
                        && !includes_moved(old, &prog.file_paths[old_file as usize], a, base, &old_exp) {
                        continue;
                    }
                }
                out.push(Change::StaticInit(d));
            }
            // a named-field struct whose fields changed and nothing else: in place when no field
            // moves, a new layout when no running value is left (decided with the types)
            (ItemKind::MacroRules(_), ItemKind::MacroRules(_)) if attrs_same => {
                let mut call = new.src[b.name.lo as usize..b.name.hi as usize].to_vec();
                call.push(b'!');
                // Retired versions remain for running frames, but they are not other source
                // files to re-expand. Only files still attached to a module are current.
                let elsewhere = prog.files.iter().enumerate().any(|(f, pf)| f as u32 != old_file && prog.mods.iter().any(|m| m.file == f as u32) && !prog.file_paths[f].contains("/rustlib/") && pf.src[..pf.src_len as usize].windows(call.len()).any(|w| w == &call[..]));
                match prog.syms.get(&name) {
                    Some(sym) if !elsewhere => out.push(Change::Macro(sym)),
                    _ => why.push(format!("{}: macro `{}` changed and is used in other files (their expansions are not redone live yet) -- restart the app", pos(new, b.lo), name)),
                }
            }
            (ItemKind::Struct(..), ItemKind::Struct(..)) | (ItemKind::Enum(..), ItemKind::Enum(..))
                if toks_norm(old, la, a.hi, &ha) == toks_norm(new, lb, b.hi, &hb) && changed_expanded_derives(old, a, new, b) => {
                    // Native expanded derives add or remove ordinary impl items, classified above.
                    // The ADT's layout and marker/glue derives did not change.
                }
            (ItemKind::Struct(ra), ItemKind::Struct(rb)) if matches!(oa.row(*ra).data, crate::ast::VariantData::Struct(_)) && matches!(na.row(*rb).data, crate::ast::VariantData::Struct(_)) && attrs_same && struct_head(old, a) == struct_head(new, b) => match def {
                Some(d) => out.push(Change::Layout(d)),
                None => why.push(format!("{}: struct `{}` has no definition -- restart the app", pos(new, b.lo), name)),
            },
            (ItemKind::Enum(..), ItemKind::Enum(..)) if attrs_same && struct_head(old, a) == struct_head(new, b) => match def {
                Some(d) => out.push(Change::Layout(d)),
                None => why.push(format!("{}: struct `{}` has no definition -- restart the app", pos(new, b.lo), name)),
            },
            // A module whose visibility is all that changed (`mod m;` to `pub mod m;`). A wider
            // one breaks no code that compiled: it takes the new text's (Program::retarget_file),
            // and the code naming it is checked again. A narrower one would need every path
            // through it checked again, `use` items included.
            (ItemKind::Mod(x), ItemKind::Mod(y)) if attrs_same && x.is_some() == y.is_some() && mod_head(old, a).1 == mod_head(new, b).1 => {
                let (va, vb) = (mod_head(old, a).0.join(&b' '), mod_head(new, b).0.join(&b' '));
                let shown = |v: &[u8]| if v.is_empty() { "private".to_string() } else { format!("`{}`", spacing_free(&String::from_utf8_lossy(v))) };
                match def {
                    Some(d) if vis_widens(&a.vis(), &b.vis()) => out.push(Change::Vis(d)),
                    Some(_) => why.push(format!("{}: mod `{}` is less visible than before ({} to {}): the paths through it are not checked again live yet -- restart the app", pos(new, b.lo), name, shown(&va), shown(&vb))),
                    None => why.push(format!("{}: mod `{}` has no definition -- restart the app", pos(new, b.lo), name)),
                }
            }
            (ItemKind::Mod(x), ItemKind::Mod(y)) => {
                let what = if !attrs_same { "its attributes changed" } else if x.is_some() != y.is_some() { "it moved between a file of its own and its parent's text" } else { "its head changed" };
                why.push(format!("{}: mod `{}` changed: {} -- restart the app", pos(new, b.lo), name, what));
            }
            (_, k) => {
                if reload_trace() {
                    let sh = |v: Vec<Vec<u8>>| v.iter().map(|x| String::from_utf8_lossy(x).into_owned()).collect::<Vec<_>>().join(" ");
                    eprintln!("reload: {} `{}` (attrs same {}; old {}..{} of {}, new {}..{} of {}):\n  old: {}\n  new: {}", kind_name(k), name, attrs_same, la, a.hi, old.src_len, lb, b.hi, new.src_len,
                        sh(toks_norm(old, la, a.hi, &ha)).chars().take(600).collect::<String>(), sh(toks_norm(new, lb, b.hi, &hb)).chars().take(600).collect::<String>());
                }
                why.push(format!("{}: {} `{}` changed: {} -- restart the app", pos(new, b.lo), kind_name(k), name, restart_reason(k)));
            }
        }
    }
    if why.is_empty() {
        Ok(Plan { pairs, changes: out, added: plan_added, removed: plan_removed, removed_uses, attributes_changed })
    } else {
        if reload_trace() {
            // which items paired and which did not, with their keys (a restart that the
            // source does not explain is a difference between the two parses)
            let (ko, kn) = (item_keys(old), item_keys(new));
            eprintln!("reload-trace: classify {}: old {} items ({} root, {} parts, src {} B), new {} items ({} root, src {} B), {} paired, {} removed, {} added",
                path, oa.items.len(), oa.root_items.len(), old.parts().count(), old.src.len(), na.items.len(), na.root_items.len(), new.src.len(), pairs.len(), removed.len(), added.len());
            for &i in &removed { eprintln!("reload-trace:   removed old#{} reached={} {:?}", i, oreached[i as usize], ko[i as usize]); }
            for &j in &added { eprintln!("reload-trace:   added new#{} reached={} {:?}", j, nreached[j as usize], kn[j as usize]); }
        }
        Err(why)
    }
}

/// The source tokens of a def's item (for the conservative "mentions" test of const users).
/// A struct item's tokens before its field list (visibility, name, generics, where clause).
pub(super) fn struct_head<'a>(pf: &'a crate::parser::ParsedFile, it: &crate::ast::Item) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    for t in pf.toks.iter() {
        if t.lo < it.lo || t.hi > it.hi {
            continue;
        }
        let x = &pf.src[t.lo as usize..t.hi as usize];
        if x == b"{" {
            break;
        }
        out.push(x);
    }
    out
}

/// A struct item's named fields: each name and the tokens of its type.
pub(super) fn struct_fields<'a>(pf: &'a crate::parser::ParsedFile, it: &crate::ast::Item) -> Vec<(&'a [u8], Vec<&'a [u8]>)> {
    let crate::ast::ItemKind::Struct(r) = &it.kind else { return Vec::new() };
    let crate::ast::VariantData::Struct(fs) = pf.ast.row(*r).data else { return Vec::new() };
    pf.ast.list(fs).iter().filter_map(|f| f.name.map(|n| (pf.text(n).as_bytes(), toks(pf, f.ty_span.0, f.ty_span.1, &[])))).collect()
}

/// `names` and the macros whose definitions name one of them, or such a macro: what a fn's text
/// reaches them through. A body not yet expanded (its code came from the disk cache) has no
/// expansion text to look at.
pub(super) fn through_macros(prog: &Program, visible: &[bool], names: &[&[u8]]) -> Vec<Vec<u8>> {
    let mut all: Vec<Vec<u8>> = names.iter().map(|n| n.to_vec()).collect();
    let macros: Vec<DefId> = (0..prog.defs.len()).map(|i| DefId(i as u32)).filter(|d| prog.def(*d).kind == DefKind::MacroRules && visible.get(prog.def(*d).krate as usize).copied().unwrap_or(true)).collect();
    loop {
        let refs: Vec<&[u8]> = all.iter().map(|n| n.as_slice()).collect();
        let more: Vec<Vec<u8>> = macros.iter().filter(|m| item_mentions(prog, **m, &refs)).map(|m| def_name(prog, *m).into_bytes()).filter(|n| !all.contains(n)).collect();
        if more.is_empty() {
            return all;
        }
        all.extend(more);
    }
}

/// Whether `d`'s text can hold a `T { a, ..base }` of the struct `types` names, which takes the
/// other fields without naming them: `..` and a name of it, or `Self` in an impl naming it, or a
/// macro naming it.
pub(super) fn may_update_struct(prog: &Program, d: DefId, types: &[&[u8]], macros: &[&[u8]]) -> bool {
    let def = prog.def(d);
    let pf = &prog.files[def.file as usize];
    let it = pf.ast.item(def.item);
    let text = toks(pf, it.lo, it.hi, &[]);
    if text.iter().any(|t| macros.contains(t) && !types.contains(t)) {
        return true;
    }
    if !text.iter().any(|t| *t == b"..") {
        return false;
    }
    if text.iter().any(|t| types.contains(t)) {
        return true;
    }
    def.parent != crate::program::NO_DEF && prog.def(def.parent).kind == DefKind::Impl && text.iter().any(|t| *t == b"Self") && {
        let (ipf, imp) = (&prog.files[prog.def(def.parent).file as usize], &prog.files[prog.def(def.parent).file as usize].ast.item(prog.def(def.parent).item));
        let hi = ipf.src.get(imp.lo as usize..imp.hi as usize).and_then(|t| t.iter().position(|b| *b == b'{')).map_or(imp.hi, |at| imp.lo + at as u32);
        toks(ipf, imp.lo, hi, &[]).iter().any(|t| types.contains(t))
    }
}
