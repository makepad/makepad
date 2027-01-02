//! `unused_imports` (rustc_resolve/src/check_unused.rs): `use` declarations nothing refers to.
//!
//! rustc records, while resolving names, which import each resolution went through. Relax
//! resolves imports to their targets without keeping the import a path went through, so the use
//! of an import is read from the names written in its scope instead: an import is used when its
//! name appears as a path (or single identifier) in the module or block it was declared in
//! (macro expansions count at their call site, other imports count through the first segment of
//! their path), when it names a trait whose methods a body calls, or when a path of the crate
//! reaches it as `self::` / `super::` / `crate::`. A name written where it could be shadowed
//! (a local variable, a generic parameter) still counts as a use: the lint never reports an
//! import rustc would call used.
//!
//! Imports exported from the crate (`pub use` reachable from the root) are never reported;
//! the message and the spans follow rustc's (`unused import: `a::b``, one span per unused leaf
//! of the use tree). Check-only; `makepad run` never calls this.

use crate::ast::*;
use crate::lint::{self, Lint};
use crate::program::{DefId, DefKind, Program, NO_DEF};
use crate::tcx::Tcx;
use crate::lexer::T;
use std::borrow::Cow;
use crate::fxhash::{HashMap, HashSet};

pub const UNUSED_IMPORTS: Lint = lint::lint("unused_imports");
pub const REDUNDANT_IMPORTS: Lint = lint::lint("redundant_imports");
pub const UNUSED_EXTERN_CRATES: Lint = lint::lint("unused_extern_crates");

/// Per checked crate, the traits one of whose methods its bodies call (collected with the bodies):
/// a call in one crate is no use of another crate's import. None outside a check (from its
/// `reset` to its take): a body linted then (a live save's) adds nothing.
static METHOD_TRAITS: relax_session::sync::Mutex<Option<HashMap<u32, HashSet<DefId>>>> = relax_session::sync::Mutex::new(None);

pub fn reset() {
    *METHOD_TRAITS.lock().unwrap_or_else(|e| e.into_inner()) = Some(HashMap::default());
}

/// The traits each checked crate's bodies call methods of, taken once the bodies are checked.
pub fn take_method_traits() -> HashMap<u32, HashSet<DefId>> {
    METHOD_TRAITS.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default()
}

/// Publishes captured trait uses while a check owns the sink, as the original recorders do.
pub fn merge_method_traits(traits: Vec<(u32, DefId)>) {
    if traits.is_empty() { return; }
    if let Some(m) = METHOD_TRAITS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        for (krate, t) in traits { m.entry(krate).or_default().insert(t); }
    }
}

/// A method or associated item a body of crate `krate` resolved to: its trait counts as used
/// in that crate.
pub fn note_method(prog: &Program, tcx: &Tcx, krate: u32, d: DefId) {
    let def = prog.def(d);
    if def.parent == NO_DEF { return; }
    let t = match prog.def(def.parent).kind {
        DefKind::Trait => def.parent,
        DefKind::Impl => match tcx.impl_trait(prog, def.parent) { Some(t) => t, None => return },
        _ => return,
    };
    if !crate::body_facts::record(|f| f.method_traits.push((krate, t))) {
        if let Some(m) = METHOD_TRAITS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.entry(krate).or_default().insert(t); }
    }
}

/// The traits in scope at code of module `m` (its block scopes up to the item's module: what it
/// binds, its `as _` imports, what its globs bring) that have an item `item` (rustc_resolve
/// trait_may_have_item) are used by crate `krate`'s bodies.
pub fn note_scope_traits(prog: &Program, krate: u32, m: u32, item: &str) {
    let Some(item) = prog.syms.get(item) else { return };
    let has_item = |t: DefId| prog.traits[prog.def(t).sub as usize].iter().any(|&v| prog.def(v).name == item);
    let mut traits: Vec<DefId> = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    let mut s = Some(m);
    while let Some(mi) = s {
        stack.push(mi);
        s = prog.mods[mi as usize].lexical_parent;
    }
    let mut seen: HashSet<u32> = HashSet::default();
    while let Some(mi) = stack.pop() {
        if !seen.insert(mi) { continue; }
        let md = &prog.mods[mi as usize];
        traits.extend(md.types.values().copied().filter(|&t| prog.def(t).kind == DefKind::Trait && has_item(t)));
        traits.extend(md.anon_traits().iter().map(|&(t, _)| t).filter(|&t| has_item(t)));
        for &(g, _) in md.globs() { if prog.def(g).kind == DefKind::Mod { stack.push(prog.def(g).sub); } }
    }
    if !crate::body_facts::record(|f| f.method_traits.extend(traits.iter().map(|&t| (krate, t)))) {
        if let Some(m) = METHOD_TRAITS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.entry(krate).or_default().extend(traits); }
    }
}

/// A name a file writes as a macro (`name!(..)`, or inside an attribute: `#[name]`,
/// `#[derive(name)]`) and where it is written. The text is the file's.
struct Ident<'a> {
    /// the call site for tokens of macro expansions
    site: u32,
    name: Cow<'a, str>,
    /// written after `::` (`m1::name`)
    prefixed: bool,
    /// the segments before it (`crate::kit::name`: `crate`, `kit`); empty without a prefix
    path: Vec<Cow<'a, str>>,
}

struct FileTokens<'a> {
    /// the macro names by site position (outside `use` items)
    idents: Vec<Ident<'a>>,
}

fn scan_tokens(prog: &Program, file: u32) -> FileTokens<'_> {
    let pf = &prog.files[file as usize];
    let mut idents = Vec::new();
    // (tokens come in position order: their call sites are found walking forward)
    let mut sites = pf.diagnostic_positions();
    // the file's own tokens, then its macro expansions' (they follow its Eof) and the expansions
    // of its lazily parsed bodies (derive output among them): what an expansion writes is written
    // at its call site, as rustc resolves a derive's output in the item's scope
    let mut kinds: Vec<(T, u32, u32)> = Vec::new();
    for t in pf.toks.iter().chain(pf.parts().flat_map(|p| p.toks.iter())) {
        if t.kind != T::Eof { kinds.push((t.kind, t.lo, t.hi)); }
    }
    let text = |k: usize| -> Cow<'_, str> { String::from_utf8_lossy(pf.bytes(kinds[k].1, kinds[k].2)) };
    let mut in_use = false;
    // the token index a macro call's arguments end at: names there may be pasted into paths
    let mut mac_end = 0usize;
    // the token index an attribute's brackets end at
    let mut attr_end = 0usize;
    // inside `#[macro_use(..)]`: the names listed are no uses
    let mut in_macro_use = false;
    for k in 0..kinds.len() {
        if k >= mac_end && matches!(kinds[k].0, T::Ident | T::RawIdent) && k + 2 < kinds.len() && kinds[k + 1].0 == T::Not && matches!(kinds[k + 2].0, T::OpenParen | T::OpenBracket | T::OpenBrace) {
            let mut depth = 0i32;
            let mut e = k + 2;
            while e < kinds.len() {
                match kinds[e].0 { T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1, T::CloseParen | T::CloseBracket | T::CloseBrace => { depth -= 1; if depth == 0 { break; } } _ => {} }
                e += 1;
            }
            mac_end = e;
        }
        let (kind, lo, _) = kinds[k];
        if k >= attr_end && kind == T::Pound {
            let o = if k + 1 < kinds.len() && kinds[k + 1].0 == T::Not { k + 2 } else { k + 1 };
            if o < kinds.len() && kinds[o].0 == T::OpenBracket {
                let mut depth = 0i32;
                let mut e = o;
                while e < kinds.len() {
                    match kinds[e].0 { T::OpenParen | T::OpenBracket | T::OpenBrace => depth += 1, T::CloseParen | T::CloseBracket | T::CloseBrace => { depth -= 1; if depth == 0 { break; } } _ => {} }
                    e += 1;
                }
                attr_end = e;
                in_macro_use = o + 1 < kinds.len() && text(o + 1) == "macro_use";
            }
        }
        // the paths of a `use` item are no uses
        if in_use {
            if kind == T::Semi { in_use = false; }
            continue;
        }
        match kind {
            T::KwUse => in_use = true,
            T::Ident | T::RawIdent | T::KwSelfValue | T::KwSuper | T::KwCrate => {
                let prev = if k > 0 { Some(kinds[k - 1].0) } else { None };
                if prev == Some(T::Dot) && k >= mac_end { continue; }
                if in_macro_use && k < attr_end { continue; }
                let mac = k < attr_end || (k + 2 < kinds.len() && kinds[k + 1].0 == T::Not && matches!(kinds[k + 2].0, T::OpenParen | T::OpenBracket | T::OpenBrace));
                // (only a macro's name is read: the others are no work)
                if !mac { continue; }
                let name = match text(k) {
                    Cow::Borrowed(n) => Cow::Borrowed(n.strip_prefix("r#").unwrap_or(n)),
                    Cow::Owned(n) => Cow::Owned(n.strip_prefix("r#").map(str::to_string).unwrap_or(n)),
                };
                let prefixed = prev == Some(T::PathSep) && k >= 2;
                let mut path = Vec::new();
                let mut j = k;
                while j >= 2 && kinds[j - 1].0 == T::PathSep && matches!(kinds[j - 2].0, T::Ident | T::RawIdent | T::KwSelfValue | T::KwSuper | T::KwCrate) {
                    path.push(text(j - 2));
                    j -= 2;
                }
                path.reverse();
                idents.push(Ident { site: sites.at(lo), name, prefixed, path });
            }
            T::RawBody => {
                // the unparsed body of a macro: its words are names written at the call
                let site = sites.at(lo);
                let bytes: &[u8] = pf.bytes(kinds[k].1, kinds[k].2);
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                        let s = i;
                        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') { i += 1; }
                        let mut p = s;
                        while p > 0 && bytes[p - 1].is_ascii_whitespace() { p -= 1; }
                        // a method or field name is no path
                        if p > 0 && bytes[p - 1] == b'.' { continue; }
                        let mut a = i;
                        while a < bytes.len() && bytes[a].is_ascii_whitespace() { a += 1; }
                        if !(a < bytes.len() && bytes[a] == b'!' && bytes.get(a + 1) != Some(&b'=')) { continue; }
                        let prefix = if p >= 2 && &bytes[p - 2..p] == b"::" {
                            let mut e = p - 2;
                            while e > 0 && bytes[e - 1].is_ascii_whitespace() { e -= 1; }
                            let mut b = e;
                            while b > 0 && (bytes[b - 1].is_ascii_alphanumeric() || bytes[b - 1] == b'_') { b -= 1; }
                            Some(String::from_utf8_lossy(&bytes[b..e]))
                        } else { None };
                        idents.push(Ident { site, name: String::from_utf8_lossy(&bytes[s..i]), prefixed: prefix.is_some(), path: prefix.into_iter().collect() });
                    } else {
                        i += 1;
                    }
                }
            }
            _ => {}
        }
    }
    idents.sort_by_key(|i| i.site);
    FileTokens { idents }
}

/// A leaf of a use tree: what it imports and the source range of the tree node.
struct Leaf {
    /// the name it binds in the scope (None: `as _` or an unnameable glob)
    name: Option<String>,
    glob: bool,
    empty: bool,
    /// written `as _`
    under: bool,
    span: (u32, u32),
    /// the leaf's path as segments (for resolving the target)
    segs: Vec<PathSeg>,
}

fn leaves(prog: &Program, file: u32, ast: &Ast, t: &UseTree, start: u32, item_hi: u32, prefix: &mut Vec<PathSeg>, out: &mut Vec<Leaf>) {
    let pf = &prog.files[file as usize];
    match *t {
        UseTree::Name(seg, rename) => {
            let mut segs = prefix.clone();
            segs.push(seg);
            let end = rename.get().map_or(ast.seg_name(seg).hi, |r| r.hi);
            let name = match rename.get() {
                Some(r) => { let n = pf.text(r); if n == "_" { None } else { Some(n.to_string()) } }
                None => {
                    if ast.seg_kind(seg) == SegKind::SelfValue { prefix.last().map(|s| pf.seg_text(*s).to_string()) } else { Some(pf.seg_text(seg).to_string()) }
                }
            };
            let under = rename.get().is_some_and(|r| pf.text(r) == "_");
            out.push(Leaf { name, glob: false, empty: false, under, span: (start, end), segs });
        }
        UseTree::Path(seg, child) => {
            prefix.push(seg);
            let c = *ast.use_tree(child);
            leaves(prog, file, ast, &c, start, item_hi, prefix, out);
            prefix.pop();
        }
        UseTree::Glob => {
            // `*` has no segment of its own: ends at the last segment's end + `::*`
            let end = prefix.last().map_or(start, |s| ast.seg_name(*s).hi);
            out.push(Leaf { name: None, glob: true, empty: false, under: false, span: (start, end + 3) , segs: prefix.clone() });
        }
        UseTree::Group(l) => {
            if ast.list(l).is_empty() {
                // `use a::{};` imports nothing: unused, as a whole
                out.push(Leaf { name: None, glob: false, empty: true, under: false, span: (start, item_hi) , segs: prefix.clone() });
            }
            for c in ast.list(l) {
                // a nested tree starts at its own first segment
                let s = first_pos(ast, c).unwrap_or(start);
                leaves(prog, file, ast, c, s, item_hi, prefix, out);
            }
        }
    }
}

fn ast_item_lo(prog: &Program, d: DefId) -> u32 {
    let def = prog.def(d);
    prog.files[def.file as usize].ast.item(def.item).lo
}

fn first_pos(ast: &Ast, t: &UseTree) -> Option<u32> {
    match *t {
        UseTree::Name(seg, _) | UseTree::Path(seg, _) => Some(ast.seg_name(seg).lo),
        UseTree::Group(l) => ast.list(l).first().and_then(|c| first_pos(ast, c)),
        UseTree::Glob => None,
    }
}

struct Scope<'a> {
    /// the module (or fn, for a block) whose attributes decide the lint level
    def: DefId,
    module: u32,
    /// a block of a body (its `self::` is the module around it)
    block: bool,
    file: u32,
    /// the byte ranges names in this scope are written in
    ranges: Vec<(u32, u32)>,
    items: Vec<ItemId>,
    ast: &'a Ast,
}

/// The macros the body of the `macro_rules!` called `name` invokes (`other!(..)`): the
/// invocation of a macro is a use of the names its expansion invokes in the caller's scope.
fn body_macro_calls(prog: &Program, name: &str, out: &mut Vec<String>) {
    use crate::macros::{Nodes, RuleSet, TNode};
    fn walk(rules: &RuleSet, nodes: Nodes, out: &mut Vec<String>) {
        let mut prev: Option<&str> = None;
        for n in rules.body(nodes) {
            match *n {
                TNode::Tok(t) => {
                    let kind = rules.tok(t).kind;
                    if kind == crate::lexer::T::Not { if let Some(p) = prev { out.push(p.to_string()); } }
                    prev = if matches!(kind, crate::lexer::T::Ident | crate::lexer::T::RawIdent) { Some(rules.tok_text(t)) } else { None };
                }
                TNode::Rep { nodes, .. } | TNode::Group { nodes, .. } => { walk(rules, nodes, out); prev = None; }
                _ => prev = None,
            }
        }
    }
    for d in prog.macros.defs.get(name).into_iter().flatten() {
        for arm in d.rules.arms() { walk(&d.rules, arm.body, out); }
    }
}

/// `names` and every macro name their expansions invoke in turn.
fn macro_closure(prog: &Program, names: &mut HashSet<String>) {
    let mut todo: Vec<String> = names.iter().cloned().collect();
    while let Some(n) = todo.pop() {
        let mut calls = Vec::new();
        body_macro_calls(prog, &n, &mut calls);
        for c in calls { if names.insert(c.clone()) { todo.push(c); } }
    }
}

/// One checked crate's imports (`c`: its modules and definitions; `traits`: the traits its bodies
/// call methods of).
///
/// Only when the program recorded its import uses (`import_uses_recorded`): a check whose load
/// did not (a test's run of its own binary, a run) has no unused import to tell.
/// How `check` makes a crate's reports. A report the recorded import uses decide (an import or an
/// `extern crate` judged unused) is a candidate when it says something: a warning, an error, a met
/// expectation. Those uses are the ones the check recorded, plus the stored verdicts' of the
/// bodies it replayed (compiler/src/check_bodies.rs); a stored verdict that lacks a use would
/// make a false report, so a crate with replayed bodies reports none on their word alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Judge {
    /// Every body of the crate was checked here: its reports.
    Report,
    /// Bodies of the crate were replayed: with a candidate, nothing is reported (the replayed
    /// bodies are checked, then `Recheck`); without one, its reports.
    Defer,
    /// The replayed bodies checked after all: its reports.
    Recheck,
}

/// A crate's reports, made once its imports are judged.
struct Reports<'p> {
    prog: &'p Program,
    judge: Judge,
    pending: Vec<(DefId, Vec<Attr>, &'static Lint, u32, u32, String)>,
    /// "path:line:col: message" of each candidate (`Judge`), when judged
    candidates: Vec<String>,
}

impl Reports<'_> {
    /// A report; `by_uses`: the recorded import uses decided it.
    fn emit(&mut self, def: DefId, attrs: Vec<Attr>, lint: &'static Lint, file: u32, pos: u32, msg: String, by_uses: bool) {
        if by_uses && self.judge != Judge::Report {
            let spec = lint::level_at(self.prog, def, &attrs, lint, file, pos);
            if spec.level != lint::Level::Allow || spec.expect.is_some() {
                let (l, c) = self.prog.files[file as usize].line_col(pos);
                self.candidates.push(format!("{}:{}:{}: {}", self.prog.file_paths[file as usize], l, c, msg));
            }
        }
        self.pending.push((def, attrs, lint, file, pos, msg));
    }
}

/// A crate's scopes and the macro names written in each: what the import lint reads of the text
/// alone, no recorded use.
pub(crate) struct Written<'a> {
    scopes: Vec<Scope<'a>>,
    names: Vec<Cow<'a, HashSet<String>>>,
}

/// What `written` reads of one file's scopes (its modules' and its bodies' blocks), kept by a
/// resident check (`written_cached`): an edit makes it again only for the files it changed.
#[derive(Default)]
pub struct FileWritten {
    /// the file versions it read: its own, and an out-of-line module's declaring file
    deps: Vec<u32>,
    scopes: Vec<OwnedScope>,
    /// each scope's macro names (`macro_closure`'s, before what reaches its module is added)
    names: Vec<HashSet<String>>,
    /// the macro names its scopes write by path (`m::name!`): the module the path reaches
    by_path: Vec<(u32, String)>,
}

/// A `Scope` without its file's syntax.
struct OwnedScope {
    def: DefId,
    module: u32,
    block: bool,
    file: u32,
    ranges: Vec<(u32, u32)>,
    items: Vec<ItemId>,
}

impl OwnedScope {
    fn scope<'a>(&self, prog: &'a Program) -> Scope<'a> {
        Scope { def: self.def, module: self.module, block: self.block, file: self.file, ranges: self.ranges.clone(), items: self.items.clone(), ast: &prog.files[self.file as usize].ast }
    }
}

/// One scope of `scope_parts`: its names, the names it writes by path, and the file versions it read.
struct ScopePart<'a> {
    scope: Scope<'a>,
    names: HashSet<String>,
    by_path: Vec<(u32, String)>,
    deps: [u32; 2],
}

/// The file module `m`'s items are in (`module_items`').
fn module_file(prog: &Program, m: u32) -> u32 {
    let md = &prog.mods[m as usize];
    if md.parent_mod.is_none() { return md.file; }
    let d = prog.def(md.def);
    match prog.files[d.file as usize].ast.item(d.item).kind {
        ItemKind::Mod(crate::ast::Opt::Some(_)) => d.file,
        _ => md.file,
    }
}

/// Each of `ranges` at its call site: (`diagnostic_pos(lo)`, `diagnostic_pos(hi - 1) + 1`), the
/// empty ones left out. The positions are asked of one forward cursor in rising order (a scope's
/// ranges are in source order; a scope that is not is sorted first): asked one by one, each
/// position in a macro's expansion scanned the file's expansion table from its start.
fn call_site_ranges(pf: &crate::parser::ParsedFile, ranges: &[(u32, u32)]) -> Vec<(u32, u32)> {
    // the positions asked, two per range: (position, its slot)
    let mut asked: Vec<(u32, usize)> = Vec::with_capacity(ranges.len() * 2);
    for (i, &(lo, hi)) in ranges.iter().enumerate() {
        asked.push((lo, i * 2));
        asked.push((hi.saturating_sub(1), i * 2 + 1));
    }
    if !asked.is_sorted_by_key(|a| a.0) { asked.sort_by_key(|a| a.0); }
    let mut at = vec![0u32; asked.len()];
    let mut sites = pf.diagnostic_positions();
    for &(pos, slot) in &asked { at[slot] = sites.at(pos); }
    (0..ranges.len()).map(|i| (at[i * 2], at[i * 2 + 1].saturating_add(1))).filter(|&(lo, hi)| hi > lo).collect()
}

/// `check`'s first part, which may run beside other passes; None: the lint does not run.
pub(crate) fn written<'a>(prog: &'a Program, c: &crate::lint_dead::CrateItems) -> Option<Written<'a>> {
    if !lint::enabled() || !prog.import_uses_recorded() { return None; }
    // the lint's own lookups are no uses of what they find (`check`)
    let _quiet = crate::program::QuietLookups::begin();
    let (mut scopes, mut names, mut by_path) = (Vec::new(), Vec::new(), Vec::new());
    for p in scope_parts(prog, c, None) {
        scopes.push(p.scope);
        names.push(Cow::Owned(p.names));
        by_path.extend(p.by_path);
    }
    Some(crate_written(prog, c, scopes, names, by_path))
}

/// `written`, its files' parts kept in `cache` (by file version): the parts of the files an edit
/// made new versions of (or that read one) are made again, the others' reused.
pub(crate) fn written_cached<'a>(prog: &'a Program, c: &crate::lint_dead::CrateItems, cache: &'a mut HashMap<u32, FileWritten>) -> Option<Written<'a>> {
    if !lint::enabled() || !prog.import_uses_recorded() { cache.clear(); return None; }
    let _quiet = crate::program::QuietLookups::begin();
    let mut pt = crate::lint_dead::PartTimes::new("lint_imports::written_cached");
    // the files the crate's scopes can be in
    let mut files: HashSet<u32> = HashSet::default();
    for &m in &c.mods {
        if prog.mods[m as usize].lexical_parent.is_none() { files.insert(module_file(prog, m)); }
    }
    for &d in &c.defs {
        let def = prog.def(d);
        if matches!(def.kind, DefKind::Fn | DefKind::AssocFn) && prog.is_live_def(d) { files.insert(def.file); }
    }
    cache.retain(|f, w| files.contains(f) && w.deps.iter().all(|&v| prog.is_current_version(v)));
    let missing: std::collections::HashSet<u32> = files.iter().copied().filter(|f| !cache.contains_key(f)).collect();
    pt.mark("files");
    if !missing.is_empty() {
        for &f in &missing { cache.insert(f, FileWritten { deps: vec![f], ..Default::default() }); }
        for p in scope_parts(prog, c, Some(&missing)) {
            let Some(w) = cache.get_mut(&p.scope.file) else { continue };
            for v in p.deps { if !w.deps.contains(&v) { w.deps.push(v); } }
            let sc = p.scope;
            w.scopes.push(OwnedScope { def: sc.def, module: sc.module, block: sc.block, file: sc.file, ranges: sc.ranges, items: sc.items });
            w.names.push(p.names);
            w.by_path.extend(p.by_path);
        }
    }
    pt.mark("missing files");
    let cache = &*cache;
    let mut order: Vec<u32> = cache.keys().copied().collect();
    order.sort_unstable();
    let (mut scopes, mut names, mut by_path) = (Vec::new(), Vec::new(), Vec::new());
    for f in order {
        let w = &cache[&f];
        for (sc, n) in w.scopes.iter().zip(&w.names) {
            scopes.push(sc.scope(prog));
            names.push(Cow::Borrowed(n));
        }
        by_path.extend(w.by_path.iter().cloned());
    }
    pt.mark("assembled");
    let w = crate_written(prog, c, scopes, names, by_path);
    pt.mark("crate part");
    pt.report(1);
    Some(w)
}

/// The scopes of `files` (None: every file of the crate), with the macro names written in each
/// and the ones written by path.
fn scope_parts<'a>(prog: &'a Program, c: &crate::lint_dead::CrateItems, files: Option<&std::collections::HashSet<u32>>) -> Vec<ScopePart<'a>> {
    let mut scopes: Vec<Scope> = Vec::new();
    let mut deps: Vec<[u32; 2]> = Vec::new();
    for &m in &c.mods {
        let md = &prog.mods[m as usize];
        if md.lexical_parent.is_some() { continue; }
        if !lint::in_files(files, module_file(prog, m)) { continue; }
        let (file, items) = crate::lint_dead::module_items(prog, m);
        let ast = &prog.files[file as usize].ast;
        let mut ranges = Vec::new();
        // each kept item's range reaches back to the end of the one before it: its attributes
        // (`#[derive(Widget)]`) and doc comments are part of the scope
        let mut prev_hi = if md.parent_mod.is_none() { 0 } else { ast_item_lo(prog, md.def) };
        let test_build = prog.crates[md.krate as usize].cfg.set.iter().any(|s| s == "test");
        for &it in &items {
            let item = ast.item(it);
            match item.kind {
                // child modules have scopes of their own; `use` items are checked, not scanned
                ItemKind::Mod(_) | ItemKind::Use(_) => {}
                // a `#[test]` fn is part of the program only in a test build: there the macros it
                // calls are uses of their imports (`use ..::script_eval;` read only by a test's
                // `script_eval!(..)`; a test run called it unused)
                ItemKind::Fn(..) if !test_build && lint::has_attr(prog, file, ast.list(item.attrs), "test") => {}
                _ => ranges.push((prev_hi.min(item.lo), item.hi)),
            }
            prev_hi = item.hi;
        }
        // (an out-of-line module's first range starts at its declaration: that file is read too)
        deps.push([file, if md.parent_mod.is_none() { file } else { prog.def(md.def).file }]);
        scopes.push(Scope { def: md.def, module: m, block: false, file, ranges, items, ast });
    }
    // `use` declarations inside bodies: the block is the scope
    let blocks = crate::lint::par_split(&c.defs, c.split, |&d, found| {
        let def = *prog.def(d);
        if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) || !lint::in_files(files, def.file) { return; }
        let ast = &prog.files[def.file as usize].ast;
        let Ok(Some(b)) = prog.fn_body(def.file, def.item) else { return };
        collect_block_scopes(prog, d, def.file, ast, b, found);
    });
    deps.extend(blocks.iter().map(|sc| [sc.file, sc.file]));
    scopes.extend(blocks);
    // token sites are call-site positions; so are the ranges (code a macro wrote has its text in the
    // file's expansion area)
    for sc in scopes.iter_mut() {
        let mapped = call_site_ranges(&prog.files[sc.file as usize], &sc.ranges);
        sc.ranges.extend(mapped);
    }
    let mut tfiles: Vec<u32> = scopes.iter().map(|sc| sc.file).collect();
    tfiles.sort_unstable();
    tfiles.dedup();
    let tokens: HashMap<u32, FileTokens> = crate::lint::par_split(&tfiles, c.split, |&f, found| found.push((f, scan_tokens(prog, f)))).into_iter().collect();
    // the macro names written in each scope (`name!(..)`, `#[name]`, `#[derive(name)]`): macro
    // bindings are not resolved through the module maps, so a macro import is judged by them
    scopes.into_iter().zip(deps).map(|(sc, deps)| {
        let toks = &tokens[&sc.file];
        let mut names: HashSet<String> = HashSet::default();
        for &(lo, hi) in &sc.ranges {
            let a = toks.idents.partition_point(|i| i.site < lo);
            for id in &toks.idents[a..] {
                if id.site >= hi { break; }
                if !id.prefixed { names.insert(id.name.to_string()); }
            }
        }
        macro_closure(prog, &mut names);
        let by_path = path_reach(prog, &sc, toks);
        ScopePart { scope: sc, names, by_path, deps }
    }).collect()
}

/// `written`'s crate part: what reaches each module (the names written by path, `use` paths
/// through it, glob imports) is written in its scopes too.
fn crate_written<'a>(prog: &'a Program, c: &crate::lint_dead::CrateItems, scopes: Vec<Scope<'a>>, mut names: Vec<Cow<'a, HashSet<String>>>, by_path: Vec<(u32, String)>) -> Written<'a> {
    let mut pt = crate::lint_dead::PartTimes::new("lint_imports::crate_written");
    let reached = macro_reach(prog, c, &scopes, &names, by_path);
    pt.mark("macro_reach");
    for (si, sc) in scopes.iter().enumerate() {
        if sc.block { continue; }
        if let Some(r) = reached.get(&sc.module) { names[si].to_mut().extend(r.iter().cloned()); }
    }
    pt.mark("extend");
    pt.report(1);
    Written { scopes, names }
}

/// The crate's import lints, by the uses recorded and the names written in each scope (`w`:
/// `written`'s), made as `judge` says; the candidates judged (none with `Judge::Report`).
/// `Judge::Defer` with candidates reports nothing.
pub(crate) fn check(prog: &Program, tcx: &Tcx, c: &crate::lint_dead::CrateItems, reach: &crate::lint_dead::Reach, traits: &HashSet<DefId>, judge: Judge, w: Written<'_>) -> Vec<String> {
    // the lint's own lookups (a trait's methods, a redundant import's other binding) are no uses
    // of what they find (rustc's check_unused records none): recorded, a crate judged again
    // (`Judge::Recheck`) would find the imports this judgement looked at used
    let _quiet = crate::program::QuietLookups::begin();
    let mut out = Reports { prog, judge, pending: Vec::new(), candidates: Vec::new() };
    let Written { scopes, names: written } = w;
    for sc in &scopes {
        unused_extern_crates(prog, sc, &mut out);
    }
    // the macro names written anywhere in each crate
    let mut crate_written: HashMap<u32, HashSet<String>> = HashMap::default();
    for (si, sc) in scopes.iter().enumerate() {
        if sc.module == u32::MAX { continue; }
        crate_written.entry(prog.mods[sc.module as usize].krate).or_default().extend(written[si].iter().cloned());
    }
    for sc in &scopes {
        unused_macro_use(prog, sc, &crate_written, &mut out);
    }
    for (si, sc) in scopes.iter().enumerate() {
        let names = &written[si];
        // how often each glob (by its path as written) is imported in the scope, counted once
        // per scope when its first glob is judged
        let glob_counts: std::cell::OnceCell<HashMap<Vec<&str>, usize>> = std::cell::OnceCell::new();
        for &it in &sc.items {
            let item = sc.ast.item(it);
            let ItemKind::Use(row) = item.kind else { continue };
            if lint::external(prog, sc.file, item.lo) { continue; }
            // a declaration a macro wrote: its scope's names cannot be located
            if item.lo >= prog.files[sc.file as usize].src_len { continue; }
            let u = *sc.ast.row(row);
            let mut ls = Vec::new();
            let start = first_pos(sc.ast, &u.tree).unwrap_or(item.lo);
            leaves(prog, sc.file, sc.ast, &u.tree, start, item.hi, &mut Vec::new(), &mut ls);
            let ctx = Ctx { prog, sc, names, traits };
            let mut unused: Vec<(u32, u32)> = Vec::new();
            let mut by_uses = false;
            // `pub use` that leaves the crate cannot be judged (a glob of nothing exports nothing)
            let exported = item.vis().is_pub() && reach.defs.contains(&sc.def);
            // a glob imported again in the scope (a `pub` one overwrites a private one) is not judged
            let pf0 = &prog.files[sc.file as usize];
            let dup_glob = |l: &Leaf| -> bool {
                if !l.glob { return false; }
                let text: Vec<&str> = l.segs.iter().map(|s| pf0.seg_text(*s)).collect();
                let counts = glob_counts.get_or_init(|| scope_glob_counts(prog, sc));
                counts.get(&text).is_some_and(|&n| n > 1)
            };
            for l in &ls {
                if dup_glob(l) { continue; }
                // rustc_resolve finalize_imports: an import that did not resolve counts as used (its
                // error is the report)
                if ctx.unresolved(l, &c.unresolved) { continue; }
                if exported && !(l.glob && ctx.glob_imports_nothing(l)) && !l.empty {
                    // check_import_as_underscore: an exported `as _` import of anything but a
                    // trait binds nothing a user can name
                    if l.under && !ctx.is_trait_import(l) { unused.push(l.span); }
                    continue;
                }
                if !ctx.leaf_used(l) {
                    unused.push(l.span);
                    by_uses = true;
                }
            }
            let _ = tcx;
            if !exported && !item.vis().is_pub() {
                for l in &ls {
                    if !unused.contains(&l.span) && ctx.redundant(l) {
                        let pf = &prog.files[sc.file as usize];
                        let attrs = sc.ast.list(item.attrs).to_vec();
                        let name = l.name.as_deref().unwrap_or("");
                        let _ = pf;
                        out.emit(sc.def, attrs, &REDUNDANT_IMPORTS, sc.file, l.span.0, format!("the item `{}` is imported redundantly", name), false);
                    }
                }
            }
            if unused.is_empty() { continue; }
            let pf = &prog.files[sc.file as usize];
            let mut snippets: Vec<String> = unused.iter().map(|&(a, b)| format!("`{}`", String::from_utf8_lossy(pf.bytes(a, b)).trim_end_matches(|c: char| c == ';' || c.is_whitespace()))).collect();
            snippets.sort_unstable();
            let list = match snippets.len() {
                1 => snippets[0].clone(),
                2 => format!("{} and {}", snippets[0], snippets[1]),
                n => format!("{}, and {}", snippets[..n - 1].join(", "), snippets[n - 1]),
            };
            let msg = format!("unused import{}: {}", if snippets.len() == 1 { "" } else { "s" }, list);
            let attrs = sc.ast.list(item.attrs).to_vec();
            out.emit(sc.def, attrs, &UNUSED_IMPORTS, sc.file, unused[0].0, msg, by_uses);
        }
    }
    if judge == Judge::Defer && !out.candidates.is_empty() { return out.candidates; }
    for (def, attrs, lint, file, pos, msg) in out.pending {
        lint::emit_in(prog, def, &attrs, lint, file, pos, &msg);
    }
    out.candidates
}

/// How often each glob import (by its path as written) appears among the `use` items of a scope:
/// a glob imported more than once is not judged. One pass over the scope's `use` items.
fn scope_glob_counts<'a>(prog: &'a Program, sc: &Scope<'a>) -> HashMap<Vec<&'a str>, usize> {
    let pf = &prog.files[sc.file as usize];
    let mut counts: HashMap<Vec<&str>, usize> = HashMap::default();
    for &o in &sc.items {
        let oi = sc.ast.item(o);
        let ItemKind::Use(r) = oi.kind else { continue };
        let u = *sc.ast.row(r);
        let mut ls = Vec::new();
        leaves(prog, sc.file, sc.ast, &u.tree, first_pos(sc.ast, &u.tree).unwrap_or(oi.lo), oi.hi, &mut Vec::new(), &mut ls);
        for l in ls.iter().filter(|l| l.glob) { *counts.entry(l.segs.iter().map(|s| pf.seg_text(*s)).collect()).or_default() += 1; }
    }
    counts
}

/// `unused_extern_crates` (check_unused.rs report_unused_extern_crate_items, the fully unused
/// case): an `extern crate` item nothing resolved through, neither its module binding nor (a
/// renamed one at the crate root) its extern prelude entry.
fn unused_extern_crates(prog: &Program, sc: &Scope<'_>, out: &mut Reports<'_>) {
    if sc.block || sc.module == u32::MAX { return; }
    let krate = prog.mods[sc.module as usize].krate;
    let ast = sc.ast;
    for &it in &sc.items {
        let item = ast.item(it);
        let ItemKind::ExternCrate(rename) = item.kind else { continue };
        if item.vis().is_pub() || lint::external(prog, sc.file, item.lo) || item.lo >= prog.files[sc.file as usize].src_len { continue; }
        // attributes (`#[macro_use]`) may have semantics a removal loses
        if !ast.list(item.attrs).is_empty() { continue; }
        let pf = &prog.files[sc.file as usize];
        let shown = pf.text(item.name).to_string();
        if shown == "self" { continue; }
        let bind_text = rename.get().map_or(shown.clone(), |r| pf.text(r).to_string());
        if bind_text.starts_with('_') { continue; }
        let bind = prog.syms.intern_late(&bind_text);
        let root = prog.crates[krate as usize].root_mod == sc.module;
        let used = prog.import_binding_used(sc.module, bind) || (rename.is_some() && root && prog.extern_prelude_used(krate, bind));
        if used { continue; }
        let attrs = ast.list(item.attrs).to_vec();
        out.emit(sc.def, attrs, &UNUSED_EXTERN_CRATES, sc.file, item.lo, "unused extern crate".to_string(), true);
    }
}

/// The names other modules reach module `m`'s bindings by, beyond the ones written in `m`.
/// rustc records the import each macro resolution went through; Relax's macro scopes are flat
/// name tables, so the reach is read from what is written: `name!` in a module that glob-imports
/// `m` (`use super::*`, transitively through glob re-imports), a macro call by path that resolves
/// to `m` (`crate::kit::name!(..)`), and a `use` whose path goes through `m`
/// (`use crate::codec::{name, ..}` reaching `pub(crate) use name;`).
/// The macro names scope `sc` writes by path (`m::name!`): the module each path reaches.
fn path_reach(prog: &Program, sc: &Scope<'_>, toks: &FileTokens<'_>) -> Vec<(u32, String)> {
    use crate::ast::SegKind;
    let mut out = Vec::new();
    if sc.module == u32::MAX { return out; }
    let seg = |t: &str| -> (SegKind, crate::program::Sym) {
        let kind = match t { "self" => SegKind::SelfValue, "super" => SegKind::Super, "crate" => SegKind::Crate, _ => SegKind::Ident };
        (kind, prog.syms.intern_late(t.strip_prefix("r#").unwrap_or(t)))
    };
    for &(lo, hi) in &sc.ranges {
        let a = toks.idents.partition_point(|i| i.site < lo);
        for id in &toks.idents[a..] {
            if id.site >= hi { break; }
            if id.path.is_empty() { continue; }
            let segs: Vec<_> = id.path.iter().map(|t| seg(t)).collect();
            if let Some(m) = prog.resolve_mod_path(sc.module, false, &segs, false, false).filter(|&d| prog.def(d).kind == DefKind::Mod).map(|d| prog.def(d).sub) {
                out.push((m, id.name.to_string()));
            }
        }
    }
    out
}

fn macro_reach(prog: &Program, c: &crate::lint_dead::CrateItems, scopes: &[Scope<'_>], written: &[Cow<'_, HashSet<String>>], by_path: Vec<(u32, String)>) -> HashMap<u32, HashSet<String>> {
    let module_of = |d: DefId| -> Option<u32> { (prog.def(d).kind == DefKind::Mod).then(|| prog.def(d).sub) };
    let mut reached: HashMap<u32, HashSet<String>> = HashMap::default();
    let mut pt = crate::lint_dead::PartTimes::new("lint_imports::macro_reach");
    // macro calls by path
    for (m, name) in by_path { reached.entry(m).or_default().insert(name); }
    pt.mark("by path");
    // `use` paths through a module
    let edition = prog.crates[c.krate as usize].edition;
    for &im in &c.imports {
        if im.ext || im.glob || im.segs.len() < 2 { continue; }
        let (last, parent) = im.segs.split_last().unwrap();
        if let Some(m) = prog.resolve_mod_path(im.module, im.global, parent, edition < 2018, true).and_then(module_of) {
            reached.entry(m).or_default().insert(prog.syms.str(last.1).to_string());
        }
    }
    pt.mark("use paths");
    // glob imports: what a module writes (or is reached by) reaches the modules it glob-imports
    let mut seen: HashMap<u32, HashSet<String>> = HashMap::default();
    for (si, sc) in scopes.iter().enumerate() {
        if sc.block || sc.module == u32::MAX { continue; }
        seen.entry(sc.module).or_default().extend(written[si].iter().cloned());
    }
    let mut flow: HashMap<u32, HashSet<String>> = HashMap::default();
    loop {
        let mut changed = false;
        for &w in &c.mods {
            let md = &prog.mods[w as usize];
            if md.globs().is_empty() { continue; }
            let mut from: HashSet<String> = seen.get(&w).cloned().unwrap_or_default();
            if let Some(f) = flow.get(&w) { from.extend(f.iter().cloned()); }
            if from.is_empty() { continue; }
            for &(g, _) in md.globs() {
                let Some(t) = module_of(g) else { continue };
                if t == w { continue; }
                let into = flow.entry(t).or_default();
                let before = into.len();
                into.extend(from.iter().cloned());
                changed |= into.len() != before;
            }
        }
        if !changed { break; }
    }
    for (m, names) in flow { reached.entry(m).or_default().extend(names); }
    pt.mark("globs");
    pt.report(1);
    reached
}

pub const UNUSED_MACRO_USE_MSG: &str = "unused `#[macro_use]` import";

/// `#[macro_use] extern crate dep;` (also `#[macro_use(a, b)]`): unused when none of the macros it
/// brings into the macro_use prelude is invoked by name in the crate (an approximation of
/// rustc's per-resolution record: a macro reached only by path counts as a use here too).
fn unused_macro_use(prog: &Program, sc: &Scope<'_>, written: &HashMap<u32, HashSet<String>>, out: &mut Reports<'_>) {
    if sc.block || sc.module == u32::MAX { return; }
    let krate = prog.mods[sc.module as usize].krate;
    let Some(used) = written.get(&krate) else { return };
    let ast = sc.ast;
    let pf = &prog.files[sc.file as usize];
    for &it in &sc.items {
        let item = ast.item(it);
        let ItemKind::ExternCrate(_) = item.kind else { continue };
                if lint::external(prog, sc.file, item.lo) || item.lo >= pf.src_len { continue; }
        let target = pf.text(item.name).to_string();
        for a in ast.list(item.attrs) {
            if lint::attr_path(prog, sc.file, a) != b"macro_use" { continue; }
            let p = prog.src(sc.file);
            let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
            let attrs = ast.list(item.attrs).to_vec();
            // `macro_use(a, b)`: the listed names
            let mut names: Vec<(String, u32)> = Vec::new();
            if hi > lo + 1 && crate::cfg::tok_str(p, lo + 1) == b"(" {
                for i in lo + 2..hi {
                    let t = crate::cfg::tok_str(p, i);
                    if t.first().is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') { names.push((String::from_utf8_lossy(t).into_owned(), p.tok(i).lo)); }
                }
            }
            if names.is_empty() {
                // every exported macro of the crate
                let mut all: Vec<String> = prog.macros.defs.iter().filter(|(_, v)| v.iter().any(|d| d.exported && d.krate == target)).map(|(k, _)| k.clone()).collect();
                if matches!(target.as_str(), "core" | "std" | "alloc") { all.extend(crate::program::BUILTIN_MACROS.iter().map(|s| s.to_string())); }
                if !all.iter().any(|n| used.contains(n)) {
                    out.emit(sc.def, attrs.clone(), &UNUSED_IMPORTS, sc.file, p.tok(lo).lo, UNUSED_MACRO_USE_MSG.to_string(), false);
                }
            } else {
                for (n, pos) in names {
                    if !used.contains(&n) { out.emit(sc.def, attrs.clone(), &UNUSED_IMPORTS, sc.file, pos, UNUSED_MACRO_USE_MSG.to_string(), false); }
                }
            }
        }
    }
}

fn collect_block_scopes<'a>(prog: &Program, owner: DefId, file: u32, ast: &'a Ast, b: BlockId, out: &mut Vec<Scope<'a>>) {
    use crate::ast_visit::{self, Visitor};
    struct W<'a, 'p> { prog: &'p Program, owner: DefId, file: u32, ast: &'a Ast, out: &'p mut Vec<Scope<'a>> }
    impl<'a, 'p> Visitor<'a> for W<'a, 'p> {
        fn ast(&self) -> &'a Ast { self.ast }
        fn block(&mut self, b: BlockId) {
            let ast = self.ast;
            let items: Vec<ItemId> = ast.stmts(b).iter().filter_map(|s| if let Stmt::Item(i) = s { Some(*i) } else { None }).collect();
            if items.iter().any(|&i| matches!(ast.item(i).kind, ItemKind::Use(_))) {
                let blk = ast.block(b);
                let module = self.prog.block_mods.get(&(self.file, b.0)).copied().unwrap_or(u32::MAX);
                // the block minus the `use` items
                let mut ranges = vec![(blk.lo, blk.hi)];
                for &i in &items {
                    if matches!(ast.item(i).kind, ItemKind::Use(_)) {
                        let (lo, hi) = (ast.item(i).lo, ast.item(i).hi);
                        let mut next = Vec::new();
                        for (a, z) in ranges {
                            if lo >= a && hi <= z { next.push((a, lo)); next.push((hi, z)); } else { next.push((a, z)); }
                        }
                        ranges = next;
                    }
                }
                self.out.push(Scope { def: self.owner, module, block: true, file: self.file, ranges, items, ast });
            }
            ast_visit::walk_block(self, b);
        }
    }
    W { prog, owner, file, ast, out }.block(b);
}

struct Ctx<'a, 'b> {
    prog: &'a Program,
    sc: &'b Scope<'a>,
    /// the macro names written in the scope
    names: &'b HashSet<String>,
    traits: &'b HashSet<DefId>,
}

impl Ctx<'_, '_> {
    /// The import of leaf `l` is one of the crate's reported `unresolved` imports.
    fn unresolved(&self, l: &Leaf, unresolved: &[&crate::program::Import]) -> bool {
        let prog = self.prog;
        let pf = &prog.files[self.sc.file as usize];
        unresolved.iter().any(|im| !im.ext && im.module == self.sc.module && im.glob == l.glob && if l.glob {
            im.segs.len() == l.segs.len() && im.segs.iter().zip(&l.segs).all(|((_, s), ls)| prog.syms.str(*s) == pf.seg_text(*ls))
        } else {
            l.name.as_deref().is_some_and(|n| im.bind.is_some_and(|b| prog.syms.str(b) == n))
        })
    }

    /// A glob whose target has no name the importing module may use.
    fn glob_imports_nothing(&self, l: &Leaf) -> bool {
        let prog = self.prog;
        let pf = &prog.files[self.sc.file as usize];
        if self.sc.block { return false; }
        let segs: Vec<(SegKind, crate::program::Sym)> = l.segs.iter().map(|s| (pf.ast.seg_kind(*s), prog.syms.intern_late(pf.seg_text(*s)))).collect();
        let Some(target) = prog.resolve_mod_path(self.sc.module, false, &segs, false, true).or_else(|| prog.resolve_mod_path(self.sc.module, true, &segs, false, true)) else { return false };
        let td = prog.def(target);
        if td.kind != DefKind::Mod { return false; }
        let m = &prog.mods[td.sub as usize];
        let visible = |d: DefId| prog.def(d).is_pub;
        !(m.types.values().any(|&d| visible(d)) || m.values.values().any(|&d| visible(d)) || m.macros().values().any(|&d| visible(d)) || m.globs().iter().any(|_| true))
    }

    /// Whether the leaf's path resolves to a trait in the type namespace.
    /// (An unresolvable path counts as a trait: it is never reported.)
    fn is_trait_import(&self, l: &Leaf) -> bool {
        let prog = self.prog;
        let pf = &prog.files[self.sc.file as usize];
        if self.sc.block || self.sc.module == u32::MAX { return true; }
        let Some((last, prefix)) = l.segs.split_last() else { return true };
        let segs: Vec<(SegKind, crate::program::Sym)> = prefix.iter().map(|s| (pf.ast.seg_kind(*s), prog.syms.intern_late(pf.seg_text(*s)))).collect();
        let name = prog.syms.intern_late(pf.seg_text(*last));
        let found = if segs.is_empty() {
            prog.lookup_in_scope(self.sc.module, name, true)
        } else {
            let Some(m) = prog.resolve_mod_path(self.sc.module, false, &segs, false, true).or_else(|| prog.resolve_mod_path(self.sc.module, true, &segs, false, true)) else { return true };
            let td = prog.def(m);
            if td.kind != DefKind::Mod { return true; }
            prog.mods[td.sub as usize].types.get(&name).copied()
        };
        match found {
            Some(d) => prog.def(d).kind == DefKind::Trait,
            None => true,
        }
    }

    /// check_for_redundant_imports: a single import `use a::name;` (no rename) of an item the
    /// scope reaches without it (outside the module: the preludes; in a block: the enclosing
    /// scopes) under the same name, in every namespace the import binds.
    fn redundant(&self, l: &Leaf) -> bool {
        let prog = self.prog;
        let sc = self.sc;
        if l.glob || l.empty || l.under || sc.module == u32::MAX { return false; }
        let Some(name) = l.name.as_deref() else { return false };
        let pf = &prog.files[sc.file as usize];
        // `use source as target` with another name is never redundant
        if l.segs.last().is_none_or(|s| pf.seg_text(*s) != name) { return false; }
        let sym = prog.syms.intern_late(name);
        let mut any = false;
        for ns in [true, false] {
            let Some(mine) = prog.lookup_in_module(sc.module, sym, ns, &mut Vec::new()) else { continue };
            let other = if sc.block {
                match prog.mods[sc.module as usize].lexical_parent { Some(p) => prog.lookup_in_scope(p, sym, ns), None => None }
            } else {
                prog.lookup_in_scope_outside(sc.module, sym, ns)
            };
            match other {
                Some(o) if o == mine => any = true,
                _ => return false,
            }
        }
        any
    }

    fn leaf_used(&self, l: &Leaf) -> bool {
        let prog = self.prog;
        let sc = self.sc;
        let pf = &prog.files[sc.file as usize];
        if sc.module == u32::MAX { return !l.empty; }
        if l.glob {
            let segs: Vec<(SegKind, crate::program::Sym)> = l.segs.iter().map(|s| (pf.ast.seg_kind(*s), prog.syms.intern_late(pf.seg_text(*s)))).collect();
            let Some(target) = prog.resolve_mod_path(sc.module, false, &segs, false, true).or_else(|| prog.resolve_mod_path(sc.module, true, &segs, false, true)) else { return true };
            let td = prog.def(target);
            // a proc-macro crate's macros are not bindings Relax lists: its glob cannot be judged
            if prog.crates.get(td.krate as usize).is_some_and(|c| c.proc_macro) { return true; }
            if prog.glob_import_used(sc.module, target) { return true; }
            if td.kind == DefKind::Mod {
                // the module and what it glob-imports in turn: its macros written here, its
                // traits whose methods are called
                let mut stack = vec![td.sub];
                let mut seen: HashSet<u32> = HashSet::default();
                while let Some(mi) = stack.pop() {
                    if !seen.insert(mi) { continue; }
                    let m = &prog.mods[mi as usize];
                    if m.macros().keys().any(|k| self.names.contains(prog.syms.str(*k))) { return true; }
                    // a macro the module imports (`use crate::kit::thrice;`): its import binding
                    // is not in the module's macro table
                    if prog.imports_iter().any(|im| im.module == mi && !im.glob && !im.ext && im.bind.is_some_and(|b| self.names.contains(prog.syms.str(b)))) { return true; }
                    for (_, &d) in m.types.iter() {
                        if prog.def(d).kind == DefKind::Trait && self.traits.contains(&d) { return true; }
                    }
                    for (d, _) in m.anon_traits() { if self.traits.contains(d) { return true; } }
                    for &(g, _) in m.globs() { if prog.def(g).kind == DefKind::Mod { stack.push(prog.def(g).sub); } }
                }
            }
            return false;
        }
        if l.empty { return false; }
        let Some(name) = l.name.as_deref() else { return true };
        if prog.import_binding_used(sc.module, prog.syms.intern_late(name)) || self.names.contains(name) { return true; }
        // a trait is used by calling its methods
        for ns in [true, false] {
            if let Some(d) = prog.lookup_in_scope(sc.module, prog.syms.intern_late(name), ns) {
                if prog.def(d).kind == DefKind::Trait && self.traits.contains(&d) { return true; }
            }
        }
        false
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&METHOD_TRAITS, relax_session::sync::Mutex::new(None));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The forward cursor answers what `diagnostic_pos` answers one position at a time, for ranges
    /// in a macro's expansion and for ranges asked out of source order; and a scope's glob
    /// imports are counted once, by their path as written, as the per-leaf scan counted them.
    #[test]
    fn chk3_lint_imports_cursor_and_dup_glob_parity() {
        let text = "#![no_std]\npub mod a { pub fn one() {} }\npub mod b { pub fn two() {} }\nmacro_rules! mk { ($n:ident) => { pub fn $n() {} pub struct Made; }; }\nuse a::*;\nmk!(first);\nuse a::*;\nuse b::*;\nuse a::one;\nmk!(second);\npub fn last() {}\n";
        let path = std::env::temp_dir().join(format!("relax-chk3-imports-{}-{}.rs", std::process::id(), crate::conc::thread_id()));
        std::fs::write(&path, text).unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        prog.load_crate("probe", path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
        std::fs::remove_file(path).unwrap();
        let root = prog.crates[0].root_mod;
        let (file, items) = crate::lint_dead::module_items(&prog, root);
        let pf = &prog.files[file as usize];
        let ast = &pf.ast;
        let ranges: Vec<(u32, u32)> = items.iter().map(|&it| (ast.item(it).lo, ast.item(it).hi)).collect();
        assert!(ranges.iter().any(|r| r.0 >= pf.src_len), "the macro's items are in the expansion area: {ranges:?}");
        let one_by_one = |rs: &[(u32, u32)]| -> Vec<(u32, u32)> {
            rs.iter().map(|&(lo, hi)| (pf.diagnostic_pos(lo), pf.diagnostic_pos(hi.saturating_sub(1)).saturating_add(1))).filter(|&(lo, hi)| hi > lo).collect()
        };
        assert_eq!(call_site_ranges(pf, &ranges), one_by_one(&ranges), "ranges in item order");
        let mut shuffled = ranges.clone();
        shuffled.reverse();
        shuffled.swap(0, 2);
        assert_eq!(call_site_ranges(pf, &shuffled), one_by_one(&shuffled), "ranges out of source order");
        assert_eq!(call_site_ranges(pf, &[]), Vec::new(), "no range");
        // an expanded item maps to its call (inside the authored text)
        let mapped = call_site_ranges(pf, &ranges);
        assert!(mapped.iter().all(|r| r.0 <= pf.src_len), "every range is at a call site: {mapped:?}");

        let sc = Scope { def: prog.mods[root as usize].def, module: root, block: false, file, ranges, items, ast };
        let counts = scope_glob_counts(&prog, &sc);
        assert_eq!(counts.get(&vec!["a"]), Some(&2), "`use a::*;` twice");
        assert_eq!(counts.get(&vec!["b"]), Some(&1), "`use b::*;` once");
        assert_eq!(counts.len(), 2, "`use a::one;` is no glob: {counts:?}");
    }
}
