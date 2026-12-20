//! Resolve named content conflicts in Git's merge tree. All inputs are immutable
//! objects. Never substitute a partial resolution for the tree Git produced.
#![forbid(unsafe_code)]

use makepad_git::{GitError, ObjectId, Repository};
use makepad_strict_json::Value;
use makepad_toml_parser::{parse_toml, Toml};
use std::collections::{HashMap, HashSet};
use std::path::Path;

type Merge<T> = Result<T, String>;
type Rows<T> = Vec<(String, T)>;

// All triples are [ancestor, ours, theirs]. Absence participates in the same
// comparison as presence, so a deletion never wins over an edit.
fn choose<T: PartialEq>([b, o, t]: [T; 3]) -> Result<T, ()> {
    if o == t || b == t { Ok(o) } else if b == o { Ok(t) } else { Err(()) }
}

/// Keep base order. An insertion belongs before the next surviving base key
/// on that side. At a shared anchor, ours goes first. Never guess which of
/// several identically named entries moved or changed.
fn align<'a, T>(rows: [&'a Rows<T>; 3]) -> Merge<Vec<(&'a str, [Option<&'a T>; 3])>> {
    let base: HashMap<_, _> = rows[0].iter().enumerate().map(|(i, (k, _))| (k.as_str(), i)).collect();
    let mut before = vec![Vec::new(); rows[0].len() + 1];
    let mut entries = HashMap::<&str, [Option<&T>; 3]>::new();
    for (side, list) in rows.iter().enumerate() {
        let mut next = 0;
        let mut added = Vec::new();
        for (k, v) in list.iter() {
            let item = entries.entry(k).or_default();
            if item[side].replace(v).is_some() { return Err(format!("duplicate key: {k}")); }
            if let Some(&i) = base.get(k.as_str()) {
                if i < next { return Err(format!("reordered key: {k}")); }
                before[i].append(&mut added);
                next = i + 1;
            } else if side == 1 || item[1].is_none() {
                added.push(k.as_str());
            }
        }
        before[rows[0].len()].append(&mut added);
    }
    let mut out = Vec::with_capacity(entries.len());
    for (i, keys) in before.into_iter().enumerate() {
        for k in keys.into_iter().chain(rows[0].get(i).map(|(k, _)| k.as_str())) {
            out.push((k, entries[k]));
        }
    }
    Ok(out)
}

type Entry = (u32, ObjectId);
type Directories = HashMap<ObjectId, HashMap<String, Entry>>;

fn entry(repo: &mut Repository, dirs: &mut Directories, mut tree: ObjectId, path: &str) -> Merge<Option<Entry>> {
    let mut parts = path.split('/').peekable();
    while let Some(name) = parts.next() {
        // Many paths in one directory should decode its tree just once.
        if let std::collections::hash_map::Entry::Vacant(slot) = dirs.entry(tree) {
            let dir = repo.read_tree(&tree).map_err(|e| e.to_string())?;
            slot.insert(dir.entries.into_iter().map(|e| (e.name, (e.mode, e.oid))).collect());
        }
        let Some(&(mode, oid)) = dirs[&tree].get(name) else { return Ok(None) };
        if parts.peek().is_none() { return Ok(Some((mode, oid))); }
        if mode != 0o040000 { return Err("file/directory conflict".into()); }
        tree = oid;
    }
    Err("missing path".into())
}

fn resolve_file(repo: &mut Repository, dirs: &mut Directories, [b, o, t, tree]: [ObjectId; 4], path: &str) -> Merge<String> {
    let mut get = |root| entry(repo, dirs, root, path);
    let (Some((mode, ours)), Some((other, theirs))) = (get(o)?, get(t)?) else {
        return Err("missing or deleted on one side".into());
    };
    let base = get(b)?;
    if !matches!(mode, 0o100644 | 0o100755) || mode != other
        || base.is_some_and(|(m, _)| !matches!(m, 0o100644 | 0o100755))
        || get(tree)?.map(|e| e.0) != Some(mode)
    {
        return Err("file type or mode conflict".into());
    }
    let mut read = |id| {
        let bytes = repo.read_blob(&id).map_err(|e| e.to_string())?;
        if bytes.contains(&0) { return Err("binary blob".to_string()); }
        String::from_utf8(bytes).map_err(|_| "non-UTF-8 blob".to_string())
    };
    let ours = read(ours)?;
    let theirs = read(theirs)?;
    let ancestor = base.map(|(_, id)| read(id)).transpose()?;
    let b = ancestor.as_deref().unwrap_or("");
    if path.ends_with(".rs") {
        merge_rust_3way(b, &ours, &theirs)
    } else if path.ends_with(".toml") {
        merge_toml_3way(b, &ours, &theirs)
    } else {
        merge_json_3way(ancestor.as_deref(), &ours, &theirs)
    }
}

#[derive(Default)]
struct Patch<'a> {
    files: HashMap<&'a str, String>,
    dirs: HashMap<&'a str, Patch<'a>>,
}

impl<'a> Patch<'a> {
    fn insert(&mut self, path: &'a str, text: String) {
        let mut at = self;
        let mut parts = path.split('/');
        let file = parts.next_back().unwrap();
        for name in parts { at = at.dirs.entry(name).or_default(); }
        at.files.insert(file, text);
    }

    fn write(mut self, repo: &mut Repository, oid: ObjectId) -> Result<ObjectId, GitError> {
        let mut tree = repo.read_tree(&oid)?;
        for e in &mut tree.entries {
            if let Some(dir) = self.dirs.remove(e.name.as_str()) {
                e.oid = dir.write(repo, e.oid)?;
            } else if let Some(text) = self.files.remove(e.name.as_str()) {
                e.oid = repo.write_blob(text.as_bytes())?;
            }
        }
        if !self.files.is_empty() || !self.dirs.is_empty() {
            return Err(GitError::InvalidObject("missing conflict entry".into()));
        }
        // write_tree sorts directories as name/ and keeps the original modes.
        repo.write_tree(&tree)
    }
}

pub(crate) fn resolve_tree_conflicts(dir: &Path, ours: &str, theirs: &str, retired_base: Option<&str>, tree: &str, conflicts: &[String]) -> Result<String, Vec<String>> {
    let failed = |why: String| conflicts.iter().map(|p| format!("{p} ({why})")).collect::<Vec<_>>();
    crate::gitread::with(dir, |_, repo| {
        let git = |e: GitError| failed(e.to_string());
        let id = |s: &str| ObjectId::from_hex(s).map_err(|e| failed(e.to_string()));
        let o = id(ours)?;
        let t = id(theirs)?;
        let tree = id(tree)?;
        let b = if let Some(mb) = retired_base {
            id(mb)?
        } else {
            let bases = makepad_git::merge_bases(repo, o, t).map_err(git)?;
            let &[base] = bases.as_slice() else { return Err(failed("no unique merge base".into())) };
            base
        };
        let trees = [repo.read_commit(&b).map_err(git)?.tree, repo.read_commit(&o).map_err(git)?.tree,
            repo.read_commit(&t).map_err(git)?.tree, tree];
        let mut patch = Patch::default();
        let mut dirs = Directories::new();
        let mut unresolved = Vec::new();
        for p in conflicts {
            if !p.ends_with(".rs") && !p.ends_with(".toml") && !p.ends_with(".json") {
                unresolved.push(p.clone());
                continue;
            }
            match resolve_file(repo, &mut dirs, trees, p) {
                Ok(text) => patch.insert(p, text),
                Err(why) => unresolved.push(format!("{p} ({why})")),
            }
        }
        if !unresolved.is_empty() { return Err(unresolved); }
        patch.write(repo, tree).map(|id| id.to_hex()).map_err(git)
    }).unwrap_or_else(|| Err(failed("cannot read repository".into())))
}

// JSON objects merge by property. Registry records are atomic at their id,
// even if the two divergent edits touched different fields of that record.
fn json_value(values: [&Value; 3], path: &str) -> Merge<Value> {
    let conflict = || format!("key conflict: {path}");
    match values {
        [Value::Obj(b), Value::Obj(o), Value::Obj(t)] => {
            let mut out = Vec::new();
            for (k, v) in align([b, o, t])? {
                let key = format!("{path}.{k}");
                match choose(v) {
                    Ok(Some(value)) => out.push((k.to_string(), value.clone())),
                    Ok(None) => {}
                    Err(()) => {
                        let [Some(b), Some(o), Some(t)] = v else { return Err(format!("key conflict: {key}")) };
                        out.push((k.to_string(), json_value([b, o, t], &key)?));
                    }
                }
            }
            Ok(Value::Obj(out))
        }
        [Value::Arr(b), Value::Arr(o), Value::Arr(t)] => {
            let lists = [b, o, t];
            let all = || lists.iter().flat_map(|list| list.iter());
            let field = if all().all(|v| v.as_str().is_some()) {
                None
            } else {
                Some(["id", "name"].into_iter().find(|k| all().all(|v| v.get(k).and_then(Value::as_str).is_some())).ok_or_else(conflict)?)
            };
            let rows = lists.map(|list| list.iter().map(|v| {
                let key = field.map_or(v, |k| v.get(k).unwrap()).as_str().unwrap();
                (key.to_string(), v)
            }).collect());
            let mut out = Vec::new();
            for (k, v) in align(rows.each_ref())? {
                if let Some(&item) = choose(v).map_err(|_| format!("key conflict: {path}[{k}]"))? {
                    out.push(item.clone());
                }
            }
            Ok(Value::Arr(out))
        }
        _ => Err(conflict()),
    }
}

fn pretty_json(v: &Value, out: &mut String, indent: usize) {
    let (open, close, len) = match v {
        Value::Arr(a) if !a.is_empty() => ('[', ']', a.len()),
        Value::Obj(o) if !o.is_empty() => ('{', '}', o.len()),
        _ => return v.write_into(out),
    };
    out.push(open);
    for i in 0..len {
        if i > 0 { out.push(','); }
        out.push('\n');
        out.push_str(&" ".repeat(indent + 2));
        let item = match v {
            Value::Arr(a) => &a[i],
            Value::Obj(o) => {
                Value::Str(o[i].0.clone()).write_into(out);
                out.push_str(": ");
                &o[i].1
            }
            _ => unreachable!(),
        };
        pretty_json(item, out, indent + 2);
    }
    out.push('\n');
    out.push_str(&" ".repeat(indent));
    out.push(close);
}

fn merge_json_3way(base: Option<&str>, ours: &str, theirs: &str) -> Merge<String> {
    let parse = |s: &str| makepad_strict_json::parse(s.as_bytes()).map_err(|e| format!("invalid JSON: {e}"));
    let o = parse(ours)?;
    let t = parse(theirs)?;
    let b = match base {
        Some(s) => parse(s)?,
        None if matches!(o, Value::Arr(_)) => Value::Arr(Vec::new()),
        None => Value::Obj(Vec::new()),
    };
    let merged = json_value([&b, &o, &t], "$")?;
    let mut out = String::new();
    pretty_json(&merged, &mut out, 0);
    if ours.ends_with('\n') { out.push('\n'); }
    if parse(&out)? != merged { return Err("JSON round trip failed".into()); }
    Ok(out)
}

// TOML's parser gives us exact string spans, including the quotes. Find the
// record boundaries separately so a commented-out key, or a newline inside
// a value, never becomes a section boundary.
#[derive(PartialEq, Default)]
struct Section<'a> {
    header: &'a str,
    entries: Rows<Record<'a>>,
}

#[derive(PartialEq)]
struct Record<'a> {
    text: &'a str,
    array: Option<(usize, usize)>,
}

fn toml_name(name: &str) -> Merge<String> {
    // Let the parser distinguish dotted keys from a dot in a quoted key.
    let doc = parse_toml(&format!("{name} = 0")).map_err(|e| e.to_string())?;
    let mut table = &doc.root;
    let mut parts = Vec::new();
    while let Some((key, v)) = table.first_key_value() {
        parts.push(if key.contains(['.', '"', '\\']) { format!("{key:?}") } else { key.clone() });
        let Toml::Table(next) = v else { break };
        table = next;
    }
    Ok(parts.join("."))
}

fn toml_sections(s: &str) -> Merge<(Rows<Section<'_>>, &str)> {
    parse_toml(s).map_err(|e| e.to_string())?;
    let mut sections = vec![(String::new(), Section::default())];
    let bytes = s.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() { i += 1; continue; }
        if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
            continue;
        }
        let first = i;
        let (mut depth, mut eq, mut close) = (0usize, None, None);
        while let Some(&c) = bytes.get(i) {
            i += 1;
            match c {
                b'\n' if depth == 0 => break,
                b'#' => while i < bytes.len() && bytes[i] != b'\n' { i += 1; },
                b'"' | b'\'' => {
                    let triple = bytes[i..].starts_with(&[c, c]);
                    if triple { i += 2; }
                    while let Some(&ch) = bytes.get(i) {
                        i += 1;
                        if ch == b'\\' && c == b'"' {
                            i += 1;
                        } else if ch == c {
                            if !triple { break; }
                            if bytes[i..].starts_with(&[c, c]) {
                                while bytes.get(i) == Some(&c) { i += 1; }
                                break;
                            }
                        }
                    }
                }
                b'=' if depth == 0 => eq = Some(i - 1),
                b'[' | b'{' => depth += 1,
                b']' | b'}' => {
                    depth = depth.checked_sub(1).ok_or("unbalanced TOML")?;
                    if depth == 0 { close = Some(i - 1); }
                }
                _ => {}
            }
        }
        let text = &s[start..i];
        if bytes[first] == b'[' {
            let end = close.ok_or("missing TOML section end")?;
            let n = if bytes[first + 1] == b'[' { 2 } else { 1 };
            let name = toml_name(&s[first + n..end + 1 - n])?;
            let key = if n == 2 { format!("[[{name}]]") } else { format!("[{name}]") };
            sections.push((key, Section { header: text, entries: Vec::new() }));
        } else {
            let eq = eq.ok_or("missing TOML assignment")?;
            let key = toml_name(&s[first..eq])?;
            let value = s[eq + 1..i].trim_start();
            let array = if value.starts_with('[') {
                Some((i - value.len() - start, close.ok_or("missing array end")? - start))
            } else { None };
            sections.last_mut().unwrap().1.entries.push((key, Record { text, array }));
        }
        start = i;
    }
    // Array tables with a name (e.g. Cargo's [[bin]]) have a stable identity.
    // Repeated anonymous headers remain ambiguous and align will refuse them.
    for (name, section) in &mut sections {
        if !name.starts_with("[[") { continue; }
        if let Some((_, record)) = section.entries.iter().find(|(k, _)| k == "name") {
            let doc = parse_toml(record.text).map_err(|e| e.to_string())?;
            if let Some(id) = doc.root.get("name").and_then(Toml::as_str) {
                name.push_str(&format!(" {id:?}"));
            }
        }
    }
    Ok((sections, &s[start..]))
}

#[derive(PartialEq)]
struct Element<'a> {
    gap: &'a str,
    literal: &'a str,
    comment: &'a str,
}

struct Strings<'a> {
    prefix: &'a str,
    elements: Rows<Element<'a>>,
    comma: bool,
    tail: &'a str,
}

fn string_array<'a>(record: &Record<'a>) -> Option<Strings<'a>> {
    let (open, close) = record.array?;
    let s = record.text;
    let doc = parse_toml(s).ok()?;
    let mut value = doc.root.values().next()?;
    while let Toml::Table(table) = value { value = table.values().next()?; }
    let items = value.as_array()?;
    let mut elements = Vec::new();
    let (mut at, mut comma) = (open + 1, false);
    for (index, v) in items.iter().enumerate() {
        let Toml::Str(key, span) = v else { return None };
        let gap = &s[at..span.start];
        at = span.end();
        let limit = items.get(index + 1).map_or(close, |n| n.span().map_or(close, |sp| sp.start));
        let rest = &s[at..limit];
        let trimmed = rest.trim_start_matches([' ', '\t']);
        comma = trimmed.starts_with(',');
        if index + 1 < items.len() && !comma { return None; }
        if comma { at += rest.len() - trimmed.len() + 1; }
        let line = s[at..limit].split(['\r', '\n']).next()?;
        let comment = if line.trim_start().starts_with('#') { line } else { "" };
        at += comment.len();
        let literal = &s[span.start..span.end() + if comma { rest.len() - trimmed.len() } else { 0 }];
        elements.push((key.clone(), Element { gap, literal, comment }));
    }
    Some(Strings { prefix: &s[..=open], elements, comma, tail: &s[at..] })
}

fn toml_array([b, o, t]: [&Record<'_>; 3], key: &str) -> Merge<String> {
    let conflict = || format!("key conflict: {key}");
    let [Some(b), Some(o), Some(t)] = [b, o, t].map(string_array) else { return Err(conflict()) };
    let arrays = [&b, &o, &t];
    let mut out = choose(arrays.map(|a| a.prefix)).map_err(|_| conflict())?.to_string();
    let tail = choose(arrays.map(|a| a.tail)).map_err(|_| conflict())?;
    let comma = choose(arrays.map(|a| a.comma)).map_err(|_| conflict())?;
    let mut elements = Vec::new();
    for (k, v) in align(arrays.map(|a| &a.elements))? {
        if let Some(item) = choose(v).map_err(|_| format!("key conflict: {key}[{k}]"))? {
            elements.push(item);
        }
    }
    for (i, item) in elements.iter().enumerate() {
        out.push_str(item.gap);
        out.push_str(item.literal);
        if comma || i + 1 < elements.len() { out.push(','); }
        out.push_str(item.comment);
    }
    out.push_str(tail);
    Ok(out)
}

fn merge_toml_3way(base: &str, ours: &str, theirs: &str) -> Merge<String> {
    let docs = [toml_sections(base)?, toml_sections(ours)?, toml_sections(theirs)?];
    let mut out = String::new();
    let newline = if ours.contains("\r\n") { "\r\n" } else { "\n" };
    let append = |out: &mut String, s: &str| {
        if !out.is_empty() && !out.ends_with('\n') && !s.is_empty() { out.push_str(newline); }
        out.push_str(s);
    };
    for (name, sections) in align(docs.each_ref().map(|d| &d.0))? {
        let conflict = || format!("section conflict: {name}");
        let empty = Section::default();
        let [b, o, t] = sections;
        let (Some(o), Some(t)) = (o, t) else {
            if let Some(s) = choose(sections).map_err(|_| conflict())? {
                append(&mut out, s.header);
                for (_, record) in &s.entries { append(&mut out, record.text); }
            }
            continue;
        };
        let all = [b.unwrap_or(&empty), o, t];
        let header = choose(all.map(|s| s.header)).map_err(|_| conflict())?;
        append(&mut out, header);
        for (k, v) in align(all.map(|s| &s.entries))? {
            match choose(v) {
                Ok(Some(r)) => append(&mut out, r.text),
                Ok(None) => {}
                Err(()) => {
                    let key = format!("{name} {k}");
                    let [Some(b), Some(o), Some(t)] = v else { return Err(format!("key conflict: {key}")) };
                    append(&mut out, &toml_array([b, o, t], key.trim())?);
                }
            }
        }
    }
    out.push_str(choose(docs.each_ref().map(|d| d.1)).map_err(|_| "TOML trailing comment conflict")?);
    parse_toml(&out).map_err(|e| e.to_string())?;
    Ok(out)
}

// Rust. Token offsets always refer to the original UTF-8 input. A group's
// opening token skips its entire balanced contents in one step. Comments
// participate in equality (including docs and comments inside a function).
#[derive(Clone, Copy)]
struct Token<'a> {
    s: &'a str,
    at: usize,
    skip: usize,
}

impl Token<'_> {
    fn end(&self) -> usize { self.at + self.s.len() }
    fn comment(&self) -> bool { self.s.starts_with("//") || self.s.starts_with("/*") }
    fn outer_doc(&self) -> bool {
        (self.s.starts_with("///") && !self.s.starts_with("////"))
            || (self.s.starts_with("/**") && !self.s.starts_with("/***") && self.s != "/**/")
    }
}

fn word(c: u8) -> bool { c.is_ascii_alphanumeric() || c == b'_' || !c.is_ascii() }

fn quoted(bytes: &[u8], quote: usize) -> Merge<usize> {
    let mut i = quote + 1;
    while let Some(&c) = bytes.get(i) {
        i += 1;
        if c == bytes[quote] { return Ok(i); }
        if c == b'\\' { i += 1; }
    }
    Err("unclosed Rust literal".into())
}

fn rust_tokens(src: &str) -> Merge<Vec<Token<'_>>> {
    let bytes = src.as_bytes();
    let mut out: Vec<Token<'_>> = Vec::new();
    let mut stack = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let rest = &bytes[i..];
        let c = bytes[i];
        i += 1;
        if c.is_ascii_whitespace() { continue; }
        let raw = if rest.starts_with(b"br") || rest.starts_with(b"cr") { 2 } else if c == b'r' { 1 } else { 0 };
        let hashes = if raw > 0 { rest[raw..].iter().take_while(|&&b| b == b'#').count() } else { 0 };
        let shebang = start == 0 && src.starts_with("#!") && !src[2..].trim_start().starts_with('[');
        if rest.starts_with(b"//") || shebang {
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
            if bytes.get(i - 1) == Some(&b'\r') { i -= 1; }
        } else if rest.starts_with(b"/*") {
            i += 1;
            let mut depth = 1;
            while depth > 0 {
                if i == bytes.len() { return Err("unclosed block comment".into()); }
                if bytes[i..].starts_with(b"/*") { depth += 1; i += 2; }
                else if bytes[i..].starts_with(b"*/") { depth -= 1; i += 2; }
                else { i += 1; }
            }
        } else if raw > 0 && rest.get(raw + hashes) == Some(&b'"') {
            i = start + raw + hashes + 1;
            loop {
                let Some(&ch) = bytes.get(i) else { return Err("unclosed raw string".into()) };
                i += 1;
                if ch != b'"' { continue; }
                let mut n = 0;
                while n < hashes && bytes.get(i) == Some(&b'#') { n += 1; i += 1; }
                if n == hashes { break; }
            }
        } else if c == b'"' || rest.starts_with(b"b\"") || rest.starts_with(b"c\"") {
            i = quoted(bytes, if c == b'"' { start } else { i })?;
        } else if c == b'\'' || rest.starts_with(b"b'") {
            let quote = if c == b'\'' { start } else { i };
            i = quote + 1;
            if c == b'\'' && bytes.get(i).is_some_and(|&ch| word(ch)) {
                while bytes.get(i).is_some_and(|&ch| word(ch)) { i += 1; }
                if bytes.get(i) == Some(&b'\'') {
                    if src[quote + 1..i].chars().count() != 1 { return Err("invalid character literal".into()); }
                    i += 1;
                } // otherwise a lifetime or label
            } else {
                i = quoted(bytes, quote)?;
                let ch = &src[quote + 1..i - 1];
                if ch.contains('\n') || (!ch.starts_with('\\') && ch.chars().count() != 1) {
                    return Err("invalid character literal".into());
                }
            }
        } else if word(c) {
            if rest.starts_with(b"r#") && rest.get(2).is_some_and(|&ch| word(ch)) { i += 1; }
            while bytes.get(i).is_some_and(|&ch| word(ch)) { i += 1; }
        } else if matches!(c, b'(' | b'[' | b'{') {
            stack.push((out.len(), match c { b'(' => b')', b'[' => b']', _ => b'}' }));
        } else if matches!(c, b')' | b']' | b'}') {
            let Some((open, expected)) = stack.pop() else { return Err("unmatched closing delimiter".into()) };
            if c != expected { return Err("mismatched Rust delimiters".into()); }
            out[open].skip = out.len() + 1 - open;
        } else if matches!(rest.get(..2), Some(b"::" | b"->" | b"=>" | b".." | b"&&" | b"||" |
            b"==" | b"!=" | b"<=" | b">=" | b"+=" | b"-=" | b"*=" | b"/=" | b"%=" | b"&=" | b"|=" | b"^=")) {
            i += 1;
        }
        out.push(Token { s: &src[start..i], at: start, skip: 1 });
    }
    if !stack.is_empty() { return Err("unclosed Rust delimiter".into()); }
    Ok(out)
}

#[derive(Clone, Copy)]
struct Region<'a> {
    src: &'a str,
    tokens: &'a [Token<'a>],
    start: usize,
    end: usize,
}

struct Item<'a> {
    gap: &'a str,
    text: &'a str,
    tokens: &'a [Token<'a>],
    body: Option<Region<'a>>,
}

impl PartialEq for Item<'_> {
    fn eq(&self, other: &Self) -> bool {
        // Compare normalized token sequences directly, without hash collisions.
        self.text == other.text || self.tokens.iter().map(|t| t.s).eq(other.tokens.iter().map(|t| t.s))
    }
}

struct Scope<'a> {
    preamble: &'a str,
    items: Rows<Item<'a>>,
    tail: &'a str,
}

fn normalized(tokens: &[Token<'_>]) -> String {
    let mut out = String::new();
    for t in tokens.iter().filter(|t| !t.comment()) {
        if out.as_bytes().last().is_some_and(|&c| word(c)) && word(t.s.as_bytes()[0]) { out.push(' '); }
        out.push_str(t.s);
    }
    out
}

fn skip_comments(tokens: &[Token<'_>], mut i: usize) -> usize {
    while tokens.get(i).is_some_and(Token::comment) { i += 1; }
    i
}

/// Return the item's identity, the token just past it, and the opening
/// brace of a recursively mergeable body, if any.
fn rust_item(tokens: &[Token<'_>], mut i: usize) -> Merge<(String, usize, Option<usize>)> {
    let s = |i: usize| tokens.get(i).map_or("", |t| t.s);
    let next = |i: usize| skip_comments(tokens, i + 1);
    let ident = |i: usize| s(i).as_bytes().first().is_some_and(|&c| word(c) && !c.is_ascii_digit());
    if s(i) == "pub" {
        i = next(i);
        if s(i) == "(" { i = skip_comments(tokens, i + tokens[i].skip); }
    }
    loop {
        match s(i) {
            "async" | "unsafe" | "default" | "auto" if s(next(i)) != "!" => i = next(i),
            "const" if matches!(s(next(i)), "fn" | "unsafe" | "extern" | "async") => i = next(i),
            "extern" => {
                let mut j = next(i);
                if s(j).starts_with('"') { j = next(j); }
                if s(j) == "fn" { i = j; } else { break; }
            }
            _ => break,
        }
    }
    let kind = s(i);
    let mut name = next(i);
    let mut semicolon = matches!(kind, "use" | "const" | "static" | "type");
    let mut key = match kind {
        "impl" | "use" => String::new(),
        "fn" | "struct" | "enum" | "union" | "trait" | "mod" | "type" | "const" | "static" => {
            if kind == "static" && s(name) == "mut" { name = next(name); }
            if !ident(name) { return Err(format!("missing {kind} name")); }
            format!("{kind} {}", s(name).trim_start_matches("r#"))
        }
        "extern" if s(name) == "crate" => {
            semicolon = true;
            name = next(name);
            if !ident(name) { return Err("missing extern crate name".into()); }
            format!("extern crate {}", s(name))
        }
        "extern" => if s(name).starts_with('"') { format!("extern {}", s(name)) } else { "extern".into() },
        _ => {
            let mut j = if kind == "::" { next(i) } else { i };
            if !ident(j) { return Err("unsupported Rust item".into()); }
            j = next(j);
            while s(j) == "::" && ident(next(j)) { j = next(next(j)); }
            if s(j) != "!" { return Err(format!("unsupported Rust item: {kind}")); }
            let mut key = normalized(&tokens[i..=j]);
            j = next(j);
            if kind == "macro_rules" && ident(j) {
                key.push(' ');
                key.push_str(s(j));
                j = next(j);
            }
            if !matches!(s(j), "{" | "[" | "(") { return Err(format!("invalid macro: {key}")); }
            let mut end = j + tokens[j].skip;
            if s(j) != "{" {
                end = skip_comments(tokens, end);
                if s(end) != ";" { return Err(format!("missing semicolon: {key}")); }
                end += 1;
            }
            return Ok((key, end, None));
        }
    };
    let mut j = i + 1;
    let mut angles = 0usize;
    while j < tokens.len() {
        match s(j) {
            ";" => {
                if matches!(kind, "impl" | "union" | "enum") { break; }
                if kind == "use" { key = format!("use {}", normalized(&tokens[i + 1..j])); }
                return Ok((key, j + 1, None));
            }
            "<" => angles += 1,
            ">" => angles = angles.saturating_sub(1),
            "{" if !semicolon && angles == 0 => {
                if kind == "impl" { key = format!("impl {}", normalized(&tokens[i + 1..j])); }
                let body = matches!(kind, "impl" | "mod" | "trait").then_some(j);
                return Ok((key, j + tokens[j].skip, body));
            }
            _ => {}
        }
        j += tokens[j].skip;
    }
    Err(format!("unterminated Rust item: {kind}"))
}

impl<'a> Region<'a> {
    fn parse(self) -> Merge<Scope<'a>> {
        let Self { src, tokens, start, end } = self;
        let s = |i: usize| tokens.get(i).map_or("", |t| t.s);
        let mut i = 0;
        while let Some(t) = tokens.get(i) {
            if (t.comment() && !t.outer_doc()) || t.s.starts_with("#!") {
                i += 1;
            } else if t.s == "#" && s(skip_comments(tokens, i + 1)) == "!" {
                let bracket = skip_comments(tokens, skip_comments(tokens, i + 1) + 1);
                if s(bracket) != "[" { return Err("invalid inner attribute".into()); }
                i = bracket + tokens[bracket].skip;
            } else { break; }
        }
        let mut at = if i == 0 { start } else { tokens[i - 1].end() };
        let preamble = &src[start..at];
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        while i < tokens.len() {
            let first = i;
            i = skip_comments(tokens, i);
            if i == tokens.len() { break; }
            while s(i) == "#" {
                let bracket = skip_comments(tokens, i + 1);
                if s(bracket) != "[" { return Err("invalid outer attribute".into()); }
                i = skip_comments(tokens, bracket + tokens[bracket].skip);
            }
            let (key, past, open) = rust_item(tokens, i)?;
            if !seen.insert(key.clone()) { return Err(format!("duplicate item: {key}")); }
            i = past;
            // Keep an end-of-line comment with the item it explains.
            while let Some(t) = tokens.get(i) {
                if !t.comment() || t.outer_doc() || src[tokens[i - 1].end()..t.at].contains('\n') { break; }
                i += 1;
            }
            let body = open.map(|j| Region {
                src, tokens: &tokens[j + 1..past - 1], start: tokens[j].end(), end: tokens[past - 1].at,
            });
            let gap = &src[at..tokens[first].at];
            at = tokens[i - 1].end();
            items.push((key, Item { gap, text: &src[tokens[first].at..at], tokens: &tokens[first..i], body }));
        }
        Ok(Scope { preamble, items, tail: &src[at..end] })
    }
}

fn rust_preamble([b, o, t]: [&str; 3], newline: &str) -> Merge<String> {
    if let Ok(header) = choose([b, o, t]) { return Ok(header.into()); }
    // Only combine complete additions to a common header. Changes within
    // an existing comment or attribute have no independent identity.
    if let (Some(left), Some(right)) = (o.strip_prefix(b), t.strip_prefix(b)) {
        if b.is_empty() || (left.starts_with(newline) && right.starts_with(newline)) {
            return Ok(format!("{o}{}{right}", if right.starts_with(newline) { "" } else { newline }));
        }
    }
    Err("item conflict: preamble".into())
}

enum Piece<'a> {
    Text(&'a str),
    Body([Region<'a>; 3], String),
}

// A lane can edit an existing import group in place. Treat two rewrites
// of that group as edits of one item, not two new imports of its old names.
fn match_import_groups(scopes: &mut [Scope<'_>; 3]) {
    let mut groups = HashMap::<String, [Vec<usize>; 3]>::new();
    for (side, scope) in scopes.iter().enumerate() {
        for (i, (key, _)) in scope.items.iter().enumerate() {
            let Some((path, _)) = key.strip_prefix("use ").and_then(|s| s.split_once('{')) else { continue };
            groups.entry(path.to_string()).or_default()[side].push(i);
        }
    }
    for [base, ours, theirs] in groups.into_values() {
        let &[b] = base.as_slice() else { continue };
        if ours.len() > 1 || theirs.len() > 1 { continue; }
        let key = scopes[0].items[b].0.clone();
        if let Some(&i) = ours.first() { scopes[1].items[i].0.clone_from(&key); }
        if let Some(&i) = theirs.first() { scopes[2].items[i].0.clone_from(&key); }
    }
}

fn rust_scope<'a>(regions: [Region<'a>; 3], parent: &str, newline: &'static str, out: &mut String, pending: &mut Vec<Piece<'a>>) -> Merge<()> {
    let [base, ours, theirs] = regions;
    let mut scopes = [base.parse()?, ours.parse()?, theirs.parse()?];
    match_import_groups(&mut scopes);
    let refs = scopes.each_ref();
    let preamble = rust_preamble(refs.map(|s| s.preamble), newline)?;
    out.push_str(&preamble);
    let at = pending.len();
    let mut previous_addition = None;
    let mut first = true;
    let mut line_end = !preamble.is_empty() && !refs.iter().any(|s| {
        s.preamble == preamble && s.items.first().is_some_and(|(_, item)| !item.gap.contains('\n'))
    });
    for (key, items) in align(refs.map(|s| &s.items))? {
        let conflict = || if parent.is_empty() {
            format!("item conflict: {key}")
        } else {
            format!("item conflict: {parent}::{}", key.strip_prefix("fn ").unwrap_or(key))
        };
        let [b, o, t] = items;
        if o.is_none() || t.is_none() {
            if choose(items).map_err(|_| conflict())?.is_none() { continue; }
        }
        let item = o.or(t).unwrap();
        // The leading gap belongs to the scope. A deletion can promote an
        // insertion from the other branch to the first position.
        let gap = if first {
            let leading = refs.map(|s| s.items.first().map(|(_, v)| v.gap));
            choose(leading).ok().flatten().unwrap_or(item.gap)
        } else if let [Some(b), Some(o), Some(t)] = items {
            choose([b.gap, o.gap, t.gap]).unwrap_or(o.gap)
        } else { item.gap };
        let addition = b.is_none().then_some(o.is_some());
        let shared = previous_addition == Some(true) && addition == Some(false);
        if shared && !key.starts_with("use ") && gap.matches('\n').count() < 2 {
            pending.push(Piece::Text(newline));
        }
        if (line_end || shared || !first && gap.is_empty() && addition.is_some()) && !gap.contains('\n') {
            pending.push(Piece::Text(newline));
        }
        pending.push(Piece::Text(gap));
        line_end = items.iter().flatten().any(|v| v.tokens.last().is_some_and(|tok| tok.s.starts_with("//")));
        first = false;
        previous_addition = addition;

        // Visit each container's children once. Comparing complete bodies
        // at every enclosing module would be quadratic in nesting depth.
        let parts = items.map(|item| {
            let item = item?;
            let body = item.body?;
            let start = item.tokens[0].at;
            let count = item.tokens.iter().take_while(|tok| tok.at < body.start).count();
            let header = Item { text: &item.text[..body.start - start], tokens: &item.tokens[..count], gap: "", body: None };
            let footer = &item.text[body.end - start..];
            Some((header, body, footer))
        });
        if let [Some(b), Some(o), Some(t)] = parts {
            let header = [&b.0, &o.0, &t.0];
            let head = choose(header.map(|v| v.text)).or_else(|_| choose(header).map(|v| v.text)).map_err(|_| conflict())?;
            pending.push(Piece::Text(head));
            pending.push(Piece::Body([b.1, o.1, t.1], key.into()));
            pending.push(Piece::Text(choose([b.2, o.2, t.2]).map_err(|_| conflict())?));
        } else if let Ok(Some(text)) = choose(items.map(|i| i.map(|v| v.text))) {
            pending.push(Piece::Text(text));
        } else if let Ok(Some(v)) = choose(items) {
            pending.push(Piece::Text(v.text));
        } else {
            return Err(conflict());
        }
    }
    pending.push(Piece::Text(choose(refs.map(|s| s.tail)).map_err(|_| "item conflict: trailing trivia")?));
    pending[at..].reverse();
    Ok(())
}

fn merge_rust_3way(base: &str, ours: &str, theirs: &str) -> Merge<String> {
    let sources = [base, ours, theirs];
    let tokens = [rust_tokens(base)?, rust_tokens(ours)?, rust_tokens(theirs)?];
    let regions = std::array::from_fn(|i| Region { src: sources[i], tokens: &tokens[i], start: 0, end: sources[i].len() });
    let newline = if ours.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::new();
    let mut pending = vec![Piece::Body(regions, String::new())];
    while let Some(piece) = pending.pop() {
        match piece {
            Piece::Text(text) => out.push_str(text),
            Piece::Body(body, key) => rust_scope(body, &key, newline, &mut out, &mut pending)?,
        }
    }
    // Re-lex the actual concatenation, including untouched nested scopes.
    let tokens = rust_tokens(&out)?;
    let mut check = vec![Region { src: &out, tokens: &tokens, start: 0, end: out.len() }];
    while let Some(region) = check.pop() {
        check.extend(region.parse()?.items.into_iter().filter_map(|(_, item)| item.body));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_preserves_items_gaps_attributes_and_line_endings() {
        let b = "// header\r\n#![allow(dead_code)]\r\n\r\n/// Doc\r\n#[cfg(test)]\r\nfn a() { old(); }\r\nfn b() { old(); } // end\r\n \t\r\nfn keep( )  {  }\r\n";
        let o = b.replace("a() { old", "a() { left");
        let t = b.replace("b() { old", "b() { right");
        assert_eq!(merge_rust_3way(b, &o, &t).unwrap(), o.replace("old", "right"));
        assert_eq!(merge_rust_3way("", "fn f() { x(); }\n", "fn f(){x();}\n").unwrap(), "fn f() { x(); }\n");
        assert_eq!(merge_rust_3way("", "fn a() {}\n", "fn b() {}\n").unwrap(), "fn a() {}\n\nfn b() {}\n");
        let b = "fn unused() {}\nfn keep() {}\n";
        assert_eq!(merge_rust_3way(b, "fn keep() {}\n", &b.replace("keep()", "keep(x: X)")).unwrap(), "fn keep(x: X) {}\n");
    }

    #[test]
    fn nested_scopes_keep_literals_macros_and_distinct_impls_opaque() {
        let b = r####"//! Crate docs
#![forbid(unsafe_code)]
use a::{b, c};
extern crate something;
extern "C" { fn foreign(); }
macro_rules! make { () => {{ 1 }} }
script_mod! { x := Type{ y: 1 } }
app_main!(Example);
#[cfg(test)]
mod tests {
    /* outer } /* inner { */ end */
    pub(crate) struct Thing<T>(T);
    impl<'a, T> Thing<&'a T> {
        const X: usize = { 1 };
        fn old(&self) -> &'static str {
            let _ = (b'}', '\n', '\'', 'λ', '}', b"\"", c"}", br#"{"#, cr##"]"##);
            // } fn fake() {
            r###"fn fake() { } "## }"###
        }
    }
    unsafe impl<T> Trait for Thing<T> {
        type Item = T;
        fn other(&self) {}
    }
}
"####;
        let o = b.replace("fn old", "fn extra() {}\n        fn old").replace("1 };", "2 };");
        let t = b.replace("fn fake() { }", "fn fake() {").replace("other(&self)", "other(&mut self)");
        assert_eq!(merge_rust_3way(b, &o, &t).unwrap(), o.replace("fn fake() { }", "fn fake() {").replace("other(&self)", "other(&mut self)"));
        let b = "trait Run { type Output; fn run(); }\nimpl Run for App { type Output = (); fn run() {} }\n";
        let o = b.replace("type Output", "const N: u8 = 2; type Output");
        let t = b.replace("run()", "run(&self)");
        assert_eq!(merge_rust_3way(b, &o, &t).unwrap(), o.replace("run()", "run(&self)"));
    }

    #[test]
    fn concurrent_methods_and_imports_have_stable_order() {
        let b = "use a;\nimpl App {\n    fn old() {}\n}\n";
        let o = "use a;\nuse shared::{x, y};\nuse b;\nimpl App {\n    fn old() {}\n    fn left() {}\n}\n";
        let t = "use a;\nuse shared::{x,y};\nuse c;\nimpl App {\n    fn old() {}\n    fn right() {}\n}\n";
        assert_eq!(merge_rust_3way(b, o, t).unwrap(), "use a;\nuse shared::{x, y};\nuse b;\nuse c;\nimpl App {\n    fn old() {}\n    fn left() {}\n\n    fn right() {}\n}\n");
        let t = b.replace("use a;", "use replacement;");
        assert_eq!(merge_rust_3way(b, o, &t).unwrap(), o.replace("use a;\n", "").replace("use b;", "use b;\nuse replacement;"));
        let b = "use a::{b, c};\n";
        assert_eq!(merge_rust_3way(b, "use a::{b, c, d};\n", "use a::{b, c, e};\n").unwrap_err(), "item conflict: use a::{b,c}");
    }

    #[test]
    fn rust_rejects_divergent_items_deletions_and_ambiguous_scopes() {
        for (src, key) in [
            ("fn f() { a(); }", "fn f"),
            ("#[repr(C)] struct S { a: u32 }", "struct S"),
            ("enum E { a }", "enum E"),
            ("union U { a: u8 }", "union U"),
            ("impl Foo { fn run() { a(); } }", "impl Foo::run"),
            ("script_mod! { a }", "script_mod!"),
        ] {
            let o = src.replace('a', "left");
            let t = src.replace('a', "right");
            assert_eq!(merge_rust_3way(src, &o, &t).unwrap_err(), format!("item conflict: {key}"));
        }
        let b = "fn f() {}\n";
        let changed = "fn f() { change(); }\n";
        for (base, o, t) in [(b, "", changed), (b, changed, ""), ("", b, changed)] {
            assert_eq!(merge_rust_3way(base, o, t).unwrap_err(), "item conflict: fn f");
        }
        for bad in ["fn f(){", "/* /* */", "fn f() { \" }", "fn f() { br##\"}\"# }", "fn f() { (] }",
            "impl A {} impl A {}", "mod m { fn a() {} fn a() {} }", "fn a() {} fn a() {}"] {
            assert!(merge_rust_3way("", bad, "fn x() {}").is_err(), "{bad}");
        }
    }

    #[test]
    fn header_additions_and_conflicts() {
        let b = "//! header\nfn f() {}\n";
        let o = b.replace("header", "header\n#![allow(unused)]");
        let t = b.replace("header", "header\n#![warn(unused_mut)]");
        assert_eq!(merge_rust_3way(b, &o, &t).unwrap(), o.replace("fn f", "#![warn(unused_mut)]\nfn f"));
        assert_eq!(merge_rust_3way(b, &b.replace("header", "left"), &b.replace("header", "right")).unwrap_err(), "item conflict: preamble");
        assert_eq!(merge_rust_3way("", "//! heading\n", "fn a() {}\n").unwrap(), "//! heading\nfn a() {}\n");
        let b = "/* heading */ fn a() {} fn b() {}\n";
        assert_eq!(merge_rust_3way(b, &b.replace("a()", "a(x: X)"), &b.replace("b()", "b(y: Y)")).unwrap(),
            "/* heading */ fn a(x: X) {} fn b(y: Y) {}\n");
    }

    #[test]
    fn normalized_headers_and_line_comments_keep_their_boundaries() {
        let b = "impl<T> App<T> { fn a() {} fn b() {} }\n";
        let o = "impl <T> App<T> { fn a() { foo(); } // a\n fn b() {} }\n";
        let t = "impl<T> App < T > { fn a() {} fn b() { bar(); } }\n";
        assert_eq!(merge_rust_3way(b, o, t).unwrap(), o.replace("fn b() {}", "fn b() { bar(); }"));
        let b = "static mut N: u8 = 0;\nmod file;\n";
        let o = "static mut N: u8 = 1;\nmod file;\n";
        let t = "static mut N: u8 = 0;\npub mod file;\n";
        assert_eq!(merge_rust_3way(b, o, t).unwrap(), "static mut N: u8 = 1;\npub mod file;\n");
    }

    #[test]
    fn workspace_arrays_and_keys_preserve_comments_and_sections() {
        let b = "# members\nworkspace.members = [\n    \"a\", # first\n    # keep\n    'b',\n]\n\n[workspace.dependencies]\na = { path = \"a\", features = [\"# ]\"] }\n";
        let o = b.replace("    'b',", "    'b',\n    \"c\",") + "c = { path = \"c\" }\n\n[profile.dev]\ndebug = true\n";
        let t = b.replace("    \"a\", # first\n", "").replace("    'b',", "    'b',\n    \"d\",") + "d = '1'\n\n[profile.release]\nlto = true\n";
        let expected = "# members\nworkspace.members = [\n    # keep\n    'b',\n    \"c\",\n    \"d\",\n]\n\n[workspace.dependencies]\na = { path = \"a\", features = [\"# ]\"] }\nc = { path = \"c\" }\nd = '1'\n\n[profile.dev]\ndebug = true\n\n[profile.release]\nlto = true\n";
        assert_eq!(merge_toml_3way(b, &o, &t).unwrap(), expected);
        let b = "[profiles.core]\ncrates = [\n  \"x\"\n] # end\n";
        let add = |k: &str| b.replace("\"x\"", &format!("\"x\",\n  \"{k}\""));
        assert_eq!(merge_toml_3way(b, &add("y"), &add("z")).unwrap(), add("y").replace("\"y\"", "\"y\",\n  \"z\""));
    }

    #[test]
    fn toml_tables_multiline_values_and_invalid_edits() {
        let b = "[[bin]]\nname = 'a'\n[[bin]]\nname = 'b'\n[dependencies]\n";
        let o = format!("{b}one = {{\n path = 'one', # }}\n}}\n");
        let t = format!("{b}two = \"\"\"\n[a]\n# \"\"\"\n");
        assert_eq!(merge_toml_3way(b, &o, &t).unwrap(), o.clone() + &t[b.len()..]);
        let a = format!("{b}foo = '1'\n");
        let c = format!("{b}\"foo\" = '2'\n");
        for (base, left, right) in [(b, a.as_str(), &c), (a.as_str(), b, &c)] {
            assert!(merge_toml_3way(base, left, right).unwrap_err().contains("key conflict: [dependencies] foo"));
        }
        assert!(merge_toml_3way("", "a = [", "b = 2").is_err());
        assert!(merge_toml_3way("", "a = 1\n", "[a]\nb = 2\n").is_err());
    }

    #[test]
    fn json_objects_string_sets_and_atomic_registry_records() {
        let b = r#"{"a":1,"b":2,"tags":["x","y"]}"#;
        let o = r#"{"a":3,"b":2,"tags":["y","z"],"flag":true}"#;
        let t = r#"{"a":1,"tags":["x","y","w"]}"#;
        let merged = merge_json_3way(Some(b), o, t).unwrap();
        assert_eq!(merged, "{\n  \"a\": 3,\n  \"tags\": [\n    \"y\",\n    \"z\",\n    \"w\"\n  ],\n  \"flag\": true\n}");
        for key in ["name", "id"] {
            let b = format!("[{{\"{key}\":\"a\",\"x\":1}},{{\"{key}\":\"b\",\"x\":2}}]\n");
            let o = b.replace('1', "3");
            let t = b.replace('2', "4");
            let merged = merge_json_3way(Some(&b), &o, &t).unwrap();
            assert!(merged.ends_with("]\n"));
            let apps = makepad_strict_json::parse(merged.as_bytes()).unwrap();
            let apps = apps.as_arr().unwrap();
            assert_eq!(apps[0].get("x"), Some(&Value::Int(3)));
            assert_eq!(apps[1].get("x"), Some(&Value::Int(4)));
            assert!(merge_json_3way(Some(&b), &o, &b.replace('1', "5")).unwrap_err().contains("[a]"));
            assert!(merge_json_3way(Some(&b), &o, "[]").is_err());
        }
        for invalid in [r#"[{"id":"a"},{"id":"a"}]"#, r#"{"x":1,"x":2}"#, "[", "[1,2]", r#"["a","a"]"#] {
            assert!(merge_json_3way(Some("[]"), invalid, "[]").is_err(), "{invalid}");
        }
    }
}
