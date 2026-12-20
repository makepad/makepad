//! Byte-span edits of the authored `.rs` files. The files stay the single source
//! of truth: nothing is printed from a tree, and every byte outside a replaced
//! span is written back as it was read.
use super::format::Output;
use super::index::{source, span, CodeViewIndex, Kind};
use super::Query;
use crate::json::Json;
use crate::lexer::{Tok, T};
use crate::parser::ParsedFile;
use crate::program::{DefId, DefKind, NO_DEF};
use crate::serve::Session;
use std::collections::{BTreeMap, BTreeSet};

/// The report of an edit and, with `--apply`, the whole new bytes of each file.
pub(super) struct Plan {
    pub out: Output,
    pub writes: BTreeMap<String, Vec<u8>>,
}

fn tokens(src: &[u8], edition: u16) -> Vec<Tok> {
    let mut toks = Vec::new();
    let _ = crate::lexer::lex(src, edition, &mut toks);
    toks.retain(|t| t.kind != T::Eof);
    toks
}

fn word<'a>(src: &'a [u8], t: &Tok) -> &'a str {
    std::str::from_utf8(&src[t.lo as usize..t.hi as usize]).unwrap_or("")
}

/// Where the item starting at `lo` begins with its outer attributes, and with
/// its doc comments when `docs` is set.
pub(super) fn outer_start(pf: &ParsedFile, lo: u32, docs: bool) -> u32 {
    let src = &pf.src[..pf.src_len as usize];
    let Some(prefix) = src.get(..lo as usize) else { return lo };
    let toks = tokens(prefix, pf.edition);
    let mut i = toks.len();
    let mut start = lo;
    while i > 0 {
        let last = &toks[i - 1];
        if last.kind == T::DocComment {
            if word(prefix, last).starts_with("//!") || word(prefix, last).starts_with("/*!") { break; }
            if docs { start = last.lo; }
            i -= 1;
            continue;
        }
        if last.kind != T::CloseBracket { break; }
        let mut level = 0;
        let mut j = i;
        while j > 0 {
            j -= 1;
            match toks[j].kind {
                T::CloseBracket => level += 1,
                T::OpenBracket => { level -= 1; if level == 0 { break; } }
                _ => {}
            }
        }
        if j == 0 || toks[j - 1].kind != T::Pound { break; }
        i = j - 1;
        start = toks[i].lo;
    }
    // Line doc comments are trivia to the lexer.
    while docs {
        let before = String::from_utf8_lossy(&src[..start as usize]).trim_end().len();
        let line = src[..before.min(start as usize)].iter().rposition(|&b| b == b'\n').map_or(0, |n| n + 1);
        let text = src[line..start as usize].trim_ascii_start();
        if !text.starts_with(b"///") || text.starts_with(b"////") { break; }
        start = (start as usize - text.len()) as u32;
    }
    start
}

fn line_col(src: &[u8], at: usize) -> (usize, usize) {
    let line_start = src[..at].iter().rposition(|&b| b == b'\n').map_or(0, |n| n + 1);
    (src[..at].iter().filter(|&&b| b == b'\n').count() + 1, at - line_start + 1)
}

/// The bytes on disk must be the bytes the spans were taken from.
fn unchanged(path: &str, pf: &ParsedFile) -> Result<Vec<u8>, String> {
    if path.contains("/.cargo/") || path.contains("/rustlib/") { return Err(format!("{path} is not a workspace source")); }
    let disk = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    if disk != pf.src[..pf.src_len as usize] {
        return Err(format!("{path} on disk differs from the checked source; save or re-check first"));
    }
    Ok(disk)
}

/// Replaces each file through a sibling, so a reader never sees half of one.
fn write(path: &str, bytes: &[u8]) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{path}: {e}");
    let real = std::fs::canonicalize(path).map_err(error)?;
    let mut temp = real.clone().into_os_string();
    temp.push(format!(".{}.tmp", std::process::id()));
    let result = std::fs::write(&temp, bytes)
        .and_then(|()| std::fs::set_permissions(&temp, std::fs::metadata(&real)?.permissions()))
        .and_then(|()| std::fs::rename(&temp, &real));
    if result.is_err() { let _ = std::fs::remove_file(&temp); }
    result.map_err(error)
}

/// Writes a plan, rechecks the session and reports what the check says.
pub(super) fn apply(session: &mut Session, mut plan: Plan) -> Result<Output, String> {
    for (path, bytes) in &plan.writes { write(path, bytes)?; }
    let paths: Vec<_> = plan.writes.keys().cloned().collect();
    session.apply(&paths);
    for path in &paths { plan.out.row("applied", path, "", 0); }
    let diagnostics = session.diagnostics();
    for d in &diagnostics {
        let severity = if d.severity == crate::diag::Severity::Error { "error" } else { "warning" };
        plan.out.site(severity, &d.message, "", &format!("{}:{}:{}", d.file, d.line, d.col));
    }
    if diagnostics.is_empty() { plan.out.row("checked", "no diagnostics", "", 0); }
    Ok(plan.out)
}

/// The changed lines of one file, in unified form.
fn diff(out: &mut Output, path: &str, old: &[u8], new: &[u8], lo: usize, hi: usize) {
    let first = old[..lo].iter().rposition(|&b| b == b'\n').map_or(0, |n| n + 1);
    let end = old[hi..].iter().position(|&b| b == b'\n').map_or(old.len(), |n| hi + n);
    let new_end = new.len() - (old.len() - end);
    let before = String::from_utf8_lossy(&old[first..end]);
    let after = String::from_utf8_lossy(&new[first..new_end]);
    let before: Vec<_> = before.split('\n').collect();
    let after: Vec<_> = after.split('\n').collect();
    let head = before.iter().zip(&after).take_while(|(a, b)| a == b).count();
    let tail = before[head..].iter().rev().zip(after[head..].iter().rev()).take_while(|(a, b)| a == b).count();
    let line = line_col(old, first).0 + head;
    let (removed, added) = (&before[head..before.len() - tail], &after[head..after.len() - tail]);
    out.row("---", path, "", 0);
    out.row("+++", path, "", 0);
    out.row("@@", &format!("-{line},{} +{line},{} @@ bytes {lo}..{hi}", removed.len(), added.len()), "", 0);
    for text in removed { out.row(&format!("-{text}"), "", "", 0); }
    for text in added { out.row(&format!("+{text}"), "", "", 0); }
}

impl CodeViewIndex {
    pub(super) fn patch(&self, session: &Session, q: &Query<'_>, replacement: &str) -> Result<Plan, String> {
        let p = &session.unit.prog;
        let d = self.resolve(p, session.root, q.target, q.budget)?;
        let def = p.def(d);
        if def.parent == NO_DEF { return Err("patch takes an item, not a crate".into()); }
        let (file, mut lo, hi) = span(p, d);
        let path = p.file_paths[file as usize].clone();
        if !self.sources(p).values().any(|&f| p.file_paths[f as usize] == path) || p.source_location(file, lo).source.path() != path {
            return Err("the item is generated by a macro; edit its source by hand".into());
        }
        let pf = &p.files[file as usize];
        if hi > pf.src_len || lo > hi { return Err("the item is generated by a macro; edit its source by hand".into()); }
        let text = replacement.trim();
        if text.is_empty() { return Err("the replacement is empty".into()); }
        // What the replacement brings it replaces; the rest of the header stays.
        if matches!(def.kind, DefKind::Field | DefKind::Variant) {
            if text.starts_with("pub") || text.starts_with("#[") || text.starts_with("///") {
                lo = (source(p, d).as_ptr() as usize - pf.src.as_ptr() as usize) as u32;
            }
        } else if text.starts_with("///") || text.starts_with("/**") {
            lo = outer_start(pf, lo, true);
        } else if text.starts_with("#[") {
            lo = outer_start(pf, lo, false);
        }
        let old = unchanged(&path, pf)?;
        let (lo, hi) = (lo as usize, hi as usize);
        let new = [&old[..lo], text.as_bytes(), &old[hi..]].concat();
        let mut out = Output::new(q);
        let mut writes = BTreeMap::new();
        if new != old {
            diff(&mut out, &path, &old, &new, lo, hi);
            writes.insert(path, new);
        } else { out.row("unchanged", &path, "", 0); }
        Ok(Plan { out, writes })
    }

    /// The definition and every other declaration which must keep its name: the
    /// trait item and its implementations, and the plain and test builds of each.
    fn family(&self, session: &Session, d: DefId) -> Result<BTreeSet<DefId>, String> {
        let p = &session.unit.prog;
        let mut roots = vec![d];
        let parent = p.def(d).parent;
        if p.def(parent).kind == DefKind::Impl && session.unit.tcx.impl_trait(p, parent).is_some() {
            roots = self.items[&d].facts.edges.iter()
                .filter(|e| e.kind == Kind::Impl && e.detail == "dispatch").map(|e| e.other).collect();
            if roots.is_empty() || roots.iter().any(|d| !self.items.contains_key(d)) {
                return Err("this item implements a trait outside the workspace; its name is fixed".into());
            }
        }
        let mut family = BTreeSet::new();
        for root in roots {
            for &id in &self.names[&format!("{:032x}", self.items[&root].key)] {
                family.insert(id);
                family.extend(self.reverse(id).filter(|e| e.kind == Kind::Impl && e.detail == "dispatch").map(|e| e.other));
            }
        }
        for id in family.clone() { family.extend(self.names[&format!("{:032x}", self.items[&id].key)].iter().copied()); }
        Ok(family)
    }

    pub(super) fn rename(&self, session: &mut Session, q: &Query<'_>) -> Result<Plan, String> {
        const RESERVED: &[&str] = &["_", "abstract", "become", "box", "do", "final", "macro", "override", "priv",
            "typeof", "unsized", "virtual", "yield", "try", "gen", "union"];
        let new = q.to;
        let toks = tokens(new.as_bytes(), 2021);
        if toks.len() != 1 || toks[0].kind != T::Ident || toks[0].hi as usize != new.len() || toks[0].lo != 0 || RESERVED.contains(&new) {
            return Err(format!("'{new}' is not a plain Rust identifier"));
        }
        let d = self.resolve(&session.unit.prog, session.root, q.target, q.budget)?;
        let kind = session.unit.prog.def(d).kind;
        if session.unit.prog.def(d).parent == NO_DEF || matches!(kind, DefKind::Mod | DefKind::Impl) {
            return Err("rename takes a named item, field or variant".into());
        }
        let family = self.family(session, d)?;
        let p = &session.unit.prog;
        let old = p.name(d).to_owned();
        if !old.starts_with(|c: char| c == '_' || c.is_alphabetic()) { return Err(format!("'{old}' has no identifier to rename")); }
        if old == new { return Err("the new name is the old name".into()); }
        if kind == DefKind::Variant && p.name(p.def(d).parent) == old {
            return Err("a variant named like its enum cannot be told apart; rename it by hand".into());
        }
        // Declarations to rewrite, and the places the resolver reports for a use.
        let mut declared = BTreeSet::new();
        let mut expected = BTreeSet::new();
        let place = |file: u32, pos: u32| {
            let loc = p.source_location(file, pos);
            let (line, col) = loc.source.line_col(loc.span.lo);
            (loc.source.path().to_owned(), line as usize, col as usize)
        };
        for &id in &family {
            let def = p.def(id);
            let text = source(p, id).as_bytes();
            let pf = &p.files[def.file as usize];
            let (_, lo, hi) = span(p, id);
            let name = tokens(&pf.src[lo as usize..hi as usize], pf.edition).iter()
                .find(|t| t.kind == T::Ident && word(&pf.src[lo as usize..hi as usize], t) == old).map(|t| lo + t.lo);
            let name = match def.kind {
                DefKind::Field | DefKind::Variant => name,
                _ => Some(pf.ast.item(def.item).name.lo),
            };
            let Some(name) = name.filter(|_| !text.is_empty()) else { return Err("the definition is macro-generated; rename it by hand".into()) };
            let decl = place(def.file, name);
            // A variant's use resolves to its enum's declaration.
            expected.insert(if def.kind == DefKind::Variant { place(def.file, pf.ast.item(def.item).name.lo) } else { decl.clone() });
            declared.insert(decl);
        }
        // The struct a field's labels belong to.
        let owner = (kind == DefKind::Field).then(|| {
            let def = p.def(p.def(d).parent);
            place(def.file, p.files[def.file as usize].ast.item(def.item).name.lo)
        });
        let value = matches!(kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::AssocConst | DefKind::Static);
        let member = matches!(kind, DefKind::Field | DefKind::AssocFn);
        // Only a crate that reaches a renamed crate through its dependencies can name the item.
        let mut reaching: BTreeSet<u32> = family.iter().map(|&id| p.def(id).krate).collect();
        loop {
            let before = reaching.len();
            for (k, krate) in p.crates.iter().enumerate() {
                if krate.deps.iter().any(|(_, dep)| reaching.contains(dep)) { reaching.insert(k as u32); }
            }
            if reaching.len() == before { break; }
        }
        let files: Vec<_> = self.sources(p).into_values()
            .filter(|f| reaching.contains(&p.def(self.file_modules[f]).krate))
            .map(|f| (p.file_paths[f as usize].clone(), f)).collect();

        let mut out = Output::new(q);
        let mut writes = BTreeMap::new();
        let mut seen_lines: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
        let mut count = 0usize;
        for (path, file) in files {
            let pf = session.unit.prog.files[file as usize].clone();
            let src = &pf.src[..pf.src_len as usize];
            let toks = tokens(src, pf.edition);
            // Open delimiters, each with its index and the macro it belongs to.
            let mut open: Vec<(usize, Option<&str>)> = Vec::new();
            let mut sites: Vec<(usize, usize, String)> = Vec::new();
            for (i, t) in toks.iter().enumerate() {
                match t.kind {
                    T::OpenBrace | T::OpenParen | T::OpenBracket => {
                        let invoked = if i >= 2 && toks[i - 1].kind == T::Not && toks[i - 2].kind == T::Ident {
                            Some(word(src, &toks[i - 2]))
                        } else if i >= 3 && toks[i - 2].kind == T::Not && word(src, &toks[i - 3]) == "macro_rules" {
                            Some("macro_rules")
                        } else { None };
                        open.push((i, invoked));
                        continue;
                    }
                    T::CloseBrace | T::CloseParen | T::CloseBracket => { open.pop(); continue; }
                    T::Ident | T::RawIdent if word(src, t).trim_start_matches("r#") == old => {}
                    _ => continue,
                }
                let lo = t.lo as usize;
                let (line, col) = line_col(src, lo);
                let shown = format!("{path}:{line}:{col}");
                let prev = i.checked_sub(1).map(|i| toks[i].kind);
                let next = toks.get(i + 1).map(|t| t.kind);
                let declaration = declared.contains(&(path.clone(), line, col));
                let mut replacement = new.to_owned();
                if !declaration {
                    // An ordinary macro's words mean what the macro says.
                    const TRANSPARENT: &[&str] = &["assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq",
                        "debug_assert_ne", "format", "print", "println", "eprint", "eprintln", "write", "writeln", "panic",
                        "vec", "matches", "unreachable", "format_args", "log"];
                    let opaque = open.iter().any(|(_, m)| m.is_some_and(|m| !TRANSPARENT.contains(&m)));
                    if value && next == Some(T::Colon) || !member && prev == Some(T::Dot) { continue; }
                    if opaque || t.kind == T::RawIdent {
                        out.site("manual", &old, if opaque { "inside a macro" } else { "raw identifier" }, &shown);
                        seen_lines.entry(path.clone()).or_default().insert(line);
                        count += 1;
                        continue;
                    }
                    let resolve = |session: &mut Session, line: usize, col: usize| -> Option<(String, usize, usize)> {
                        let params = Json::Obj(vec![("path".into(), Json::Str(path.clone())),
                            ("line".into(), Json::Num(line as f64)), ("col".into(), Json::Num(col as f64))]);
                        let text = crate::editor_query::position(session, &path, &params, true).ok()?;
                        let found = crate::json::parse(text.as_bytes()).ok()?;
                        let found = found.arr().first()?;
                        Some((found.get("file")?.str().to_owned(), found.get("line")?.num() as usize, found.get("col")?.num() as usize))
                    };
                    // `Struct { field: .. }` and the shorthand resolve through the struct's path.
                    let label = owner.as_ref().filter(|_| matches!(prev, Some(T::OpenBrace | T::Comma))
                        && matches!(next, Some(T::Colon | T::Comma | T::CloseBrace)));
                    let found = if let Some(owner) = label {
                        let path_end = open.last().and_then(|&(at, _)| at.checked_sub(1)).map(|at| &toks[at])
                            .filter(|t| t.kind == T::Ident);
                        let Some(path_end) = path_end else { continue };
                        let (l, c) = line_col(src, path_end.lo as usize);
                        if resolve(session, l, c).as_ref() != Some(owner) { continue; }
                        if next != Some(T::Colon) { replacement = format!("{new}: {old}"); }
                        true
                    } else {
                        match resolve(session, line, col) {
                            Some(found) => expected.contains(&found),
                            None => {
                                out.site("manual", &old, "unresolved", &shown);
                                seen_lines.entry(path.clone()).or_default().insert(line);
                                count += 1;
                                false
                            }
                        }
                    };
                    if !found { continue; }
                }
                seen_lines.entry(path.clone()).or_default().insert(line);
                count += 1;
                out.record(&[("kind", "rename"), ("path", &path), ("old", &old), ("new", &replacement)],
                    &[("line", line), ("col", col)], format!("{shown} {old} -> {replacement}"));
                sites.push((lo, t.hi as usize, replacement));
            }
            if sites.is_empty() { continue; }
            let mut bytes = unchanged(&path, &pf)?;
            if sites.windows(2).any(|w| w[0].1 > w[1].0) || sites.iter().any(|s| &src[s.0..s.1] != old.as_bytes()) {
                return Err(format!("{path}: overlapping or mismatched sites"));
            }
            for (lo, hi, text) in sites.into_iter().rev() { bytes.splice(lo..hi, text.into_bytes()); }
            writes.insert(path, bytes);
        }
        // A reference the index knows but no token shows came from a macro.
        if value {
            let p = &session.unit.prog;
            for &id in &family {
                for e in self.reverse(id).filter(|e| matches!(e.kind, Kind::Call | Kind::Read)) {
                    let (file, lo, hi) = span(p, e.other);
                    let pf = &p.files[file as usize];
                    let lines = line_col(&pf.src, lo as usize).0..=line_col(&pf.src, (hi.min(pf.src_len)) as usize).0;
                    if seen_lines.get(p.file_paths[file as usize].as_str()).is_some_and(|s| s.range(lines).next().is_some()) { continue; }
                    out.site("manual", &self.path(p, e.other), "reference not written here (macro?)",
                        &super::format::location(p, e.other, e.at));
                }
            }
        }
        if count == 0 { return Err(format!("no site of '{old}' could be verified")); }
        Ok(Plan { out, writes })
    }
}
