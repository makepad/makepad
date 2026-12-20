//! The token-level diff of two file versions: item keys, spans, the change plan.

use super::*;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Change {
    Body(DefId),
    Const(DefId),
    StaticInit(DefId),
    /// An ADT's layout or a static's declared storage type may have changed.
    /// The commit compares the running and freshly resolved types.
    Layout(DefId),
    /// a `macro_rules!` changed: the fns of this file that invoke it are rebuilt from their new
    /// expansions (a macro used from another file takes the restart rung)
    Macro(u32),
    /// a module is more visible than before: it takes its new visibility with the commit, and
    /// the fns naming it are checked again
    Vis(DefId),
}

/// One file's edit as the classifier sees it.
pub(crate) struct Plan {
    /// (old item, new item) of the items both versions have
    pub(crate) pairs: Vec<(u32, u32)>,
    pub(crate) changes: Vec<Change>,
    /// items only the new version has, with where they go: a module, or an existing impl
    pub(crate) added: Vec<(u32, Result<u32, DefId>)>,
    /// defs of items only the old version has
    pub(crate) removed: Vec<DefId>,
    /// `use` items only the old version has (their position in the old file): their imports go
    pub(crate) removed_uses: Vec<u32>,
    pub(crate) attributes_changed: bool,
}

impl Plan {
    /// A check session recollects all possible layout edits. Live statics need only their
    /// declared types checked at the commit, without invalidating their readers.
    pub(super) fn take_live_changes(&mut self, prog: &Program, changes: &mut Vec<Change>, static_type_defs: &mut Vec<DefId>) {
        for change in self.changes.drain(..) {
            match change {
                Change::Layout(d) if prog.def(d).kind == DefKind::Static => static_type_defs.push(d),
                _ => changes.push(change),
            }
        }
    }
}

/// Re-lex the spelling, including skeleton bodies, split operators and expansions
/// represented only as text. Lexical trivia is irrelevant except where a builtin
/// prints its argument with source spacing. Keep literals and doc attributes whole.
fn normalized_tokens(pf: &crate::parser::ParsedFile, lo: u32, hi: u32, mut visit: impl FnMut(crate::lexer::Tok, &[u8], bool)) -> bool {
    use crate::lexer::T;
    if hi <= lo { return true; }
    let src = pf.bytes(lo, hi);
    let mut previous = T::Eof;
    let mut prev_end = 0;
    let mut prints = false;
    let mut depth = 0usize;
    let mut in_args = false;
    crate::lexer::semantic_tokens(src, pf.edition, |mut t| {
        let bytes = &src[t.lo as usize..t.hi as usize];
        let before = depth;
        match t.kind {
            T::OpenParen | T::OpenBracket | T::OpenBrace if depth > 0 || prints && previous == T::Not => depth += 1,
            T::CloseParen | T::CloseBracket | T::CloseBrace => depth = depth.saturating_sub(1),
            _ => {}
        }
        if t.kind != T::Not {
            prints = matches!(t.kind, T::Ident | T::RawIdent) &&
                matches!(bytes.strip_prefix(b"r#").unwrap_or(bytes), b"stringify" | b"assert" | b"debug_assert" | b"dbg");
        }
        let spaced = in_args && depth > 0 && t.lo != prev_end;
        in_args = before > 0 && depth > 0;
        previous = t.kind;
        prev_end = t.hi;
        t.lo += lo;
        t.hi += lo;
        visit(t, bytes, spaced);
    }).is_ok()
}

/// Frame each token so distinct streams cannot collide by concatenation
/// (`a && b` vs `a & &b`). Keep all identifier digits in persistent keys:
/// even a generated identifier can select a different item. An unlexable
/// fragment is reusable only with the same spelling.
pub(crate) fn hash_tokens(h: &mut crate::sip::Sip128, pf: &crate::parser::ParsedFile, lo: u32, hi: u32) {
    let ok = normalized_tokens(pf, lo, hi, |t, bytes, spaced| {
        h.u8(t.kind as u8 | ((spaced as u8) << 7));
        h.u32(bytes.len() as u32);
        h.write(bytes);
    });
    h.u8(if ok { 0xff } else { 0xfe });
    if !ok {
        h.u32(hi - lo);
        h.write(pf.bytes(lo, hi));
    }
}

/// Readable spelling of the cache's token stream outside the holes. During
/// reload only, pair generated helpers even when their position digits moved.
pub(super) fn toks_norm(pf: &crate::parser::ParsedFile, lo: u32, hi: u32, holes: &[(u32, u32)]) -> Vec<Vec<u8>> {
    use crate::lexer::T;
    let mut out: Vec<u8> = Vec::with_capacity(hi.saturating_sub(lo) as usize);
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 128;
    let mut previous = T::Eof;
    let ok = normalized_tokens(pf, lo, hi, |t, bytes, spaced| {
        if holes.iter().any(|&(a, b)| t.lo >= a && t.hi <= b) { return; }
        // Retain a separator where joining tokens would form a new operator.
        let joins = bytes.first().is_some_and(|&c| matches!((previous, c),
            (T::And, b'&') | (T::Or, b'|') | (T::Colon, b':') | (T::Dot | T::DotDot, b'.')
            | (T::Lt, b'<' | b'-') | (T::Gt | T::Minus | T::Eq, b'>') | (T::Slash, b'/' | b'*')
            | (T::Eq | T::Not | T::Lt | T::Gt | T::Shl | T::Shr | T::Plus | T::Minus | T::Star | T::Slash
                | T::Percent | T::Caret | T::And | T::Or | T::DotDot, b'=')));
        if spaced || joins || out.last().copied().is_some_and(word) && bytes.first().copied().is_some_and(word) {
            out.push(b' ');
        }
        previous = t.kind;
        if t.kind == T::Ident && t.lo >= pf.src_len && bytes.starts_with(b"__relax_") {
            out.extend(norm_generated(bytes));
        } else {
            out.extend_from_slice(bytes);
        }
    });
    if !ok { return vec![pf.bytes(lo, hi).to_vec()]; }
    vec![out]
}

/// An edit leaves most items byte-identical. Parsed tokens alone can omit
/// comments consumed as attributes and spacing used by stringify-like macros.
#[allow(clippy::too_many_arguments)]
pub(super) fn same_toks(a: &crate::parser::ParsedFile, alo: u32, ahi: u32, ha: &[(u32, u32)], b: &crate::parser::ParsedFile, blo: u32, bhi: u32, hb: &[(u32, u32)]) -> bool {
    let same = ha.is_empty() && hb.is_empty() && alo <= ahi && blo <= bhi && a.bytes(alo, ahi) == b.bytes(blo, bhi);
    same || toks_norm(a, alo, ahi, ha) == toks_norm(b, blo, bhi, hb)
}

pub(super) fn norm_generated(b: &[u8]) -> Vec<u8> {
    const P: &[u8] = b"__relax_";
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(P) && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) {
            out.extend_from_slice(P);
            i += P.len();
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                if !b[i].is_ascii_digit() {
                    out.push(b[i]);
                }
                i += 1;
            }
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// Index of the first token at or after position `lo`. The token array is in position order
/// except for `T::Interp` tokens, which carry the span of their spliced expression (earlier in
/// the file); a plain binary search that lands on one of them skips the range it looks for
/// (a widget's generated shader items then compared as text against the running version's
/// tokens, and every button.rx body edit took the restart rung). Interp tokens take the
/// position of the next ordinary token, which keeps the search key monotonic.
pub(crate) fn first_tok_at(toks: &(impl crate::parser::lazy_bodies::TokSeq + ?Sized), lo: u32) -> usize {
    let key = |i: usize| -> u32 {
        let mut j = i;
        while j < toks.len() && toks.at(j).kind == crate::lexer::T::Interp { j += 1; }
        if j < toks.len() { toks.at(j).lo } else { u32::MAX }
    };
    let (mut a, mut b) = (0usize, toks.len());
    while a < b {
        let m = a + (b - a) / 2;
        if key(m) < lo { a = m + 1; } else { b = m; }
    }
    while a < toks.len() && toks.at(a).kind == crate::lexer::T::Interp { a += 1; }
    a
}

/// Where item `it` starts with the outer attributes and doc comments before it (`#[..]`, `///`):
/// they are the item's, not its container's. A container's key and text are its own tokens with
/// its items' spans left out (`holes`), and a method added with a `#[cfg]` changed its impl's
/// head: the impl paired with the file's other `impl` of the same type, whose methods were lost
/// ("no method named `dispatch_a11y_action` found for `&mut Cx`", 11-16). An inner attribute
/// (`#![..]`) stays its container's.
pub(super) fn lo_with_attrs(pf: &crate::parser::ParsedFile, it: &crate::ast::Item) -> u32 {
    start_with_outer_attrs(pf, it.lo)
}

pub(super) fn start_with_outer_attrs(pf: &crate::parser::ParsedFile, lo: u32) -> u32 {
    use crate::lexer::T;
    if lo as usize >= pf.src.len() {
        return lo;
    }
    let toks = &pf.toks;
    let mut i = first_tok_at(toks, lo);
    if i >= toks.len() || toks.at(i).lo != lo {
        return lo;
    }
    while i > 0 {
        if toks.at(i - 1).kind == T::DocComment {
            i -= 1;
            continue;
        }
        if toks.at(i - 1).kind != T::CloseBracket {
            break;
        }
        // the `[` that `]` closes, then `#`
        let mut depth = 0i32;
        let mut j = i - 1;
        let open = loop {
            match toks.at(j).kind {
                T::CloseParen | T::CloseBracket | T::CloseBrace => depth += 1,
                T::OpenParen | T::OpenBracket | T::OpenBrace => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                break Some(j);
            }
            if j == 0 {
                break None;
            }
            j -= 1;
        };
        match open {
            Some(j) if j >= 1 && toks.at(j).kind == T::OpenBracket && toks.at(j - 1).kind == T::Pound => i = j - 1,
            _ => break,
        }
    }
    let start = toks.at(i).lo.min(lo);
    // The parser can omit doc tokens that the semantic lexer recovers.
    // Include outer docs in the same child span as the following attributes.
    let prev = if i == 0 { 0 } else { toks.at(i - 1).hi };
    let mut first = start;
    if prev < start && start <= pf.src_len {
        crate::pm_tokens::for_each_gap_doc(pf.bytes(prev, start), |doc| {
            if !doc.inner { first = first.min(prev + doc.lo as u32); }
        });
    }
    first
}

pub(super) fn toks<'a>(pf: &'a crate::parser::ParsedFile, lo: u32, hi: u32, holes: &[(u32, u32)]) -> Vec<&'a [u8]> {
    // past the file's text: the expansions of its lazily parsed bodies (a part's tokens and text,
    // ParsedFile::part). The file's own text does not reach them: a range read from it there
    // panicked the live watcher and an edit's apply ("range start index 403878 out of range for
    // slice of length 403483": an app's include lookup after a landing looked into a parsed
    // body's macro expansions).
    if lo as usize >= pf.src.len() {
        let Some(p) = pf.part_at(lo) else { return Vec::new() };
        let i0 = first_tok_at(&p.toks, lo);
        let out: Vec<&[u8]> = p.toks.iter_from(i0).take_while(|t| t.hi <= hi)
            .filter(|t| !holes.iter().any(|&(a, b)| t.lo >= a && t.hi <= b))
            .map(|t| pf.bytes(t.lo, t.hi)).collect();
        if out.is_empty() && hi > lo && holes.is_empty() {
            return vec![pf.bytes(lo, hi)];
        }
        return out;
    }
    let mut out = Vec::new();
    let i0 = first_tok_at(&pf.toks, lo);
    let mut covered = false;
    let mut prev_hi = lo;
    for t in pf.toks.iter_from(i0) {
        if t.hi > hi {
            break;
        }
        covered = true;
        // every split of break_and_eat keeps only the remaining token: read its consumed
        // char too, so tokens compare like text (an app crate's `&&r.file` lost its first `&`).
        let split = t.lo > prev_hi && t.lo > 0 && matches!((pf.src.get(t.lo as usize - 1), pf.src.get(t.lo as usize)),
            (Some(b'<'), Some(b'<' | b'=' | b'-')) | (Some(b'>'), Some(b'>' | b'='))
            | (Some(b'&'), Some(b'&' | b'=')) | (Some(b'|'), Some(b'|' | b'=')) | (Some(b'+'), Some(b'=')));
        let start = if split { t.lo - 1 } else { t.lo };
        prev_hi = t.hi;
        if holes.iter().any(|&(a, b)| t.lo >= a && t.hi <= b) {
            continue;
        }
        if let Some(b) = pf.src.get(start as usize..t.hi as usize) {
            out.push(b);
        }
    }
    if !covered && hi > lo {
        // expansion text: bytes outside the holes
        let mut at = lo;
        let mut hs: Vec<(u32, u32)> = holes.iter().copied().filter(|&(a, b)| a >= lo && b <= hi).collect();
        hs.sort_unstable();
        for (a, b) in hs {
            if a > at {
                out.push(pf.bytes(at, a));
            }
            at = at.max(b);
        }
        if hi > at {
            out.push(pf.bytes(at, hi));
        }
    }
    out
}

pub(super) fn kind_name(k: &crate::ast::ItemKind) -> &'static str {
    use crate::ast::ItemKind::*;
    match k {
        Use { .. } => "use",
        ExternCrate(_) => "extern crate",
        Fn(..) => "fn",
        Struct(..) => "struct",
        Union(..) => "union",
        Enum(..) => "enum",
        TypeAlias { .. } => "type alias",
        Const(..) => "const",
        Static(..) => "static",
        Trait { .. } => "trait",
        TraitAlias(..) => "trait alias",
        Impl { .. } => "impl",
        Mod(_) => "mod",
        ForeignMod(..) => "extern block",
        MacroRules(_) => "macro_rules!",
        Mac(_) => "item macro",
    }
}

/// What it takes to apply a changed non-code item, as a one-line reason.
pub(super) fn restart_reason(k: &crate::ast::ItemKind) -> &'static str {
    use crate::ast::ItemKind::*;
    match k {
        Struct(..) | Union(..) | Enum(..) => "its layout changed; live values would be read with the old field offsets (live migration is not built yet)",
        TypeAlias { .. } => "a type changed; every user's types would change",
        Use { .. } | ExternCrate(_) => "imports changed (name resolution is not re-run live yet)",
        Trait { .. } | TraitAlias(..) => "a trait's items or bounds changed (method resolution is not re-run live yet)",
        Impl { .. } => "an impl header or its item list changed (method resolution is not re-run live yet)",
        ForeignMod(..) => "an extern block's item list changed",
        MacroRules(_) => "a macro changed; its expansion sites are not re-expanded live yet",
        Mac(_) => "an item macro changed",
        _ => "this kind of edit is not applied live yet",
    }
}

/// Whether item `j` of `pf` is a type alias written in a body (a fn's, a const's or a
/// static's) that no other item of that body names: it is part of the body, which is all that
/// names it. An item beside it naming it (a nested fn's signature) would keep its old type.
pub(super) fn body_local_alias(pf: &crate::parser::ParsedFile, reached: &[bool], j: u32) -> bool {
    use crate::ast::ItemKind;
    let items = &pf.ast.items;
    let it = &items[j as usize];
    if !matches!(it.kind, ItemKind::TypeAlias(_)) || reached[j as usize] || it.lo >= pf.src_len {
        return false;
    }
    // the item whose body holds it: the narrowest one around it in the module tree
    let around = |k: usize, at: u32| items[k].lo < at && at < items[k].hi;
    let Some(h) = (0..items.len()).filter(|&k| reached[k] && matches!(items[k].kind, ItemKind::Fn(..) | ItemKind::Const(..) | ItemKind::Static(..)) && around(k, it.lo))
        .min_by_key(|&k| items[k].hi - items[k].lo) else { return false };
    let name = &pf.src[it.name.lo as usize..it.name.hi as usize];
    // (an item a macro call in the body made is at the call)
    !(0..items.len()).any(|k| k != j as usize && !reached[k] && around(h, pf.call_site(items[k].lo))
        && toks(pf, items[k].lo, items[k].hi, &[]).iter().any(|t| *t == name))
}

/// A module item's head as written: its visibility's tokens (none: private) and the rest
/// (`mod name`, and the `;` of a module in a file of its own).
pub(super) fn mod_head<'a>(pf: &'a crate::parser::ParsedFile, it: &crate::ast::Item) -> (Vec<&'a [u8]>, Vec<&'a [u8]>) {
    let end = if matches!(it.kind, crate::ast::ItemKind::Mod(crate::ast::Opt::Some(_))) { it.name.hi } else { it.hi };
    let head = toks(pf, it.lo, end, &[]);
    let k = head.iter().position(|t| *t == b"mod").unwrap_or(0);
    (head[..k].to_vec(), head[k..].to_vec())
}

/// Whether visibility `new` reaches everywhere `old` does: from private (`pub(self)`) to any,
/// from any to `pub`, from `pub(super)` or `pub(in ..)` to `pub(crate)`.
pub(super) fn vis_widens(old: &crate::ast::Vis, new: &crate::ast::Vis) -> bool {
    use crate::ast::{Vis, VisKind};
    let rank = |v: &Vis| match v.kind() { VisKind::Private | VisKind::SelfMod => 0, VisKind::Super | VisKind::In(_) => 1, VisKind::Crate => 2, VisKind::Pub => 3 };
    rank(old) < rank(new)
}

/// A fn item's body, as a byte range of its file (a lazily parsed one's too).
pub(super) fn fn_body_span(pf: &crate::parser::ParsedFile, kind: &crate::ast::ItemKind) -> Option<(u32, u32)> {
    use crate::ast::ItemKind;
    match kind {
        ItemKind::Fn(_, body, _) if let Some(b) = &body.get() => { let b = pf.ast.block(*b); Some((b.lo, b.hi)) }
        ItemKind::Fn(sig, body, _) if body.is_none() => pf.ast.fn_sig(*sig).lazy_body.map(|r| (pf.tok(r.lo - 1).lo, pf.tok(r.hi).hi)),
        _ => None,
    }
}

/// Whether type `t` names one of `ds`: an ADT, a foreign type, a trait object's trait, a
/// type alias, or the trait of a projection.
pub(super) fn ty_names_def(u: &Unit, t: TyId, ds: &[DefId], depth: u32) -> bool {
    use crate::types::TyKind::*;
    if depth > 24 {
        return false;
    }
    let any = |l: &[TyId]| l.iter().any(|a| ty_names_def(u, *a, ds, depth + 1));
    match u.tcx.tys.kind(t).clone() {
        Adt(d, args, _) => ds.contains(&d) || any(u.tcx.tys.list(args)),
        Foreign(d) => ds.contains(&d),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => ty_names_def(u, x, ds, depth + 1),
        Tuple(v) => any(u.tcx.tys.list(v)),
        FnPtr(ps, r, ..) => any(u.tcx.tys.list(ps)) || ty_names_def(u, r, ds, depth + 1),
        Dyn(tr, args, binds, _, _, _, autos) => ds.contains(&tr) || u.tcx.tys.list(autos).iter().any(|a| ds.contains(a)) || any(u.tcx.tys.list(args))
            || u.tcx.tys.list(binds).iter().any(|&(_, x, _)| ty_names_def(u, x, ds, depth + 1)),
        Alias(_, a) => {
            let d = a.kind.def_id();
            ds.contains(&d) || ds.contains(&u.prog.def(d).parent) || any(u.tcx.tys.list(a.args))
        }
        _ => false,
    }
}

/// The declarations of the current files the edit reaches (`visible` crates; `news`: the edit's
/// new versions) that still name a type or trait the edit removed: a fn's signature or bounds,
/// an impl's header or bounds, a field's, const's or static's type. They kept the removed def.
/// Where a fresh build of the new text does not resolve the name: E0425 / E0405, one error each,
/// at the name. Where every use of the name resolves now (the type moved: `use decode::Pic`), the
/// declaration means the new type, which its collection from before the edit does not know: the
/// second list, `(declaration, removed def)`.
pub(super) fn decls_naming_removed(u: &Unit, removed: &[DefId], news: &[u32], visible: &[bool]) -> (Vec<String>, Vec<(DefId, DefId)>) {
    let prog = &u.prog;
    let gone: Vec<DefId> = removed.iter().copied().filter(|d| matches!(prog.def(*d).kind, DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::TypeAlias | DefKind::Trait)).collect();
    if gone.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let names: Vec<Vec<u8>> = gone.iter().map(|d| def_name(prog, *d).into_bytes()).filter(|n| !n.is_empty()).collect();
    let syms: Vec<(DefId, crate::program::Sym)> = gone.iter().map(|&d| (d, prog.def(d).name)).collect();
    // the live modules' files (Program::current_source_file_sets) and the edit's new versions
    let mut live = Vec::with_capacity(prog.mods.len());
    let mut files: Vec<u32> = news.to_vec();
    for m in prog.mods.iter() {
        let ok = m.parent_mod.is_none_or(|p| live[p as usize] && (m.lexical_parent.is_some() || prog.mods[p as usize].types.get(&prog.def(m.def).name) == Some(&m.def)));
        live.push(ok);
        if ok { files.push(m.file); }
    }
    files.sort_unstable();
    files.dedup();
    files.retain(|&f| prog.is_current_version(f) && prog.file_crate.get(f as usize).is_some_and(|&k| visible.get(k as usize).copied().unwrap_or(false)));
    let named_by = |d: DefId| -> Option<DefId> {
        let of = |t: TyId| gone.iter().copied().find(|g| ty_names_def(u, t, &[*g], 0));
        let tr = |t: DefId| gone.contains(&t).then_some(t);
        match prog.def(d).kind {
            DefKind::Fn | DefKind::AssocFn => {
                let sig = u.tcx.fn_sig(prog, d)?;
                sig.params(&u.tcx.tys).iter().chain([&sig.ret]).find_map(|&t| of(t))
                    .or_else(|| u.tcx.fn_trait_bounds(prog, d).and_then(|b| b.iter().find_map(|(_, t, a)| tr(*t).or_else(|| a.iter().find_map(|&x| of(x))))))
                    .or_else(|| u.tcx.fn_ty_bounds(prog, d).and_then(|b| b.iter().find_map(|(s, t, a)| tr(*t).or_else(|| of(*s)).or_else(|| a.iter().find_map(|&x| of(x))))))
            }
            DefKind::Impl => u.tcx.impl_trait(&u.prog, d).and_then(|t| tr(t))
                .or_else(|| u.tcx.impl_self(&u.prog, d).and_then(|t| of(t)))
                .or_else(|| u.tcx.impl_trait_bounds.get(&d).and_then(|b| b.iter().find_map(|(_, t, a)| tr(*t).or_else(|| a.iter().find_map(|&x| of(x)))))),
            DefKind::Struct | DefKind::Enum | DefKind::Union => u.tcx.adts.get(&d).and_then(|a| a.variants.iter().flat_map(|v| v.fields.iter()).find_map(|f| of(f.ty))),
            DefKind::Const | DefKind::Static | DefKind::AssocConst => u.tcx.const_ty(prog, d).and_then(of),
            // its supertraits (transitively: `trait Loud: Words`)
            DefKind::Trait => u.tcx.trait_closure(&u.prog, d).and_then(|v| v.iter().find_map(|t| tr(*t))),
            _ => None,
        }
    };
    // the module a path's segments before the last name (`crate::a::`, `self::`, `a::b::`)
    let module_of_path = |scope: u32, krate: u32, segs: &[&[u8]]| -> Option<u32> {
        let normal = prog.mods[scope as usize].normal;
        let mut m = None;
        for (k, seg) in segs.iter().enumerate() {
            m = Some(match (*seg, m) {
                (b"crate", None) => prog.crates[krate as usize].root_mod,
                (b"self", None) => normal,
                (b"super", None) => prog.mods[normal as usize].parent_mod?,
                (b"super", Some(at)) => prog.mods[at as usize].parent_mod?,
                (name, at) => {
                    let sym = prog.syms.get(std::str::from_utf8(name).ok()?)?;
                    let d = match at {
                        None if k == 0 => prog.lookup_in_scope(scope, sym, true)?,
                        None => return None,
                        Some(at) => prog.lookup_in_module(at, sym, true, &mut Vec::new())?,
                    };
                    if prog.def(d).kind != DefKind::Mod {
                        return None;
                    }
                    prog.def(d).sub
                }
            });
        }
        m
    };
    let mut out = Vec::new();
    let mut moved = Vec::new();
    for f in files {
        let pf = &prog.files[f as usize];
        let src = &pf.src[..pf.src_len as usize];
        if !names.iter().any(|n| src.windows(n.len()).any(|w| w == n.as_slice())) {
            continue;
        }
        // an item a macro made (a derive's impl) only when the file's own text names it nowhere
        // else: the derive's struct field is the use site rustc reports
        let reported = out.len();
        let n = pf.ast.items.len();
        let parent: std::collections::HashMap<usize, usize> = (0..n).flat_map(|p| child_items(&pf.ast, &pf.ast.items[p].kind).into_iter().map(move |c| (c.0 as usize, p))).collect();
        let own = |i: &usize| pf.ast.items[*i].lo < pf.src_len;
        for i in (0..n).filter(own).chain((0..n).filter(|i| !own(i))) {
            let it = &pf.ast.items[i];
            if !own(&i) && out.len() > reported {
                break;
            }
            let Some(&d) = prog.item_defs.get(&(f, i as u32)) else { continue };
            if removed.contains(&d) {
                continue;
            }
            // the declaration's own text: not a fn's body, nor the items it holds
            let mut holes: Vec<(u32, u32)> = fn_body_span(pf, &it.kind).into_iter().collect();
            holes.extend(child_items(&pf.ast, &it.kind).into_iter().map(|c| { let c = pf.ast.item(c); (c.lo, c.hi) }));
            let in_hole = |at: u32| holes.iter().any(|&(a, b)| a <= at && at < b);
            // the declaration's tokens: (position, text, whether a `::` precedes it)
            let mut decl: Vec<(u32, &[u8], bool)> = Vec::new();
            let mut prev: &[u8] = b"";
            for t in pf.toks.iter_from(first_tok_at(&pf.toks, it.lo)).take_while(|t| t.hi <= it.hi) {
                let text = pf.src.get(t.lo as usize..t.hi as usize).unwrap_or(b"");
                if !in_hole(t.lo) {
                    decl.push((t.lo, text, prev == b"::"));
                }
                prev = text;
            }
            let at_name = |name: &[u8]| decl.iter().find(|(_, x, _)| *x == name).map(|(at, _, _)| *at);
            if !names.iter().any(|n| at_name(n).is_some()) {
                continue;
            }
            let report = |g: DefId, at: u32| {
                let name = def_name(prog, g);
                let (code, what) = if prog.def(g).kind == DefKind::Trait { ("E0405", "trait") } else { ("E0425", "type") };
                format!("{}: {}: cannot find {} `{}` in this scope (this edit removes it)", u.pos_str(f, pf.call_site(at)), code, what, name)
            };
            let mut params: Vec<&[u8]> = Vec::new();
            let mut k = Some(i);
            while let Some(x) = k {
                if let Some(g) = pf.ast.kind_generics(&pf.ast.items[x].kind) {
                    params.extend(pf.ast.list(g.params).iter().map(|p| pf.src.get(p.name.lo as usize..p.name.hi as usize).unwrap_or(b"")));
                }
                k = parent.get(&x).copied();
            }
            let (scope, krate) = (prog.def(d).scope, prog.def(d).krate);
            // a use of it: the name alone, resolving to nothing in the item's scope now, or the
            // last name of a module path whose module no longer has it (`a::Id`)
            let gone_use = |k: usize, sym: crate::program::Sym| -> bool {
                if !decl[k].2 {
                    return !params.contains(&decl[k].1) && prog.lookup_in_scope(scope, sym, true).is_none();
                }
                let mut segs: Vec<&[u8]> = Vec::new();
                let mut j = k;
                while j >= 2 && decl[j].2 && decl[j - 1].1 == b"::" {
                    segs.push(decl[j - 2].1);
                    j -= 2;
                }
                segs.reverse();
                let global = segs.first().is_some_and(|s| !s.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_'));
                !global && module_of_path(scope, krate, &segs).is_some_and(|m| prog.lookup_in_module(m, sym, true, &mut Vec::new()).is_none())
            };
            if let Some(g) = named_by(d) {
                // where a use of the name resolves to something now (the type moved), the
                // declaration is not an error but means that
                let name = def_name(prog, g);
                let uses: Vec<usize> = (0..decl.len()).filter(|&k| decl[k].1 == name.as_bytes()).collect();
                match uses.iter().find(|&&k| gone_use(k, prog.def(g).name)) {
                    Some(&k) => out.push(report(g, decl[k].0)),
                    None if !uses.is_empty() => moved.push((d, g)),
                    None => out.push(report(g, it.lo)),
                }
                continue;
            }
            // a type alias leaves no trace in the types it stood for: a name of a removed one
            // that is not a generic parameter here and no longer resolves in the item's scope.
            // So does an alias's own type (its type is lowered at its uses): every removed name
            // in it is checked so (its names are type paths)
            if !own(&i) {
                continue;
            }
            let alias_item = prog.def(d).kind == DefKind::TypeAlias;
            if let Some((g, at)) = syms.iter().filter(|(g, _)| alias_item || prog.def(*g).kind == DefKind::TypeAlias).find_map(|&(g, sym)| {
                let name = prog.syms.str(sym).as_bytes();
                (0..decl.len()).find(|&k| decl[k].1 == name && gone_use(k, sym)).map(|k| (g, decl[k].0))
            }) {
                out.push(report(g, at));
            }
        }
    }
    (out, moved)
}

pub(super) fn child_items(ast: &crate::ast::Ast, k: &crate::ast::ItemKind) -> Vec<crate::ast::ItemId> {
    use crate::ast::ItemKind::*;
    match k {
        Trait(r) => ast.list(ast.row(*r).items).to_vec(),
        Impl(r) => ast.list(ast.row(*r).items).to_vec(),
        Mod(crate::ast::Opt::Some(items)) => ast.list(*items).to_vec(),
        ForeignMod(r) => ast.list(ast.row(*r).items).to_vec(),
        _ => Vec::new(),
    }
}

pub(super) fn spacing_free(text: &str) -> String {
    let word = |c: char| c == '_' || c.is_alphanumeric();
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.chars() {
        if c.is_whitespace() { gap = true; continue; }
        if gap && out.chars().last().is_some_and(word) && word(c) { out.push(' '); }
        gap = false;
        out.push(c);
    }
    out
}

/// An expanded trait impl belongs to the ADT that requested it. Follow expansion edges
/// only as far as that item: following all the way to authored text loses a deriving ADT
/// that was itself made by a macro. Neither the expansion's offsets nor its header's
/// tokenization are part of its identity.
pub(super) fn derive_owners(pf: &crate::parser::ParsedFile) -> Vec<Option<(usize, String)>> {
    use crate::ast::{ItemKind, Ty};
    let ast = &pf.ast;
    let mut owners = Vec::new();
    for (i, it) in ast.items.iter().enumerate() {
        if !matches!(it.kind, ItemKind::Struct(..) | ItemKind::Enum(..) | ItemKind::Union(..)) { continue; }
        owners.push((it.lo, it.hi, i));
    }
    owners.sort_unstable();
    let mut regions: Vec<_> = pf.exp_map.iter().collect();
    for part in pf.parts() { regions.extend(part.exp_map.iter()); }
    regions.sort_unstable();
    ast.items.iter().map(|it| {
        let ItemKind::Impl(row) = it.kind else { return None };
        let imp = ast.row(row);
        let trait_ = imp.trait_.get()?;
        let Ty::Path(self_ty) = ast.ty(imp.self_ty) else { return None };
        let name = pf.seg_text(*ast.segs(self_ty.segs).last()?);
        let mut pos = it.lo;
        loop {
            let r = regions.partition_point(|r| r.0 <= pos).checked_sub(1)?;
            let (lo, hi, call) = regions[r];
            if pos < lo || pos >= hi || call >= pos { return None; }
            pos = call;
            let next = owners.partition_point(|o| o.0 <= pos);
            let owner = next.checked_sub(1).and_then(|k| {
                let (_, end, owner) = owners[k];
                (pos < end && pf.text(ast.items[owner].name) == name).then_some(owner)
            }).or_else(|| {
                // Hosted derives point at the first `#`, before Item::lo. Read that
                // attribute prefix from bytes: Attr's token indices may have no stored
                // tokens in this representation. Only whole outer attributes may intervene.
                let &(start, _, owner) = owners.get(next)?;
                if pf.text(ast.items[owner].name) != name { return None; }
                let mut tokens = Vec::new();
                crate::lexer::lex(pf.bytes(pos, start), pf.edition, &mut tokens).ok()?;
                use crate::lexer::T;
                let mut i = 0;
                while tokens.get(i).is_some_and(|t| matches!(t.kind, T::Pound | T::DocComment)) {
                    if tokens[i].kind == T::DocComment { i += 1; continue; }
                    if tokens.get(i + 1)?.kind != T::OpenBracket { return None; }
                    i += 2;
                    let mut depth = 1;
                    while depth != 0 {
                        match tokens.get(i)?.kind {
                            T::OpenBracket => depth += 1,
                            T::CloseBracket => depth -= 1,
                            T::Eof => return None,
                            _ => {}
                        }
                        i += 1;
                    }
                }
                (i != 0 && tokens.get(i)?.kind == T::Eof).then_some(owner)
            });
            if let Some(owner) = owner {
                let path = ast.segs(trait_.segs).iter().map(|s| pf.seg_text(*s)).collect::<Vec<_>>().join("::");
                return Some((owner, path));
            }
        }
    }).collect()
}

/// An item's identity across versions of a file: its container path, kind and name (impls,
/// imports and item macros by their header tokens; generated `__relax_*` names with their
/// position digits dropped), with an occurrence number for repeats. Items in fn bodies are
/// keyed by their fn. Derive impls are keyed by their deriving item and trait instead of
/// their rendered header; their methods inherit that identity.
pub(super) fn item_keys(pf: &crate::parser::ParsedFile) -> Vec<String> {
    use crate::ast::ItemKind;
    let ast = &pf.ast;
    let mut key: Vec<Option<String>> = vec![None; ast.items.len()];
    let derives = derive_owners(pf);
    fn name_of(pf: &crate::parser::ParsedFile, it: &crate::ast::Item) -> String {
        let n = String::from_utf8_lossy(&pf.src[it.name.lo as usize..it.name.hi as usize]).into_owned();
        if n.starts_with("__relax_") {
            // generated (hidden length consts): their names carry byte positions
            let mut out = String::new();
            let mut digits = false;
            for c in n.chars() {
                if c.is_ascii_digit() {
                    if !digits {
                        out.push('N');
                    }
                    digits = true;
                } else {
                    out.push(c);
                    digits = false;
                }
            }
            out
        } else {
            n
        }
    }
    fn walk(pf: &crate::parser::ParsedFile, items: &[crate::ast::ItemId], prefix: &str, derives: &[Option<(usize, String)>], key: &mut Vec<Option<String>>) {
        let ast = &pf.ast;
        for &iid in items {
            // The position-ordered pass below keys the deriving item before its output,
            // including block-local ADTs that the root item walk does not visit.
            if derives[iid.0 as usize].is_some() { continue; }
            let it = ast.item(iid);
            let kids = child_items(ast, &it.kind);
            let holes: Vec<(u32, u32)> = kids.iter().map(|c| (lo_with_attrs(pf, &ast.items[c.0 as usize]), ast.items[c.0 as usize].hi)).collect();
            let head = match &it.kind {
                ItemKind::Impl { .. } | ItemKind::Use { .. } | ItemKind::Mac(_) | ItemKind::ForeignMod(..) | ItemKind::ExternCrate(_) => {
                    let mut head = String::new();
                    for t in toks(pf, it.lo, it.hi, &holes) {
                        if !head.is_empty() { head.push(' '); }
                        head.push_str(&String::from_utf8_lossy(t));
                    }
                    spacing_free(&head)
                }
                _ => name_of(pf, it),
            };
            let k = format!("{}/{} {}", prefix, kind_name(&it.kind), head);
            key[iid.0 as usize] = Some(k.clone());
            walk(pf, &kids, &k, derives, key);
        }
    }
    walk(pf, &ast.root_items, "", &derives, &mut key);
    trace_count("classify_unreached", key.iter().filter(|k| k.is_none()).count());
    let mut order: Vec<usize> = (0..ast.items.len()).collect();
    order.sort_unstable_by_key(|&i| (ast.items[i].lo, std::cmp::Reverse(ast.items[i].hi), i));
    let mut holders: Vec<usize> = Vec::new();
    for i in order {
        let it = &ast.items[i];
        while let Some(&top) = holders.last() {
            let o = &ast.items[top];
            if o.lo <= it.lo && it.hi <= o.hi { break; }
            holders.pop();
        }
        if key[i].is_none() {
            if let Some((owner, trait_)) = &derives[i] {
                let k = format!("{}/derive impl {}", key[*owner].as_ref().expect("deriving item precedes its expansion"), trait_);
                key[i] = Some(k.clone());
                walk(pf, &child_items(ast, &it.kind), &k, &derives, &mut key);
            } else {
                let owner = holders.last().and_then(|&top| key[top].clone()).unwrap_or_default();
                key[i] = Some(format!("{}{{}}/{} {}", owner, kind_name(&it.kind), name_of(pf, it)));
            }
        }
        holders.push(i);
    }
    // repeats (cfg'd alternatives, identical imports): numbered in order
    let key: Vec<String> = key.into_iter().map(Option::unwrap).collect();
    let mut seen: crate::fxhash::HashMap<&str, u32> = Default::default();
    let numbers: Vec<u32> = key.iter().map(|k| { let n = seen.entry(k.as_str()).or_insert(0); *n += 1; *n }).collect();
    key.into_iter().zip(numbers).map(|(mut k, n)| { k.push('#'); k.push_str(&n.to_string()); k }).collect()
}

/// Authored top-level boundaries only. Lexing stops at an unfinished literal/comment;
/// no synthetic token or bracket is ever passed to the Rust parser.
pub(super) fn rust_spans(src: &[u8], edition: u16) -> Vec<(usize, usize)> {
    use crate::lexer::T;
    let mut toks = Vec::new();
    let _ = crate::lexer::lex(src, edition, &mut toks);
    let mut stack = Vec::new();
    let mut spans = Vec::new();
    let mut start = 0;
    let mut semi_item = false;
    for t in toks {
        match t.kind {
            T::KwConst | T::KwStatic | T::KwType | T::KwUse if stack.is_empty() => semi_item = true,
            // `const fn` and `const impl` have brace boundaries.
            T::KwFn | T::KwImpl if stack.is_empty() => semi_item = false,
            T::OpenBrace | T::OpenParen | T::OpenBracket => stack.push(t.kind),
            T::CloseBrace | T::CloseParen | T::CloseBracket => {
                let want = match t.kind {
                    T::CloseBrace => T::OpenBrace,
                    T::CloseParen => T::OpenParen,
                    _ => T::OpenBracket,
                };
                if stack.pop() != Some(want) { break; }
                if stack.is_empty() && t.kind == T::CloseBrace && !semi_item {
                    spans.push((start, t.hi as usize));
                    start = t.hi as usize;
                }
            }
            T::Semi if stack.is_empty() => {
                spans.push((start, t.hi as usize));
                start = t.hi as usize;
                semi_item = false;
            }
            _ => {}
        }
    }
    spans
}

pub(crate) fn complete_prefix(sess: &std::sync::Arc<crate::Session>, _path: &str, src: &[u8], edition: u16) -> Vec<u8> {
    let mut text = Vec::new();
    for (lo, hi) in rust_spans(src, edition) {
        if crate::parser::parse_owned(sess, src[lo..hi].to_vec(), edition).is_ok() {
            text.extend_from_slice(&src[lo..hi]);
            text.push(b'\n');
        }
    }
    text
}

/// Compose complete authored items over the running file. Missing identities are retained:
/// absence in a prefix is not a deletion, including after a reorder or an unfinished header.
pub(super) fn compose_partial(prog: &Program, old_file: u32, new_src: &[u8]) -> Option<(Vec<u8>, usize)> {
    let sess = &prog.session;
    let started = Instant::now();
    let old = &prog.files[old_file as usize];
    let path = &prog.file_paths[old_file as usize];
    let mut text = complete_prefix(sess, path, new_src, old.edition);
    let parsed = prog.parse_version(old_file, path, text.clone()).ok()?;
    let keys = item_keys(&parsed.pf);
    let keys: std::collections::HashSet<_> = parsed.pf.ast.root_items.iter().map(|i| &keys[i.0 as usize]).collect();
    let old_keys = item_keys(old);
    let positions = root_positions(old);
    let mut kept = 0;
    // Spans come from authored text, preserving attributes and macro invocations (AST spans
    // may point into expansion text). Match all root identities produced by that span.
    for (lo, hi) in rust_spans(&old.src[..old.src_len as usize], old.edition) {
        let a = positions.partition_point(|p| p.0 < lo);
        let b = positions.partition_point(|p| p.0 < hi);
        let roots = &positions[a..b];
        if roots.is_empty() || roots.iter().any(|&(_, i)| !keys.contains(&old_keys[i])) {
            text.extend_from_slice(&old.src[lo..hi]);
            text.push(b'\n');
            kept += 1;
        }
    }
    prog.parse_version(old_file, path, text.clone()).ok()?;
    if stream_timing() {
        eprintln!("relax stream: compose_partial {} bytes {:.3} ms", new_src.len(), ms(started));
    }
    Some((text, kept))
}
