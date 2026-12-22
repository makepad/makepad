//! Compiled path-package inputs and provided library identities, shared with build scripts.
//! Compiled inputs are Cargo.toml, Rust files throughout the package, and literal
//! include!/include_str!/include_bytes! and #[path = "..."] targets, following include! and
//! #[path] targets transitively regardless of their suffix.
//! Walks skip hidden entries, target, nested packages and top-level tests/benches/examples.
//! Library identity retains its narrower src/ Rust files, Cargo.toml and optional build.rs
//! (only src/ Rust files, build.rs and Rust source targets are scanned for includes). Unreferenced
//! scripts, assets and documentation do not count. Registry/git identities use name@version.
//! Features retain Cargo host-side and host-shims normalization. The loader embeds the hash
//! and a per-file manifest; a registered crate mismatch identifies the inputs of a loader update.
//! Std only, with reads through super::vfs so #[path] can mount this module at any depth.

/// One package of the graph: `deps` index the same slice.
pub struct SrcPkg {
    pub name: String,
    pub version: String,
    pub dir: String,
    pub features: Vec<String>,
    pub deps: Vec<usize>,
    /// a proc-macro package: it and what it reaches run at expansion time (host side)
    pub proc_macro: bool,
}

/// Features that select the shim file only (`host-shims`): the loader's build enables them,
/// a program never does, and they change no code a program calls. A dependency only they bring in
/// is the loader's alone ([`reached_by`]).
const IGNORED_FEATURES: &[&str] = &["host-shims"];

struct H(u64);

impl H {
    fn bytes(&mut self, b: &[u8]) {
        let mut h = self.0 ^ (b.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut chunks = b.chunks_exact(8);
        for c in &mut chunks {
            let w = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
            h = (h ^ w).wrapping_mul(0xff51_afd7_ed55_8ccd);
            h ^= h >> 32;
        }
        for &x in chunks.remainder() {
            h = (h ^ x as u64).wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = (h ^ (h >> 29)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    }
}

fn immutable(dir: &str) -> bool {
    dir.contains("/.cargo/registry/") || dir.contains("/.cargo/git/")
}

/// General source-tree walk for std and non-provided reload tracking, not compiled inputs.
pub fn files(dir: &std::path::Path, rel: &str, out: &mut Vec<(String, std::path::PathBuf)>) {
    let Ok(rd) = super::vfs::read_dir(dir) else { return };
    for (name, is_dir) in rd {
        if name.starts_with('.') {
            continue;
        }
        let p = dir.join(&name);
        let r = if rel.is_empty() { name.clone() } else { format!("{}/{}", rel, name) };
        if is_dir {
            if name == "target" || super::vfs::is_file(p.join("Cargo.toml")) {
                continue;
            }
            files(&p, &r, out);
        } else if super::vfs::is_file(&p) {
            out.push((r, p));
        }
    }
}

/// Lex just enough Rust to recognize literal includes, ignoring comments and other literals.
#[derive(Debug)]
enum Token { Ident(String), String(String), Punct(u8), Other }

fn tokens(source: &str) -> Vec<Token> {
    let b = source.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() { i += 1; continue; }
        if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' { i += 1; }
            continue;
        }
        if b[i..].starts_with(b"/*") {
            i += 2;
            let mut depth = 1;
            while i < b.len() && depth > 0 {
                if b[i..].starts_with(b"/*") { depth += 1; i += 2; }
                else if b[i..].starts_with(b"*/") { depth -= 1; i += 2; }
                else { i += 1; }
            }
            continue;
        }
        let start = i;
        let prefixed = matches!(b[i], b'b' | b'c') && i + 1 < b.len() && matches!(b[i + 1], b'"' | b'r' | b'\'');
        let literal = i + usize::from(prefixed);
        let mut quote = literal;
        if b[quote] == b'r' {
            quote += 1;
            while quote < b.len() && b[quote] == b'#' { quote += 1; }
            if quote < b.len() && b[quote] == b'"' {
                let hashes = quote - literal - 1;
                let content = quote + 1;
                i = content;
                while i < b.len() {
                    if b[i] == b'"' && b.get(i + 1..i + 1 + hashes).is_some_and(|x| x.iter().all(|c| *c == b'#')) { break; }
                    i += 1;
                }
                out.push(if prefixed { Token::Other } else { Token::String(source[content..i].into()) });
                i = (i + 1 + hashes).min(b.len());
                continue;
            }
        }
        if b[literal] == b'"' {
            i = literal + 1;
            let mut value = String::new();
            while i < b.len() && b[i] != b'"' {
                if b[i] != b'\\' {
                    let c = source[i..].chars().next().unwrap();
                    value.push(c); i += c.len_utf8(); continue;
                }
                i += 1;
                if i == b.len() { break; }
                let c = b[i]; i += 1;
                match c {
                    b'n' => value.push('\n'), b'r' => value.push('\r'), b't' => value.push('\t'), b'0' => value.push('\0'),
                    b'\\' => value.push('\\'), b'"' => value.push('"'), b'\'' => value.push('\''),
                    b'x' if i + 2 <= b.len() => {
                        if let Ok(n) = u8::from_str_radix(&source[i..i + 2], 16) { value.push(n as char); }
                        i += 2;
                    }
                    b'u' if b.get(i) == Some(&b'{') => {
                        i += 1; let from = i;
                        while i < b.len() && b[i] != b'}' { i += 1; }
                        if let Ok(n) = u32::from_str_radix(&source[from..i].replace('_', ""), 16) {
                            if let Some(c) = char::from_u32(n) { value.push(c); }
                        }
                        i = (i + 1).min(b.len());
                    }
                    b'\n' | b'\r' => { while i < b.len() && b[i].is_ascii_whitespace() { i += 1; } }
                    _ => {}
                }
            }
            i = (i + 1).min(b.len());
            out.push(if prefixed { Token::Other } else { Token::String(value) });
            continue;
        }
        if b[literal] == b'\'' {
            let mut end = literal + 1;
            if b.get(end) == Some(&b'\\') {
                end += 2;
                if b.get(end.wrapping_sub(1)) == Some(&b'u') && b.get(end) == Some(&b'{') {
                    while end < b.len() && b[end] != b'}' { end += 1; }
                    end += 1;
                } else if b.get(end.wrapping_sub(1)) == Some(&b'x') { end += 2; }
            } else if end < b.len() { end += source[end..].chars().next().unwrap().len_utf8(); }
            if b.get(end) == Some(&b'\'') { i = end + 1; out.push(Token::Other); continue; }
        }
        if b[i].is_ascii_alphabetic() || b[i] == b'_' || b[i] >= 128 {
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 128) { i += 1; }
            out.push(Token::Ident(source[start..i].into()));
        } else { out.push(Token::Punct(b[i])); i += 1; }
    }
    out
}

fn preceded_by(source: &str, mut j: usize, byte: u8) -> Option<usize> {
    let b = source.as_bytes();
    let mut saw_nl = false;
    while j > 0 && b[j - 1].is_ascii_whitespace() {
        saw_nl |= b[j - 1] == b'\n';
        j -= 1;
    }
    if j > 0 && b[j - 1] == byte { return Some(j - 1); }
    if (j >= 2 && &b[j - 2..j] == b"*/")
        || (saw_nl && source[..j].rsplit('\n').next().is_some_and(|l| l.contains("//"))) {
        return Some(usize::MAX);
    }
    None
}

// Fast pre-filter before lexing: skip files containing neither `include` nor a candidate `#[path = ...]` / `#[cfg_attr(..., path = ...)]`.
fn may_include(source: &str) -> bool {
    if source.contains("include") { return true; }
    let b = source.as_bytes();
    let mut at = 0;
    while let Some(i) = source[at..].find("path") {
        let pos = at + i;
        at = pos + 4;
        if pos > 0 && (b[pos - 1].is_ascii_alphanumeric() || b[pos - 1] == b'_') { continue; }
        if b.get(at).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_') { continue; }
        let mut k = at;
        while k < b.len() && b[k].is_ascii_whitespace() { k += 1; }
        if !(b.get(k) == Some(&b'=') || b[k..].starts_with(b"/*") || b[k..].starts_with(b"//")) { continue; }
        if source.contains("cfg_attr") { return true; }
        match preceded_by(source, pos, b'[') {
            Some(usize::MAX) => return true,
            Some(bracket) if preceded_by(source, bracket, b'#').is_some() => return true,
            _ => {}
        }
    }
    false
}

/// A resolved include target from `include!`, `include_str!`, `include_bytes!`, or `#[path = ...]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncludeTarget {
    pub path: String,
    pub recurse: bool,
    pub from_manifest: bool,
}

/// Result of scanning a Rust source file for include targets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IncludeScan {
    pub targets: Vec<IncludeTarget>,
    /// True when an `include*!` or `#[path = ...]` target could not be resolved statically.
    pub unresolved: bool,
}

fn matching_close(open: u8) -> Option<u8> {
    match open { b'(' => Some(b')'), b'[' => Some(b']'), b'{' => Some(b'}'), _ => None }
}

/// Given `ts` starting right AFTER `open`, returns `(inner_tokens, total_consumed_including_close)`.
fn balanced_group(ts: &[Token], open: u8) -> Option<(&[Token], usize)> {
    let close = matching_close(open)?;
    let mut stack = vec![close];
    for (idx, tok) in ts.iter().enumerate() {
        if let Token::Punct(b) = *tok {
            if let Some(c) = matching_close(b) {
                stack.push(c);
            } else if stack.last() == Some(&b) {
                stack.pop();
                if stack.is_empty() {
                    return Some((&ts[..idx], idx + 1));
                }
            }
        }
    }
    None
}

fn strip_std_prefix<'a>(mut ts: &'a [Token]) -> &'a [Token] {
    if matches!(ts, [Token::Punct(b':'), Token::Punct(b':'), ..]) { ts = &ts[2..]; }
    if matches!(ts, [Token::Ident(c), Token::Punct(b':'), Token::Punct(b':'), ..] if c == "core" || c == "std") {
        ts = &ts[3..];
    }
    ts
}

fn split_top_level_commas(ts: &[Token]) -> Option<Vec<&[Token]>> {
    let mut parts = Vec::new();
    let mut stack = Vec::new();
    let mut start = 0;
    for (idx, tok) in ts.iter().enumerate() {
        if let Token::Punct(b) = *tok {
            if let Some(c) = matching_close(b) {
                stack.push(c);
            } else if stack.last() == Some(&b) {
                stack.pop();
            } else if b == b',' && stack.is_empty() {
                parts.push(&ts[start..idx]);
                start = idx + 1;
            }
        }
    }
    if !stack.is_empty() { return None; }
    if start < ts.len() { parts.push(&ts[start..]); }
    Some(parts)
}

enum ConcatPart {
    Literal(String),
    ManifestDir(String),
}

fn eval_concat_part(mut ts: &[Token]) -> Option<ConcatPart> {
    if matches!(ts.last(), Some(Token::Punct(b','))) { ts = &ts[..ts.len() - 1]; }
    if let [Token::String(path)] = ts {
        return Some(ConcatPart::Literal(path.clone()));
    }
    let stripped = strip_std_prefix(ts);
    let [Token::Ident(mac), Token::Punct(b'!'), Token::Punct(open), rest @ ..] = stripped else {
        return None;
    };
    let (inner, consumed) = balanced_group(rest, *open)?;
    if consumed != rest.len() { return None; }
    if mac == "env" {
        let mut inner = inner;
        if matches!(inner.last(), Some(Token::Punct(b','))) { inner = &inner[..inner.len() - 1]; }
        return match inner {
            [Token::String(var)] if var == "CARGO_MANIFEST_DIR" => Some(ConcatPart::ManifestDir(String::new())),
            _ => None,
        };
    }
    if mac == "concat" {
        let args = split_top_level_commas(inner)?;
        let mut acc = ConcatPart::Literal(String::new());
        for arg in args {
            if arg.is_empty() { return None; }
            let part = eval_concat_part(arg)?;
            acc = match (acc, part) {
                (ConcatPart::Literal(mut a), ConcatPart::Literal(b)) => { a.push_str(&b); ConcatPart::Literal(a) }
                (ConcatPart::Literal(a), ConcatPart::ManifestDir(b)) if a.is_empty() => ConcatPart::ManifestDir(b),
                (ConcatPart::ManifestDir(mut a), ConcatPart::Literal(b)) => { a.push_str(&b); ConcatPart::ManifestDir(a) }
                _ => return None,
            };
        }
        return Some(acc);
    }
    None
}

/// Build script outputs can change independently of the script's source. Only literals
/// and paths computed from the manifest directory have a verifiable target here.
fn eval_path_expr(ts: &[Token], recurse: bool) -> Option<IncludeTarget> {
    let (path, from_manifest) = match eval_concat_part(ts)? {
        ConcatPart::Literal(path) => (path, false),
        ConcatPart::ManifestDir(path) => (path, true),
    };
    Some(IncludeTarget { path, from_manifest, recurse })
}

fn scan_attr_item(attr: &[Token], scan: &mut IncludeScan) {
    let attr = strip_std_prefix(attr);
    match attr {
        [Token::Ident(name), Token::Punct(b'='), expr @ ..] if name == "path" => {
            if let Some(target) = eval_path_expr(expr, true) {
                scan.targets.push(target);
            } else {
                scan.unresolved = true;
            }
        }
        [Token::Ident(name), Token::Punct(open), rest @ ..] if name == "cfg_attr" && matching_close(*open).is_some() => {
            if let Some((inner, consumed)) = balanced_group(rest, *open) {
                if consumed == rest.len() {
                    if let Some(parts) = split_top_level_commas(inner) {
                        for sub in parts.into_iter().skip(1) {
                            if !sub.is_empty() {
                                scan_attr_item(sub, scan);
                            }
                        }
                        return;
                    }
                }
            }
            scan.unresolved = true;
        }
        _ => {}
    }
}

// A path attribute on an inline module changes where its child modules are found.
fn inline_mod_has_submodule(mut ts: &[Token]) -> bool {
    while let [Token::Punct(b'#'), Token::Punct(b'['), rest @ ..] = ts {
        let Some((_, used)) = balanced_group(rest, b'[') else { return true };
        ts = &rest[used..];
    }
    if matches!(ts.first(), Some(Token::Ident(vis)) if vis == "pub") {
        ts = &ts[1..];
        if let [Token::Punct(b'('), rest @ ..] = ts {
            let Some((_, used)) = balanced_group(rest, b'(') else { return true };
            ts = &rest[used..];
        }
    }
    if matches!(ts.first(), Some(Token::Ident(word)) if word == "unsafe") { ts = &ts[1..]; }
    let [Token::Ident(word), Token::Ident(name), rest @ ..] = ts else { return false };
    if word != "mod" { return false; }
    ts = rest;
    // The tokenizer keeps the `r#` prefix of a raw module name as separate tokens.
    if name == "r" && matches!(ts, [Token::Punct(b'#'), Token::Ident(_), ..]) { ts = &ts[2..]; }
    let [Token::Punct(b'{'), body @ ..] = ts else { return false };
    balanced_group(body, b'{').is_none_or(|(inner, _)| {
        inner.iter().any(|t| matches!(t, Token::Ident(word) if word == "mod") || matches!(t, Token::Punct(b'!')))
    })
}

/// Scans `include!`, `include_str!`, `include_bytes!`, `#[path = ...]`, and
/// `#[cfg_attr(..., path = ...)]` targets, resolving literal and `concat!` /
/// `CARGO_MANIFEST_DIR` forms and flagging unresolved targets.
pub fn scan_includes(source: &str) -> IncludeScan {
    if !may_include(source) { return IncludeScan::default(); }
    let ts = tokens(source);
    let mut scan = IncludeScan::default();
    let mut i = 0;
    let mut brace_depth = 0usize;
    while i < ts.len() {
        match &ts[i] {
            Token::Punct(b'{') => brace_depth += 1,
            Token::Punct(b'}') => brace_depth = brace_depth.saturating_sub(1),
            Token::Ident(name) if matches!(name.as_str(), "include" | "include_str" | "include_bytes") => {
                if let Some([Token::Punct(b'!'), Token::Punct(open), rest @ ..]) = ts.get(i + 1..) {
                    if matching_close(*open).is_some() {
                        if let Some((inner, consumed)) = balanced_group(rest, *open) {
                            match eval_path_expr(inner, name == "include") {
                                Some(target) => scan.targets.push(target),
                                None => scan.unresolved = true,
                            }
                            i += 3 + consumed;
                            continue;
                        }
                        scan.unresolved = true;
                    }
                }
            }
            Token::Punct(b'#') => {
                if let Some([Token::Punct(b'['), rest @ ..]) = ts.get(i + 1..) {
                    if let Some((inner, consumed)) = balanced_group(rest, b'[') {
                        let is_direct_path = matches!(
                            strip_std_prefix(inner),
                            [Token::Ident(attr), Token::Punct(b'='), ..] if attr == "path"
                        );
                        let before = scan.targets.len();
                        scan_attr_item(inner, &mut scan);
                        if scan.targets.len() > before && (brace_depth > 0 || inline_mod_has_submodule(&rest[consumed..])) {
                            scan.unresolved = true;
                        }
                        if is_direct_path {
                            i += 2 + consumed;
                            continue;
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    scan
}

/// Literal/statically resolved include (`include!`, `include_str!`, `include_bytes!`) and
/// `#[path = "..."]` targets, and whether they name Rust source to scan transitively.
pub fn includes(source: &str) -> Vec<(String, bool)> {
    scan_includes(source).targets.into_iter().map(|t| (t.path, t.recurse)).collect()
}

// Lexical normalization works for VFS paths too; canonicalize would require disk files.
fn normalize(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {},
            Component::ParentDir if out.file_name().is_some_and(|n| n != "..") => { out.pop(); },
            _ => out.push(c.as_os_str()),
        }
    }
    out
}

fn relative(root: &std::path::Path, path: &std::path::Path) -> String {
    let a: Vec<_> = root.components().collect();
    let b: Vec<_> = path.components().collect();
    let common = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    let mut rel = std::path::PathBuf::new();
    for _ in common..a.len() { rel.push(".."); }
    for c in &b[common..] { rel.push(c.as_os_str()); }
    rel.to_string_lossy().replace('\\', "/")
}

// The starting tree differs for compiled inputs and provided library identities. A `.rs` entry
// that is no file (a dangling link) is dropped where its read fails (follow_includes).
fn rust_files(dir: &std::path::Path, package_root: bool, paths: &mut Vec<std::path::PathBuf>) {
    if let Ok(entries) = super::vfs::read_dir(dir) {
        for (name, is_dir) in entries {
            if name.starts_with('.') { continue; }
            let p = dir.join(&name);
            if is_dir {
                if name == "target" || super::vfs::is_file(p.join("Cargo.toml")) || (package_root && matches!(name.as_str(), "tests" | "benches" | "examples")) { continue; }
                rust_files(&p, false, paths);
            } else if name.ends_with(".rs") { paths.push(p); }
        }
    }
}

// Keep only the caller's value per file, not asset contents. A file first seen as data can
// later be reached as Rust; scan it then, without adding or hashing it twice.
// A Rust file is read without a probe first (a probe of a packed tree's file reads its pack
// entry too); only a failed read asks whether the file is there.
fn follow_includes<T>(root: &std::path::Path, mut pending: Vec<(std::path::PathBuf, bool)>,
                      mut visit: impl FnMut(&std::path::Path),
                      mut on_unresolved: impl FnMut(&std::path::Path),
                      mut value: impl FnMut(&std::path::Path, Option<&[u8]>) -> T) -> std::collections::BTreeMap<std::path::PathBuf, T> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut contents = BTreeMap::new();
    let mut scanned = BTreeSet::new();
    while let Some((path, rust)) = pending.pop() {
        let path = normalize(&path);
        visit(&path);
        if contents.contains_key(&path) && (!rust || scanned.contains(&path)) { continue; }
        // A missing literal target is absent in the manifest, so deletion is reported as removed.
        let bytes = if rust {
            match super::vfs::read(&path) {
                Ok(bytes) => Some(bytes),
                Err(_) if !super::vfs::is_file(&path) => continue,
                Err(e) => panic!("source identity {}: {e}", path.display()),
            }
        } else if super::vfs::is_file(&path) {
            None
        } else {
            continue;
        };
        contents.entry(path.clone()).or_insert_with(|| value(&path, bytes.as_deref()));
        if let Some(bytes) = bytes.filter(|_| scanned.insert(path.clone())) {
            let scan = scan_includes(&String::from_utf8_lossy(&bytes));
            if scan.unresolved { on_unresolved(&path); }
            for t in scan.targets {
                let target = if t.from_manifest {
                    // Preserve Rust's literal concatenation semantics for `concat!(env!("CARGO_MANIFEST_DIR"), suffix)`.
                    let mut full = if root.as_os_str().is_empty() { ".".into() } else { root.as_os_str().to_os_string() };
                    full.push(&t.path);
                    normalize(&std::path::PathBuf::from(full))
                } else {
                    normalize(&path.parent().unwrap().join(t.path))
                };
                pending.push((target, t.recurse));
            }
        }
    }
    contents
}

/// All compiled files of a path package, sorted by relative name (outside includes use ../).
pub fn compiled_files(dir: &std::path::Path) -> Vec<(String, std::path::PathBuf)> {
    let root = normalize(dir);
    let mut paths = Vec::new();
    rust_files(if root.as_os_str().is_empty() { std::path::Path::new(".") } else { &root }, true, &mut paths);
    let mut pending: Vec<_> = paths.into_iter().map(|p| (p, true)).collect();
    pending.push((root.join("Cargo.toml"), false));
    let mut out: Vec<_> = follow_includes(&root, pending, |_| {}, |_| {}, |_, _| ()).into_keys().map(|p| (relative(&root, &p), p)).collect();
    out.sort();
    out
}

/// The files the crate root `file` of the package `dir` compiles: itself, the files its `include*!`
/// and `#[path]` reach, and Cargo.toml. None: its text does not name them all (a module in the
/// default place, a computed target), so any file of the package may be one (compiled_files).
pub fn root_files(dir: &std::path::Path, file: &std::path::Path) -> Option<Vec<std::path::PathBuf>> {
    let root = normalize(dir);
    let mut named = true;
    let found = follow_includes(&root, vec![(file.to_path_buf(), true), (root.join("Cargo.toml"), false)], |_| {}, |_| named = false,
        |_, bytes| bytes.is_none_or(|bytes| !has_default_module(&String::from_utf8_lossy(bytes))));
    (named && found.values().all(|&ok| ok)).then(|| found.into_keys().collect())
}

/// Whether `source` may declare a module whose file no `#[path = ..]` right before it names.
fn has_default_module(source: &str) -> bool {
    if !source.contains("mod") { return false; }
    let ts = tokens(source);
    let mut placed = false; // the attributes before this token name a path
    let mut i = 0;
    while i < ts.len() {
        if let [Token::Punct(b'#'), Token::Punct(b'['), rest @ ..] = &ts[i..] {
            if let Some((attr, used)) = balanced_group(rest, b'[') {
                placed |= matches!(strip_std_prefix(attr), [Token::Ident(name), Token::Punct(b'='), ..] if name == "path");
                i += 2 + used;
                continue;
            }
        }
        match &ts[i] {
            Token::Ident(word) if word == "mod" => {
                if !placed && !matches!(ts.get(i + 1..i + 3), Some([Token::Ident(_), Token::Punct(b'{')])) { return true; }
                placed = false;
            }
            // (`pub`, `pub(crate)`, `unsafe` stand between the attributes and the module)
            Token::Ident(word) if matches!(word.as_str(), "pub" | "crate" | "super" | "self" | "in" | "unsafe") => {}
            Token::Punct(b'(' | b')') => {}
            _ => placed = false,
        }
        i += 1;
    }
    false
}

/// Library identity inputs and hashes, including transitive includes. Retain hashes, not
/// asset contents; only the current file needs to stay in memory.
pub fn identity_files(dir: &std::path::Path) -> Vec<(String, u64)> {
    identity_files_checked(dir, |_| {}).0
}

/// Report each normalized input path, including missing targets that could appear on a later run.
pub fn identity_files_visiting(dir: &std::path::Path, visit: impl FnMut(&std::path::Path)) -> Vec<(String, u64)> {
    identity_files_checked(dir, visit).0
}

/// Like `identity_files_visiting`, also reporting whether every `include*!` / `#[path]` target
/// in the package could be established statically (`complete == false` when any computed target
/// could not be resolved).
pub fn identity_files_checked(dir: &std::path::Path, visit: impl FnMut(&std::path::Path)) -> (Vec<(String, u64)>, bool) {
    let root = normalize(dir);
    let mut paths = Vec::new();
    rust_files(&root.join("src"), false, &mut paths);
    let mut pending: Vec<_> = paths.into_iter().map(|p| (p, true)).collect();
    pending.push((root.join("Cargo.toml"), false));
    if super::vfs::is_file(root.join("build.rs")) { pending.push((root.join("build.rs"), true)); }
    let mut complete = true;
    let mut out: Vec<_> = follow_includes(&root, pending, visit, |_| complete = false, |path, bytes| {
        let bytes = bytes.map(std::borrow::Cow::Borrowed).unwrap_or_else(|| std::borrow::Cow::Owned(
            super::vfs::read(path).unwrap_or_else(|e| panic!("source identity {}: {e}", path.display()))));
        let mut h = H(0x5eed); h.bytes(&bytes); h.0
    }).into_iter().map(|(p, hash)| (relative(&root, &p), hash)).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    (out, complete)
}

/// Sorted data records: (package including host role and version, relative file or metadata,
/// file hash or metadata value). Reserved metadata paths cannot name package files.
pub type Manifest = std::collections::BTreeMap<(String, String), String>;

pub fn closure_manifest(pkgs: &[SrcPkg], root: usize) -> Manifest {
    closure_manifest_with(pkgs, root, &mut std::collections::HashMap::new())
}

/// As `closure_manifest`; `files` holds the identity files read per package folder, so a
/// package that several closures reach is read and hashed once (the caller's scope: sources
/// that change between calls are not seen through it).
pub fn closure_manifest_with(pkgs: &[SrcPkg], root: usize, files: &mut std::collections::HashMap<String, Vec<(String, u64)>>) -> Manifest {
    let mut seen = vec![[false; 2]; pkgs.len()];
    let mut stack = vec![(root, false)];
    let mut out = Manifest::new();
    while let Some((i, host)) = stack.pop() {
        if i >= pkgs.len() { continue; }
        let p = &pkgs[i];
        let host = host || p.proc_macro;
        // Metadata unifies the target relax-tokens adapter; resolver 2 does not enable it
        // in rustc's proc-macro build, which uses proc_macro tokens, never relax-lex.
        if host && p.name == "relax-lex" { continue; }
        if std::mem::replace(&mut seen[i][host as usize], true) { continue; }
        let key = format!("{}{}@{}", if host { "host:" } else { "" }, p.name.replace('-', "_"), p.version);
        let mut feats: Vec<_> = p.features.iter().map(String::as_str).filter(|f| !host && !IGNORED_FEATURES.contains(f)).collect();
        feats.sort_unstable(); feats.dedup();
        out.insert((key.clone(), "\0version".into()), p.version.clone());
        out.insert((key.clone(), "\0features".into()), feats.join(", "));
        if !immutable(&p.dir) {
            let list = files.entry(p.dir.clone()).or_insert_with(|| identity_files(std::path::Path::new(&p.dir)));
            for (rel, hash) in list.iter() {
                out.insert((key.clone(), rel.clone()), format!("{hash:016x}"));
            }
        }
        stack.extend(p.deps.iter().map(|d| (*d, host)));
    }
    out
}

/// The package folders `closure_manifest_with(pkgs, root, ..)` reads identity files from (the
/// same walk), in the order it first reaches them.
pub fn closure_dirs(pkgs: &[SrcPkg], root: usize) -> Vec<String> {
    let mut seen = vec![[false; 2]; pkgs.len()];
    let mut stack = vec![(root, false)];
    let mut out: Vec<String> = Vec::new();
    while let Some((i, host)) = stack.pop() {
        if i >= pkgs.len() { continue; }
        let p = &pkgs[i];
        let host = host || p.proc_macro;
        if host && p.name == "relax-lex" { continue; }
        if std::mem::replace(&mut seen[i][host as usize], true) { continue; }
        if !immutable(&p.dir) && !out.contains(&p.dir) { out.push(p.dir.clone()); }
        stack.extend(p.deps.iter().map(|d| (*d, host)));
    }
    out
}

pub fn manifest_hash(manifest: &Manifest) -> u64 {
    let mut h = H(0x9d0);
    for ((package, path), value) in manifest {
        h.bytes(package.as_bytes()); h.bytes(path.as_bytes()); h.bytes(value.as_bytes());
    }
    h.0
}

pub fn closure_hash(pkgs: &[SrcPkg], root: usize) -> u64 {
    manifest_hash(&closure_manifest(pkgs, root))
}

/// Length-prefixed UTF-8 fields; data only, never generated Rust source.
pub fn encode_manifest(manifest: &Manifest) -> Vec<u8> {
    let mut out = Vec::new();
    for ((package, path), value) in manifest {
        for s in [package, path, value] {
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
    }
    out
}

pub fn decode_manifest(mut bytes: &[u8]) -> Result<Manifest, String> {
    fn field(bytes: &mut &[u8]) -> Option<String> {
        let n = usize::try_from(u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?)).ok()?;
        *bytes = &bytes[8..];
        let value = std::str::from_utf8(bytes.get(..n)?).ok()?.to_owned();
        *bytes = &bytes[n..];
        Some(value)
    }
    let mut out = Manifest::new();
    while !bytes.is_empty() {
        let mut get = || field(&mut bytes).ok_or_else(|| "invalid provided source manifest".to_string());
        let package = get()?; let path = get()?; let value = get()?;
        if out.insert((package, path), value).is_some() { return Err("duplicate provided source manifest entry".into()); }
    }
    Ok(out)
}

/// A package's name in a manifest key: no host role, no version.
fn key_name(package: &str) -> &str {
    let package = package.strip_prefix("host:").unwrap_or(package);
    package.rsplit_once('@').map_or(package, |(name, _)| name)
}

/// `built` (a provided crate's closure as the loader's build resolved it) without the packages
/// the program's closure of that crate (`current`) does not reach, by name. A package leaves a
/// closure only by a dependency that features or the target select, and every such change shows
/// in the entries both closures keep (a manifest's bytes, a package's features or version) but
/// one: a dependency that only an ignored feature brings in (relax-api's relax-api-phase,
/// optional behind host-shims), which the loader's build links and a program's graph never does.
/// Another version of a package keeps its name, so it still counts.
pub fn reached_by(built: &Manifest, current: &Manifest) -> Manifest {
    let names: std::collections::HashSet<&str> = current.keys().map(|(package, _)| key_name(package)).collect();
    built.iter().filter(|((package, _), _)| names.contains(key_name(package))).map(|(key, value)| (key.clone(), value.clone())).collect()
}

/// Every changed manifest entry, including added/removed files and metadata. Shared by the
/// diagnostic and the loader's typed update offer; presentation limits never limit the diff.
pub fn diff_entries<'a>(built: &'a Manifest, current: &'a Manifest) -> impl Iterator<Item = &'a (String, String)> {
    let keys: std::collections::BTreeSet<_> = built.keys().chain(current.keys()).collect();
    keys.into_iter().filter(move |key| built.get(*key) != current.get(*key))
}

/// Bound diagnostic output, not the work or the identity: every input still counts.
pub fn diff_message(name: &str, built: &Manifest, current: &Manifest, tool: &str) -> String {
    let mut files = Vec::new();
    let mut metadata = Vec::new();
    for key @ (package, path) in diff_entries(built, current) {
        let old = built.get(key); let new = current.get(key);
        if path.starts_with('\0') {
            metadata.push(format!("  {package} {}: {} -> {}", &path[1..], old.map(String::as_str).unwrap_or("<absent>"), new.map(String::as_str).unwrap_or("<absent>")));
        } else {
            let kind = match (old, new) { (None, _) => "added", (_, None) => "removed", _ => "changed" };
            files.push(format!("  {kind} {package}: {path}"));
        }
    }
    let mut message = format!("provided crate {name} differs from the library built into {tool}:\n");
    for line in files.iter().take(20).chain(metadata.iter()) { message.push_str(line); message.push('\n'); }
    if files.len() > 20 { message.push_str(&format!("  {} more files\n", files.len() - 20)); }
    message.push_str(&rebuild_hint(tool));
    message
}

/// How to fix a `makepad` binary older than the checkout's provided crates: run it through cargo,
/// which rebuilds it first, with this process's own arguments.
pub fn rebuild_hint(tool: &str) -> String {
    format!("rebuild {tool} by starting it through cargo: {}", rebuild_command(&args_lossy()))
}

/// This process's arguments after its executable, for a message (they need not be Unicode).
pub fn args_lossy() -> Vec<String> {
    std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect()
}

/// `cargo run --profile host -p makepad-run --bin makepad -- <args>` (arguments with spaces or quotes
/// single-quoted); `run <package>` when there are none.
pub fn rebuild_command(args: &[String]) -> String {
    let mut command = "cargo run --profile host -p makepad-run --bin makepad --".to_string();
    if args.is_empty() { command.push_str(" run <package>"); }
    for arg in args {
        command.push(' ');
        if arg.is_empty() || arg.contains([' ', '\'', '"', '\t']) {
            command.push('\'');
            command.push_str(&arg.replace('\'', "'\\''"));
            command.push('\'');
        } else {
            command.push_str(arg);
        }
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!("relax-srchash-{}-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
        fn write(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        fn package(&self) -> SrcPkg {
            SrcPkg { name: "fixture".into(), version: "1.0".into(), dir: self.0.to_string_lossy().into_owned(), features: vec![], deps: vec![], proc_macro: false }
        }
    }
    impl Drop for Temp { fn drop(&mut self) { std::fs::remove_dir_all(&self.0).unwrap(); } }

    #[test]
    fn library_file_set() {
        let dir = Temp::new();
        dir.write("Cargo.toml", "[package]\nname = 'fixture'\nversion = '1.0.0'\n");
        dir.write("build.rs", "fn main() {}");
        dir.write("src/lib.rs", r####"
            const TEXT: &str = include_str!("../assets/text.txt");
            const BYTES: &[u8] = include_bytes! { r#"../assets/blob"# };
            include!("../generated/one.inc");
            // include_str!("../scripts/ignored.hal")
            /* nested /* comment */ include!("../tests/ignored.rs") */
            const DECOY: &str = "include_str!(\"../docs/ignored.md\")";
            const RAW: &str = r###"include!("../examples/ignored.rs")"###;
            include!(concat!(env!("OUT_DIR"), "/generated.rs"));
        "####);
        dir.write("src/nested/mod.rs", "const X: &str = include_str!(\"../../assets/te\\x78t.txt\");");
        // not part of the crate's build: hidden entries, nested packages (a fuzz folder), other files of src/
        dir.write("src/.hidden", "ignored");
        dir.write("src/.cache/skipped.rs", "ignored");
        dir.write("src/fuzz/Cargo.toml", "[package]\nname = 'fuzz'\n");
        dir.write("src/fuzz/Cargo.lock", "old lock");
        dir.write("src/fuzz/fuzz_targets/one.rs", "fn main() {}");
        dir.write("src/notes.txt", "ignored");
        dir.write("src/artifacts/crash-1", "ignored");
        dir.write("generated/one.inc", "include!(\"two.in\");");
        dir.write("generated/two.in", "include!(\"one.inc\"); const X: &str = include_str!(\"../assets/more.txt\");");
        for name in ["assets/text.txt", "assets/blob", "assets/more.txt", "scripts/ignored.hal", "tests/ignored.rs", "docs/ignored.md", "examples/ignored.rs", "benches/ignored.rs", "target/ignored", "README.md"] { dir.write(name, "initial"); }
        let files = identity_files(&dir.0);
        let names: Vec<_> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["Cargo.toml", "assets/blob", "assets/more.txt", "assets/text.txt", "build.rs", "generated/one.inc", "generated/two.in", "src/lib.rs", "src/nested/mod.rs"]);
        let pkgs = [dir.package()];
        let before = closure_hash(&pkgs, 0);
        for name in ["scripts/ignored.hal", "tests/ignored.rs", "docs/ignored.md", "examples/ignored.rs", "benches/ignored.rs", "README.md", "src/fuzz/Cargo.lock", "src/notes.txt", "src/.hidden", "src/fuzz/fuzz_targets/one.rs"] { dir.write(name, "changed"); }
        assert_eq!(before, closure_hash(&pkgs, 0));
        dir.write("assets/text.txt", "changed");
        assert_ne!(before, closure_hash(&pkgs, 0));
    }

    #[test]
    fn identity_follows_build_script_includes() {
        let dir = Temp::new();
        let pkg = dir.0.join("pkg");
        dir.write("pkg/Cargo.toml", "[package]\nname = 'fixture'\nversion = '1.0.0'\n");
        dir.write("pkg/src/lib.rs", "");
        dir.write("pkg/build.rs", "include!(\"../shared_build.rs\");\n// include!(\"../ignored.rs\");\n");
        let script = r#"include!("shared_helper.rs"); const D: &str = include_str!("shared_data.txt"); fn main() {}"#;
        dir.write("shared_build.rs", script);
        dir.write("shared_helper.rs", "const N: u8 = 1;");
        dir.write("shared_data.txt", "initial");
        dir.write("ignored.rs", "// ignored");

        let names: Vec<_> = identity_files(&pkg).into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["../shared_build.rs", "../shared_data.txt", "../shared_helper.rs", "Cargo.toml", "build.rs", "src/lib.rs"]);
        assert_eq!(names, compiled_files(&pkg).into_iter().map(|(name, _)| name).collect::<Vec<_>>());

        let pkgs = [SrcPkg { dir: pkg.to_string_lossy().into_owned(), ..dir.package() }];
        let built = closure_manifest(&pkgs, 0);
        let before = manifest_hash(&built);
        dir.write("ignored.rs", "// changed");
        assert_eq!(before, closure_hash(&pkgs, 0), "commented include affected the identity");
        dir.write("shared_build.rs", &format!("{script}\n"));
        let after_script = closure_hash(&pkgs, 0);
        assert_ne!(before, after_script, "shared build script edit was missed");
        let message = diff_message("fixture", &built, &closure_manifest(&pkgs, 0), crate::tool_name());
        assert!(message.contains("changed fixture@1.0: ../shared_build.rs"), "{message}");
        dir.write("shared_helper.rs", "const N: u8 = 2;");
        let after_helper = closure_hash(&pkgs, 0);
        assert_ne!(after_script, after_helper, "nested Rust include edit was missed");
        dir.write("shared_data.txt", "changed");
        assert_ne!(after_helper, closure_hash(&pkgs, 0), "nested data include edit was missed");
    }

    #[test]
    fn a_crate_root_names_its_files_or_none() {
        let dir = Temp::new();
        dir.write("Cargo.toml", "");
        dir.write("src/lib.rs", "");
        dir.write("gen.rs", "pub const T: &str = include_str!(\"t.txt\"); mod inline { pub fn f() {} }");
        dir.write("t.txt", "");
        let files = |text: &str| {
            dir.write("build.rs", text);
            root_files(&dir.0, &dir.0.join("build.rs")).map(|v| v.iter().map(|p| relative(&dir.0, p)).collect::<Vec<_>>())
        };
        assert_eq!(files("fn main() {}").unwrap(), ["Cargo.toml", "build.rs"]);
        assert_eq!(files("#[path = \"gen.rs\"] #[allow(unused)] pub(crate) mod gen; fn main() {}").unwrap(), ["Cargo.toml", "build.rs", "gen.rs", "t.txt"]);
        assert_eq!(files("include!(\"gen.rs\"); fn main() {}").unwrap(), ["Cargo.toml", "build.rs", "gen.rs", "t.txt"]);
        for text in ["mod gen;", "mod gen { mod inner; }", "#[path = \"gen.rs\"] mod gen; mod other;", "#[cfg_attr(unix, path = \"gen.rs\")] mod gen;",
            "macro_rules! m { ($n:ident) => { mod $n; } }", "include!(concat!(env!(\"OUT_DIR\"), \"/a.rs\"));", "#[path = \"src/nested.rs\"] mod nested;"] {
            dir.write("src/nested.rs", "mod child;");
            assert_eq!(files(text), None, "{text}");
        }
    }

    #[test]
    fn literal_tokens() {
        assert_eq!(includes(r####"
            let quote = '"'; let lifetime: &'static str = "ignored";
            let byte = b'"'; let bytes = br#"include!("wrong.rs")"#;
            include /* comment */ ! [ "a\u{2e}rs", ];
            include_str!(r##"../data.txt"##);
            include_bytes!("../binary");
            include!("not-literal.rs" + suffix);
        "####), vec![("a.rs".into(), true), ("../data.txt".into(), false), ("../binary".into(), false)]);
    }

    #[test]
    fn path_attribute_tokens() {
        let found = r####"
            #[macro_use]
            #[path = "../../print_vfs.rs"] mod _print;
            #[ /* c */ path = r#"../a.rs"# ] mod a;
            #[path = "b\u{2e}rs"] mod b;
            # // c
             [path = "c.rs"] mod c;
        "####;
        assert!(!found.contains("include"));
        assert_eq!(includes(found), vec![("../../print_vfs.rs".into(), true), ("../a.rs".into(), true), ("b.rs".into(), true), ("c.rs".into(), true)]);
        for one in ["#[path = \"../../print_vfs.rs\"] mod _print;", "#[ /* c */ path = r#\"../a.rs\"# ]", "# // c\n [path = \"c.rs\"]"] {
            assert_eq!(includes(one).len(), 1, "{one}");
        }
        for ignored in [
            "// #[path = \"../x.rs\"]", "/* #[path = \"../x.rs\"] */", "const S: &str = \"#[path = \\\"../x.rs\\\"]\";",
            "const R: &str = r#\"#[path = \"../x.rs\"]\"#;", "#[serde(path = \"../x.rs\")]", "#![path = \"../x.rs\"]", "let path = \"../x.rs\";",
        ] {
            assert_eq!(includes(ignored), Vec::new(), "{ignored}");
            assert_eq!(includes(&format!("include_str!(\"d.txt\");\n{ignored}")), vec![("d.txt".into(), false)], "{ignored}");
        }
    }

    #[test]
    fn identity_and_compiled_files_follow_path_attributes() {
        let dir = Temp::new();
        let pkg = dir.0.join("pkg");
        dir.write("pkg/Cargo.toml", "[package]\nname = 'fixture'\nversion = '1.0.0'\n");
        dir.write("pkg/src/lib.rs", "#[macro_use]\n#[path = \"../../print_vfs.rs\"]\nmod _print;\n#[path = \"../dir_only\"]\nmod inline {}\n");
        dir.write("pkg/build.rs", "#[path = \"../shared_helper.rs\"] mod h;");
        dir.write("shared_helper.rs", "#[path = \"nested.rs\"] mod n;");
        dir.write("nested.rs", "pub const N: u8 = 1;");
        dir.write("print_vfs.rs", "macro_rules! eprintln { () => {} }");
        std::fs::create_dir(pkg.join("dir_only")).unwrap();
        // read without a probe first: a `.rs` entry that is no file is still no input
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.0.join("gone.rs"), pkg.join("src/dangling.rs")).unwrap();

        let (files, complete) = identity_files_checked(&pkg, |_| {});
        assert!(complete, "the empty inline module has no child module to resolve");
        let names: Vec<_> = files.into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["../nested.rs", "../print_vfs.rs", "../shared_helper.rs", "Cargo.toml", "build.rs", "src/lib.rs"]);
        assert_eq!(names, compiled_files(&pkg).into_iter().map(|(name, _)| name).collect::<Vec<_>>());

        let pkgs = [SrcPkg { dir: pkg.to_string_lossy().into_owned(), ..dir.package() }];
        for (name, text) in [("print_vfs.rs", "macro_rules! eprintln { () => { () } }"), ("nested.rs", "pub const N: u8 = 2;")] {
            let built = closure_manifest(&pkgs, 0);
            dir.write(name, text);
            assert_ne!(manifest_hash(&built), closure_hash(&pkgs, 0), "{name} edit was missed");
            let message = diff_message("fixture", &built, &closure_manifest(&pkgs, 0), crate::tool_name());
            assert!(message.contains(&format!("changed fixture@1.0: ../{name}")), "{message}");
        }
    }

    #[test]
    fn manifest_diff_and_data_roundtrip() {
        let dir = Temp::new();
        dir.write("Cargo.toml", "manifest");
        dir.write("src/lib.rs", "old");
        dir.write("src/removed.rs", "removed");
        let mut pkgs = [dir.package()];
        let built = closure_manifest(&pkgs, 0);
        assert_eq!(decode_manifest(&encode_manifest(&built)).unwrap(), built);
        assert!(decode_manifest(&[0]).is_err());
        dir.write("src/lib.rs", "new");
        dir.write("src/added.rs", "added");
        std::fs::remove_file(dir.0.join("src/removed.rs")).unwrap();
        pkgs[0].features.push("extra".into());
        let current = closure_manifest(&pkgs, 0);
        let message = diff_message("fixture", &built, &current, crate::tool_name());
        assert!(message.contains("provided crate fixture"));
        for line in ["changed fixture@1.0: src/lib.rs", "added fixture@1.0: src/added.rs", "removed fixture@1.0: src/removed.rs", "fixture@1.0 features:  -> extra"] { assert!(message.contains(line), "{message}"); }
        assert!(message.contains("rebuild relax by starting it through cargo: cargo run --profile host -p makepad-run --bin makepad --"), "{message}");
        pkgs[0].version = "2.0".into();
        let message = diff_message("fixture", &built, &closure_manifest(&pkgs, 0), crate::tool_name());
        assert!(message.contains("version: 1.0 -> <absent>"));
        assert!(message.contains("version: <absent> -> 2.0"));
        for i in 0..25 { dir.write(&format!("src/new{i}.rs"), "new"); }
        let message = diff_message("fixture", &Manifest::new(), &closure_manifest(&pkgs, 0), crate::tool_name());
        assert_eq!(message.lines().filter(|l| l.starts_with("  added ")).count(), 20);
        assert!(message.contains("8 more files"), "{message}");
    }

    #[test]
    fn dependency_features_and_immutable_packages() {
        let dir = Temp::new();
        dir.write("Cargo.toml", "manifest");
        dir.write("src/lib.rs", "library");
        let mut root = dir.package();
        root.deps = vec![1];
        let dep = SrcPkg { name: "dep".into(), version: "1".into(), dir: "/.cargo/registry/dep".into(), features: vec![], deps: vec![], proc_macro: false };
        let mut pkgs = [root, dep];
        let built = closure_manifest(&pkgs, 0);
        assert_eq!(built.keys().filter(|(p, _)| p == "dep@1").count(), 2);
        pkgs[0].features.push("host-shims".into());
        assert_eq!(built, closure_manifest(&pkgs, 0));
        pkgs[1].features.push("enabled".into());
        assert!(diff_message("fixture", &built, &closure_manifest(&pkgs, 0), crate::tool_name()).contains("dep@1 features:  -> enabled"));
        pkgs[1].proc_macro = true;
        let host = closure_manifest(&pkgs, 0);
        pkgs[1].features.clear();
        assert_eq!(host, closure_manifest(&pkgs, 0));
    }

    #[test]
    fn computed_includes_resolve_concat_and_flag_unresolved() {
        let dir = Temp::new();
        let pkg = dir.0.join("pkg");
        dir.write("pkg/Cargo.toml", "[package]\nname = 'fixture'\nversion = '1.0.0'\n");
        dir.write("pkg/data/a.txt", "hello");
        dir.write("pkg/src/b.txt", "world");
        dir.write("pkg-assets/data.txt", "sibling");
        dir.write("alt.rs", "pub const ALT: u32 = 1;");
        dir.write("pkg/src/lib.rs", concat!(
            "const A: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/data/\", \"a.txt\"));\n",
            "const B: &str = include_str!(concat!(\"b\", \".txt\"));\n",
            "const C: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"-assets/data.txt\"));\n",
            "#[cfg_attr(target_os = \"linux\", allow(dead_code), path = \"../../alt.rs\")] mod alt;\n",
            "fn cmp(include: u32, x: u32) -> bool { include != x }\n",
        ));
        let (files, complete) = identity_files_checked(&pkg, |_| {});
        assert!(complete, "literal concatenation, manifest paths, cfg_attr path and `include != x` must resolve completely");
        let names: Vec<_> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["../alt.rs", "../pkg-assets/data.txt", "Cargo.toml", "data/a.txt", "src/b.txt", "src/lib.rs"]);

        // A manifest directory normalized from "." still produces relative include paths.
        let mut visited = Vec::new();
        follow_includes(std::path::Path::new(""), vec![(pkg.join("src/lib.rs"), true)],
            |p| visited.push(p.to_owned()), |_| {}, |_, _| ());
        assert!(visited.contains(&PathBuf::from("data/a.txt")));

        // Pure cfg_attr path file without any `include` substring must still pass the prefilter.
        dir.write("pkg/src/lib.rs", "#[cfg_attr(target_os = \"linux\", path = \"../../alt.rs\")] mod alt;\n");
        let (files, complete) = identity_files_checked(&pkg, |_| {});
        assert!(complete);
        let names: Vec<_> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["../alt.rs", "Cargo.toml", "src/lib.rs"]);

        for bad in [
            "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));",
            "mod inner { #[cfg_attr(target_os = \"linux\", path = \"bar.rs\")] mod bar; }",
            "mod inner { #[path = \"bar.rs\"] mod bar; }",
            "#[path = \"../dir\"] mod outer { mod nested; }",
            "#[cfg_attr(foo, path = \"../dir\")] #[allow(dead_code)] pub(crate) unsafe mod r#outer { mod nested; }",
            "const G: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/../escape.rs\"));\n",
            "const G: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"-sibling/x.rs\"));\n",
            "const G: &str = include_str!(env!(\"OTHER_ENV\"));\n",
            "#[path = some_macro!()] mod m;\n",
            "#[cfg_attr(foo, path = bad!())] mod m;\n",
        ] {
            dir.write("pkg/src/lib.rs", bad);
            let (_, complete) = identity_files_checked(&pkg, |_| {});
            assert!(!complete, "target cannot be statically established: {bad}");
        }
    }

    #[test]
    fn the_refusal_says_the_cargo_run_that_rebuilds_makepad() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(rebuild_command(&args(&["run", "makepad-example-counter"])), "cargo run --profile host -p makepad-run --bin makepad -- run makepad-example-counter");
        assert_eq!(rebuild_command(&args(&["run", "x", "--", "a b", "it's"])), "cargo run --profile host -p makepad-run --bin makepad -- run x -- 'a b' 'it'\\''s'");
        assert_eq!(rebuild_command(&[]), "cargo run --profile host -p makepad-run --bin makepad -- run <package>");
    }
}
