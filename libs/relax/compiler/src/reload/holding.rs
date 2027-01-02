//! Holding back the items of a save that only a restart applies.

use super::*;

/// A whole save's transaction applied again with items held back (hold_back): restart lines and
/// refusals go back to the hold-back that asked, which may hold more.
pub(super) const HOLD_ROUND: u8 = 3;

/// How many times a save is applied again with more items held back before it restarts whole.
pub(super) const HOLD_ROUNDS: usize = 4;

/// An outcome line of an item held back: the restart it waits for gives it its new text.
pub(crate) const HELD: &str = "held for a restart: ";

/// An outcome line of an item held back because the rest of the edit reaches a held one: its
/// error against the held item's running form.
pub(super) const HELD_REACHES: &str = "held, as it needs a held item: ";

/// An outcome line of an edit that could not hold its restart-only items back: a held item's
/// running text does not type-check against the rest of the edit (at the running text's line).
pub(crate) const NOT_HELD: &str = "not held back, as a held item's running text does not compile against the edit: ";

/// What a patch kept at its running code until a restart: its [`HELD`] lines (hold_back's
/// restart-only items, a stored closure's old code) and its [`HELD_REACHES`] ones (the items that
/// need a held one). A save with any is patched in part, and its verdict says so: one that read
/// "patched" while the program ran the old code of the very fns it edited (a field of a struct
/// the app holds retyped, and the fns using it) was the live loop's worst answer (11-17).
pub(crate) fn held_items(o: &Outcome) -> Vec<String> {
    o.lines.iter().filter(|l| l.starts_with(HELD) || l.starts_with(HELD_REACHES)).cloned().collect()
}

/// The hold_back round apply_locked runs next: per file, where its held running texts are (the
/// edit's own text ends before the first) and the line each runs at.
pub(super) static HELD_FROM: std::sync::Mutex<Vec<(u32, crate::parser::LineOrigins)>> = std::sync::Mutex::new(Vec::new());

/// The byte offset in `src` (file `path`'s text) of a diagnostic line's `path:line:col:` position.
pub(super) fn line_at(line: &str, path: &str, src: &[u8]) -> Option<usize> {
    let rest = line.strip_prefix(path)?.strip_prefix(':')?;
    let mut parts = rest.split(':');
    let l: usize = parts.next()?.parse().ok()?;
    let c: usize = parts.next()?.parse().ok()?;
    let start = if l <= 1 { 0 } else { src.iter().enumerate().filter(|(_, b)| **b == b'\n').nth(l - 2)?.0 + 1 };
    Some(start + c.saturating_sub(1))
}

/// "path:line:col: " of def `d`'s item in the edit's new texts (`versions`), "" if they lack it: a
/// restart line that names where its item is lets hold_back keep that item alone.
pub(super) fn new_pos(u: &Unit, versions: &[(crate::program::FileVersion, Plan)], d: DefId) -> String {
    let file = u.prog.def(d).file;
    for (v, plan) in versions.iter().filter(|(v, _)| v.old == file) {
        if let Some(&(_, j)) = plan.pairs.iter().find(|&&(i, _)| u.prog.item_defs.get(&(v.old, i)) == Some(&d)) {
            let (l, c) = v.pf.line_col(v.pf.call_site(v.pf.ast.items[j as usize].lo));
            return format!("{}:{}:{}: ", v.path, l, c);
        }
    }
    String::new()
}

/// File `file`'s new text `src` (`path`) with the authored items at the positions `at` kept as
/// they run: each top-level span holding one is blanked (its newlines kept, so every other
/// position of the text stays where the file has it: diagnostics and line tables name the file
/// as saved), and the running version's spans of the same items (by identity: item_keys) go at
/// the end of the text. An item the running version lacks goes. With the number of spans kept;
/// None if the text made does not parse. `went` gets each kept span's (position in the text made,
/// position in the running text).
pub(super) fn keep_running(prog: &Program, file: u32, path: &str, src: &[u8], at: &[usize], went: &mut Vec<(usize, usize)>) -> Option<(Vec<u8>, usize)> {
    let old = &prog.files[file as usize];
    let new = prog.parse_version(file, path, src.to_vec()).ok()?;
    let (new_keys, old_keys) = (item_keys(&new.pf), item_keys(old));
    let (new_roots, old_roots) = (root_positions(&new.pf), root_positions(old));
    let old_spans = rust_spans(&old.src[..old.src_len as usize], old.edition);
    let mut used = vec![false; old_spans.len()];
    let mut out = src.to_vec();
    let mut tail = Vec::new();
    let mut kept = 0;
    for (lo, hi) in rust_spans(src, old.edition) {
        if !at.iter().any(|&p| lo <= p && p < hi) { continue; }
        kept += 1;
        let keys: std::collections::HashSet<&str> = new_roots.iter().filter(|r| lo <= r.0 && r.0 < hi).map(|r| new_keys[r.1].as_str()).collect();
        for b in &mut out[lo..hi] {
            if *b != b'\n' && *b != b'\r' { *b = b' '; }
        }
        for (k, &(olo, ohi)) in old_spans.iter().enumerate() {
            if !used[k] && old_roots.iter().any(|r| olo <= r.0 && r.0 < ohi && keys.contains(old_keys[r.1].as_str())) {
                used[k] = true;
                tail.push(b'\n');
                went.push((src.len() + 1 + tail.len(), olo));
                tail.extend_from_slice(&old.src[olo..ohi]);
            }
        }
    }
    if kept == 0 { return None; }
    out.push(b'\n');
    out.extend_from_slice(&tail);
    prog.parse_version(file, path, out.clone()).ok()?;
    Some((out, kept))
}

/// The root items of `pf` by the authored position of each (an expanded root at its macro call),
/// sorted: (position, item index).
pub(super) fn root_positions(pf: &crate::parser::ParsedFile) -> Vec<(usize, usize)> {
    let mut positions: Vec<_> = pf.ast.root_items.iter().map(|i| {
        let mut pos = pf.ast.item(*i).lo;
        // Expanded roots belong to their authored macro invocation.
        for _ in 0..32 {
            let Some((_, _, call)) = pf.exp_map.iter_rev().find(|&(a, b, _)| a <= pos && pos < b) else { break };
            if call == pos { break; }
            pos = call;
        }
        (pos as usize, i.0 as usize)
    }).collect();
    positions.sort_unstable();
    positions
}

/// Restart-only items hold back only themselves and what needs them. An edit with one took the
/// restart rung whole, and so did every later one while it waited (an app, 11-07: a type alias, a
/// layout a static holds, two consts in one landing, and nine hours of landings and saves after
/// it waited with them). The items the restart lines name (`lines`: each at `path:line:col` of the
/// edit's text) keep their running text, and the edit applies again without them; an item the
/// rest of it cannot type-check without a held one's new form is held too (its error names it),
/// and so are the restart-only items a round finds, round by round. The held items' reasons wait
/// for the restart as before ([`HELD`] lines: the watcher offers it). A held item's running text
/// is type-checked against the edit in each round, every fn of it, compiled or not, with the
/// closures in it: one that does not check there (it names an item the edit renames or removes)
/// would build on its first call against the edit, and its error would park the thread that calls
/// it; the edit takes the restart whole instead ([`NOT_HELD`]: the error, at the running text's
/// line). None: a line names no item of the edit's text (its reason is the whole program's), or
/// the rounds ran out: the edit restarts whole.
pub(super) unsafe fn hold_back(up: *mut Unit, edits: &[Edit], lines: &[String], t0: Instant, retries: usize, base: &IncludeBase,
    mut missing: Option<&mut Vec<u32>>) -> Result<Outcome, Option<String>> {
    let mut srcs: Vec<Edit> = edits.iter().map(|e| Edit { file: e.file, path: e.path.clone(), src: e.src.clone() }).collect();
    // the held items' running texts go past each file's own end
    let ends: Vec<usize> = srcs.iter().map(|e| e.src.len()).collect();
    let (mut reasons, mut reached) = (lines.to_vec(), Vec::new());
    let mut named: Vec<String> = lines.to_vec();
    let mut held = 0;
    // per file: (position in its text, position in the running text) of each kept span
    let mut went: Vec<Vec<(usize, usize)>> = vec![Vec::new(); srcs.len()];
    for round in 0..HOLD_ROUNDS.min(retries) {
        let mut at: Vec<Vec<usize>> = vec![Vec::new(); srcs.len()];
        for l in named.iter().filter(|l| !crate::check::is_typeck_summary(l)) {
            let Some((k, p)) = srcs.iter().enumerate().find_map(|(k, e)| line_at(l, &e.path, &e.src).map(|p| (k, p))) else { return Err(None) };
            if p >= ends[k] {
                // a held item's running text: said at its line there
                let e = &srcs[k];
                let Some(&(to, from)) = went[k].iter().filter(|w| w.0 <= p).max_by_key(|w| w.0) else { return Err(None) };
                let (line, col) = (&(*up).prog).files[e.file as usize].location((from + p - to) as u32);
                let what = l.strip_prefix(e.path.as_str()).and_then(|r| r.strip_prefix(':')).and_then(|r| r.splitn(3, ':').nth(2)).unwrap_or(l.as_str());
                return Err(Some(format!("{NOT_HELD}{}:{line}:{col}:{what}", e.path)));
            }
            at[k].push(p);
        }
        for (k, e) in srcs.iter_mut().enumerate() {
            if at[k].is_empty() { continue; }
            let (next, n) = keep_running(&(*up).prog, e.file, &e.path, &e.src, &at[k], &mut went[k]).ok_or(None)?;
            e.src = next;
            held += n;
        }
        let again: Vec<Edit> = srcs.iter().map(|e| Edit { file: e.file, path: e.path.clone(), src: e.src.clone() }).collect();
        // each held text runs at its line in the running file (its location: a text an earlier
        // save held counts from where that one came from)
        *HELD_FROM.lock().unwrap_or_else(|e| e.into_inner()) = srcs.iter().zip(&went).filter(|(_, w)| !w.is_empty()).map(|(e, w)| {
            let running = &(&(*up).prog).files[e.file as usize];
            (e.file, crate::parser::LineOrigins(w.iter().map(|&(to, from)| { let (l, c) = running.location(from as u32); (to as u32, l as u32, c as u32) }).collect()))
        }).collect();
        let mut r = apply_candidate(up, &again, Vec::new(), t0, HOLD_ROUND, retries - 1 - round, false, base, missing.as_deref_mut());
        // (the caller binds these slots, then applies the whole edit again)
        if missing.as_ref().is_some_and(|m| !m.is_empty()) { return Ok(r); }
        match r.rung {
            Rung::Patch => {
                r.kept += held;
                r.lines.retain(|l| !l.starts_with("incomplete:"));
                r.lines.push(format!("incomplete: {held} item(s) kept at their running version"));
                r.lines.extend(reasons.iter().map(|l| format!("{HELD}{l}")));
                r.lines.extend(reached.iter().map(|l| format!("{HELD_REACHES}{l}")));
                return Ok(r);
            }
            Rung::Restart => reasons.extend(r.lines.iter().cloned()),
            Rung::Refuse if internal_failure(&r.lines) => return Err(None),
            Rung::Refuse => reached.extend(r.lines.iter().filter(|l| !crate::check::is_typeck_summary(l)).cloned()),
        }
        named = r.lines;
    }
    Err(None)
}

/// Each item's container item (impl, trait, inline mod) in the tree walked from the root items;
/// None at the file's root and for items in fn bodies.
pub(super) fn item_parents(pf: &crate::parser::ParsedFile) -> (Vec<Option<u32>>, Vec<bool>) {
    let ast = &pf.ast;
    let mut parent = vec![None; ast.items.len()];
    let mut reached = vec![false; ast.items.len()];
    fn walk(ast: &crate::ast::Ast, items: &[crate::ast::ItemId], p: Option<u32>, parent: &mut Vec<Option<u32>>, reached: &mut Vec<bool>) {
        for &iid in items {
            parent[iid.0 as usize] = p;
            reached[iid.0 as usize] = true;
            walk(ast, &child_items(ast, &ast.item(iid).kind), Some(iid.0), parent, reached);
        }
    }
    walk(ast, &ast.root_items, None, &mut parent, &mut reached);
    (parent, reached)
}

/// The module whose items are file `file`'s root items.
pub(super) fn file_root_module(prog: &crate::program::Program, file: u32) -> Option<u32> {
    for (k, c) in prog.crates.iter().enumerate() {
        let _ = k;
        if prog.mods[c.root_mod as usize].file == file {
            return Some(c.root_mod);
        }
    }
    (0..prog.mods.len()).find(|&m| {
        let md = &prog.mods[m];
        md.file == file && md.lexical_parent.is_none() && md.def.0 != u32::MAX && (md.def.0 as usize) < prog.defs.len() && prog.defs[md.def.0 as usize].file != file
    }).map(|m| m as u32)
}

/// The items of two versions of a file paired by identity: (old index, new index), then the
/// items only the old version has (removed) and only the new one has (added).
/// item_keys of a file version, memoized for the next edit: the previous edit's new version is
/// the next edit's old one (a big file's keys cost tens of ms). Keyed by the version's text and
/// item spans, tokens and expansion origins. The same text can also be held as an image or
/// expansion text, so a representation change must not reuse keys from a different view.
pub(super) fn item_keys_memo(pf: &crate::parser::ParsedFile) -> std::rc::Rc<Vec<String>> {
    use std::hash::{Hash, Hasher};
    let mut h = crate::fxhash::FxHasher::default();
    pf.src.hash(&mut h);
    pf.toks.words().hash(&mut h);
    for region in pf.exp_map.iter() { region.hash(&mut h); }
    for part in pf.parts() { for region in part.exp_map.iter() { region.hash(&mut h); } }
    pf.ast.items.len().hash(&mut h);
    for it in &pf.ast.items { (it.lo, it.hi).hash(&mut h); }
    let id = h.finish();
    thread_local! {
        static LAST: std::cell::RefCell<Vec<(u64, std::rc::Rc<Vec<String>>)>> = Default::default();
    }
    if let Some(keys) = LAST.with(|last| last.borrow().iter().find(|(k, _)| *k == id).map(|(_, keys)| keys.clone())) { return keys; }
    let keys = std::rc::Rc::new(item_keys(pf));
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        last.push((id, keys.clone()));
        if last.len() > 2 { last.remove(0); }
    });
    keys
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&HELD_FROM, std::sync::Mutex::new(Vec::new()));
}
