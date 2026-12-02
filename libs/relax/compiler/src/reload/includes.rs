//! The files a program includes, and the items an edit of one reaches.

use super::*;

/// The files the program's own code included (include!/include_str!/include_bytes!) so far. A
/// Rust file include! reads is no source of the program's own: its text is the includer's
/// expansion (an app's main file includes the files of its parts), and a save of it is an edit
/// of the includer. They were left out here, so a save of one was "not one of its sources".
pub(super) fn included_files(std_dir: &str) -> Vec<String> {
    crate::sip::late_files().into_iter().filter(|p| own_source(p, std_dir)).collect()
}

/// The files file `pf` (file `path`) names in an include!/include_str!/include_bytes! call
/// anywhere in its text and its expansions, plus recorded sites outside fn/const/static items
/// or without an authored offset. A module-level include's expanded items belong to this file.
pub(super) fn file_includes(pf: &crate::parser::ParsedFile, path: &str, exp: &ExpIncludes) -> Vec<String> {
    use crate::ast::ItemKind;
    let mut named: Vec<String> = exp.sites.iter().filter(|(at, _)| *at == u32::MAX || !pf.ast.items.iter().any(|it| {
        matches!(it.kind, ItemKind::Fn(..) | ItemKind::Const(..) | ItemKind::Static(..)) && it.lo <= *at && *at < it.hi
    })).map(|(_, p)| p.clone()).collect();
    if names_include(&pf.src) {
        named.extend(crate::builtins::include_literals(&toks(pf, 0, pf.src.len() as u32, &[])).iter().map(|rel| crate::builtins::include_path(Some(path), rel)));
    }
    named.sort_unstable(); named.dedup();
    named
}

/// The files fn, const or static item `it` includes with include!/include_str!/include_bytes! (`pf` is
/// file `path`'s text). Its whole text: what `classify` compares as the item, and the expansions
/// of the macro calls in it (a macro's `include_str!(concat!($key, ".txt"))`: an app's demo plates;
/// a save of such a file said "patched" and the program kept the old text).
/// Also reads resolved sites whose authored offsets lie in the item, from `exp`'s one lookup
/// for this file (`ExpIncludes::of(pf, path)`), including paths no token text can name.
pub(super) fn item_includes(pf: &crate::parser::ParsedFile, path: &str, it: &crate::ast::Item, exp: &ExpIncludes) -> Vec<String> {
    use crate::ast::ItemKind;
    if !matches!(it.kind, ItemKind::Fn(..) | ItemKind::Const(..) | ItemKind::Static(..)) { return Vec::new(); }
    let mut named: Vec<String> = exp.sites.iter().filter(|(at, _)| it.lo <= *at && *at < it.hi).map(|(_, p)| p.clone()).collect();
    named.sort_unstable(); named.dedup();
    // the expansions that name an include and were made by a call in the item (directly or
    // through the expansions their calls lie in)
    let mine: Vec<(u32, u32)> = exp.hot.iter().filter(|(_, calls)| calls.iter().any(|&c| it.lo <= c && c < it.hi)).map(|&(region, _)| region).collect();
    // (most code includes nothing: one look for the macro name first)
    if mine.is_empty() && !names_include(pf.bytes(it.lo, it.hi)) { return named; }
    let mut texts = toks(pf, it.lo, it.hi, &[]);
    for (a, b) in mine {
        texts.extend(toks(pf, a, b, &[]));
    }
    named.extend(crate::builtins::include_literals(&texts).iter().map(|rel| crate::builtins::include_path(Some(path), rel)));
    named.sort_unstable(); named.dedup();
    named
}

pub(super) fn names_include(text: &[u8]) -> bool {
    text.windows(8).any(|w| w == b"include_" || w == b"include!")
}

/// A file's expansions whose text names include!/include_str!/include_bytes!, each with the call
/// positions of the chain of expansions that made it: its own call, the call of the expansion that
/// call lies in, and so on. Item `it` takes such an expansion when one of those calls is in its
/// text (`item_includes`). Also holds the file's recorded resolved include sites, looked up once.
/// Built once per file: growing each item's expansions to a fixpoint over
/// all of the file's expansions cost items x expansions² on the owner, and a native build that
/// rewrote a large generated bindings file held a large app's owner ~20 s per watch round.
pub(crate) struct ExpIncludes {
    pub(super) hot: Vec<((u32, u32), Vec<u32>)>,
    pub(super) sites: Vec<(u32, String)>,
}

impl ExpIncludes {
    pub(crate) fn none() -> Self {
        Self { hot: Vec::new(), sites: Vec::new() }
    }

    /// Read the includer's resolved sites once, even when no expansion text names an include:
    /// those of this version's text (`include_call_at`).
    pub(crate) fn of(pf: &crate::parser::ParsedFile, path: &str) -> Self {
        let src = &pf.src[..pf.src_len as usize];
        let sites: Vec<(u32, String)> = crate::builtins::include_sites(path).into_iter().filter(|&(at, _)| at == u32::MAX || include_call_at(src, at)).collect();
        if !expansions_include(pf) { return Self { hot: Vec::new(), sites }; }
        let mut regions: Vec<(u32, u32, u32)> = pf.exp_map.iter().collect();
        for part in pf.parts() { regions.extend(part.exp_map.iter()); }
        regions.retain(|&(a, b, _)| a < b);
        let mut hot = Vec::new();
        for (k, &(a, b, call)) in regions.iter().enumerate() {
            if !names_include(pf.bytes(a, b)) { continue; }
            let mut taken = vec![false; regions.len()];
            taken[k] = true;
            let mut calls = vec![call];
            let mut next = 0;
            while next < calls.len() {
                let c = calls[next];
                next += 1;
                for (j, &(ra, rb, rcall)) in regions.iter().enumerate() {
                    if !taken[j] && ra <= c && c < rb {
                        taken[j] = true;
                        calls.push(rcall);
                    }
                }
            }
            hot.push(((a, b), calls));
        }
        Self { hot, sites }
    }

    /// Whether expansion text or recorded sites name an include for this file.
    pub(super) fn any(&self) -> bool {
        !self.hot.is_empty() || !self.sites.is_empty()
    }
}

/// Whether an include macro's call (include!/include_str!/include_bytes!, by any path) starts at
/// byte `at` of text `src`. A recorded include site is its includer's path's, not one version's:
/// each version of the file the session parsed recorded its own offset of the call, and an offset
/// of an earlier version lies anywhere in a later one. Taken there for the call, an item it fell in
/// included the file: a save of an included file, after edits of its includer had moved the call,
/// marked unchanged items as changed (a static's initializer: the restart rung). At an offset of
/// this version's text a site holds the call whose tokens the file has there (the macro's own, an
/// include a `macro_rules!` body makes); one under another name (`use .. as`) is not taken, and
/// a save of the file it reads is then nobody's (`include_unmatched`: a restart is offered).
pub(super) fn include_call_at(src: &[u8], at: u32) -> bool {
    let ident = |c: u8| c == b'_' || c.is_ascii_alphanumeric();
    let at = at as usize;
    if at >= src.len() || (at > 0 && (ident(src[at - 1]) || src[at - 1] == b'$')) { return false; }
    let space = |mut i: usize| { while i < src.len() && src[i].is_ascii_whitespace() { i += 1; } i };
    let mut i = at;
    if src[i..].starts_with(b"::") { i = space(i + 2); }
    let mut last: (usize, usize);
    loop {
        if src.get(i) == Some(&b'$') { i += 1; }
        let s = i;
        while i < src.len() && ident(src[i]) { i += 1; }
        if i == s { return false; }
        last = (s, i);
        i = space(i);
        if !src[i..].starts_with(b"::") { break; }
        i = space(i + 2);
    }
    src.get(i) == Some(&b'!') && matches!(&src[last.0..last.1], b"include" | b"include_str" | b"include_bytes")
}

/// The content hashes each included file was read with by the running code (one per crate that
/// read it), as a live transaction found them before its parse read the files again.
pub(crate) type IncludeBase = std::collections::HashMap<String, Vec<u128>>;

pub(super) fn include_base(records: &[(String, String, u128)]) -> IncludeBase {
    let mut base = IncludeBase::new();
    for (_, path, hash) in records { base.entry(path.clone()).or_default().push(*hash); }
    base
}

/// Whether the expansion text of file `pf` names include!/include_str!/include_bytes! (`item_includes`
/// then looks into the expansions of each item's macro calls).
pub(super) fn expansions_include(pf: &crate::parser::ParsedFile) -> bool {
    let src: &[u8] = &pf.src[..];
    !pf.exp_map.is_empty() && src.get(pf.src_len as usize..).is_some_and(|t| t.windows(8).any(|w| w == b"include_" || w == b"include!"))
}

/// Whether item `it`'s code includes a file whose content is not what the running code read
/// (`base`; a file it never read is no part of running code), using text and recorded sites.
pub(super) fn includes_moved(pf: &crate::parser::ParsedFile, path: &str, it: &crate::ast::Item, base: &IncludeBase, exp: &ExpIncludes) -> bool {
    if base.is_empty() { return false; }
    item_includes(pf, path, it, exp).iter().any(|p| base.get(p).is_some_and(|seen| {
        let now = crate::sip::late_hash(crate::vfs::read(p).ok().as_deref());
        seen.iter().any(|h| *h != now)
    }))
}

/// A live session's edits for files the program's code includes (include!/include_str!/
/// include_bytes!) that were saved (`changed`): each own source file whose code includes one, with
/// its running text (`classify` finds the items whose included content moved, and those an
/// include! expands to read the file anew). `skip`: the source files the batch edits already.
/// An include's path is normalized (`include_path`), so a saved path is too: a Windows spelling
/// of the same file (`\`, the drive letter's case) matched no include.
pub(crate) fn include_edits(prog: &crate::program::Program, changed: &[String], skip: &[String]) -> Vec<Edit> {
    let changed: Vec<String> = changed.iter().map(|p| crate::vfs::normalize_path(p)).collect();
    let mut out = Vec::new();
    for (path, file) in prog.current_source_files(|p| !skip.iter().any(|s| s == p)) {
        if !own_source_file(prog, file) { continue; }
        let pf = &prog.files[file as usize];
        let src = &pf.src[..pf.src_len as usize];
        let exp = ExpIncludes::of(pf, &path);
        if file_includes(pf, &path, &exp).iter().any(|p| changed.contains(p)) || {
            (exp.any() || names_include(src)) && pf.ast.items.iter().any(|it| item_includes(pf, &path, it, &exp).iter().any(|p| changed.contains(p)))
        } {
            out.push(Edit { file, path, src: src.to_vec() });
        }
    }
    out
}

/// The saved included files (`changed`) no own source file names through text or recorded
/// expansion sites. Which code read them is not known. (Normalized, as `include_edits` reads them.)
pub(crate) fn include_unmatched(prog: &crate::program::Program, changed: &[String]) -> Vec<String> {
    let mut left: Vec<String> = changed.iter().map(|p| crate::vfs::normalize_path(p)).collect();
    for (path, file) in prog.current_source_files(|_| true) {
        if left.is_empty() { break; }
        if !own_source_file(prog, file) { continue; }
        let pf = &prog.files[file as usize];
        let exp = ExpIncludes::of(pf, &path);
        let named = file_includes(pf, &path, &exp);
        left.retain(|p| !named.contains(p));
        if !exp.any() && !names_include(&pf.src[..pf.src_len as usize]) { continue; }
        for it in pf.ast.items.iter() {
            let named = item_includes(pf, &path, it, &exp);
            left.retain(|p| !named.contains(p));
        }
    }
    left
}

/// Where item `it`'s text has its expression, which starts at `e`: an expression a macro made
/// (`const T: &str = include_str!("t.txt");`) lies in the expansion text past the file's, and its
/// call is where the item's text has it. The item's head (its type) is the text up to there: up to
/// the expansion it took in the file's text after the item and every expansion before this one,
/// a body's `format!` above it among them, so an edit of the included file alone said "the type
/// of const `T` changed" (an app's two `include_str!` consts, 11-07).
pub(super) fn expr_at(pf: &crate::parser::ParsedFile, it: &crate::ast::Item, e: u32) -> u32 {
    if (it.lo..=it.hi).contains(&e) { return e; }
    let call = pf.call_site(e);
    if (it.lo..=it.hi).contains(&call) { call } else { e }
}

pub(super) fn static_init_at(pf: &crate::parser::ParsedFile, it: &crate::ast::Item, init: crate::ast::ExprId) -> u32 {
    start_with_outer_attrs(pf, expr_at(pf, it, pf.ast.expr(init).lo))
}

/// The declared type as written, for a static's restart diagnostic.
pub(super) fn static_type_spelling(pf: &crate::parser::ParsedFile, it: &crate::ast::Item) -> String {
    let crate::ast::ItemKind::Static(_, _, init) = it.kind else { unreachable!() };
    let end = static_init_at(pf, it, init.get().unwrap());
    let text = pf.src.get(it.name.hi as usize..end as usize).map(String::from_utf8_lossy).unwrap_or_default();
    text.trim().trim_start_matches(':').trim_end().trim_end_matches('=').split_whitespace().collect::<Vec<_>>().join(" ")
}
