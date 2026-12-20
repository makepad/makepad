//! The parsed answers of `makepad code … --json`: the item tree, relation
//! rows and item cards. Pure data, no UI.

use makepad_strict_json::{self as json, Value};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ItemKind {
    Crate,
    Module,
    Struct,
    Enum,
    Union,
    Trait,
    Impl,
    Fn,
    Const,
    Static,
    Type,
    Macro,
    /// A field, a variant or anything without a leading keyword.
    #[default]
    Member,
}

impl ItemKind {
    /// The kind a declaration's signature names.
    pub fn of(signature: &str) -> Self {
        let mut words = signature.split_whitespace();
        while let Some(word) = words.next() {
            return match word {
                "pub" | "async" | "unsafe" | "extern" | "default" | "auto" => continue,
                w if w.starts_with("pub(") || w.starts_with('"') || w == "(" || w == ")" => continue,
                "crate" | "super" | "in" | "self" if signature.starts_with("pub ") => continue,
                "crate" => Self::Crate,
                "mod" => Self::Module,
                "struct" => Self::Struct,
                "enum" => Self::Enum,
                "union" => Self::Union,
                "trait" => Self::Trait,
                w if w == "impl" || w.starts_with("impl<") => Self::Impl,
                "fn" => Self::Fn,
                "const" if words.clone().next() == Some("fn") => Self::Fn,
                "const" => Self::Const,
                "static" => Self::Static,
                "type" => Self::Type,
                "macro_rules!" | "macro" => Self::Macro,
                _ => Self::Member,
            };
        }
        Self::Member
    }

    /// Two letters for the tree's kind chip.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Crate => "Cr",
            Self::Module => "M",
            Self::Struct => "S",
            Self::Enum => "E",
            Self::Union => "U",
            Self::Trait => "Tr",
            Self::Impl => "Im",
            Self::Fn => "fn",
            Self::Const => "C",
            Self::Static => "St",
            Self::Type => "Ty",
            Self::Macro => "m!",
            Self::Member => "·",
        }
    }

    pub fn is_scope(self) -> bool {
        matches!(self, Self::Crate | Self::Module)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Item {
    pub path: String,
    pub key: String,
    pub signature: String,
    pub doc: String,
    pub kind: ItemKind,
    /// Attributes the index reports (`no_std`, `repr(C)`, `test`, …).
    pub attrs: Vec<String>,
    pub depth: usize,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
}

impl Item {
    /// The last path segment (an impl keeps its header).
    pub fn name(&self) -> &str {
        if self.kind == ItemKind::Impl {
            return &self.signature;
        }
        short(&self.path)
    }
}

pub fn short(path: &str) -> &str {
    // `<T as a::Trait>::name` keeps its qualification.
    if path.starts_with('<') {
        return path;
    }
    path.rsplit("::").next().unwrap_or(path)
}

/// Hazards the audit queries attach to an item, as tree badges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hazards {
    pub unsafety: bool,
    pub lock: bool,
    pub hot: bool,
}

#[derive(Debug, Default)]
pub struct Tree {
    pub items: Vec<Item>,
    pub roots: Vec<usize>,
    pub by_key: HashMap<String, usize>,
    pub by_path: HashMap<String, usize>,
    pub hazards: HashMap<usize, Hazards>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VisibleRow {
    pub item: usize,
    pub depth: usize,
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn number(v: &Value, key: &str) -> usize {
    v.get(key).and_then(Value::as_u64).unwrap_or(0) as usize
}

/// The rows of a JSON answer, and how many the byte budget left out.
pub fn answer(source: &str) -> Result<(Vec<Value>, usize), String> {
    let Value::Arr(mut rows) = json::parse(source.as_bytes()).map_err(|e| format!("bad answer: {e}"))? else {
        return Err("bad answer: not a list".into());
    };
    let omitted = rows.last().and_then(|r| r.get("omitted")).and_then(Value::as_u64);
    if omitted.is_some() {
        rows.pop();
    }
    Ok((rows, omitted.unwrap_or(0) as usize))
}

impl Tree {
    /// `tree` rows come depth-first with their depth.
    pub fn parse(source: &str) -> Result<Self, String> {
        let (rows, _) = answer(source)?;
        let mut tree = Tree::default();
        let mut stack: Vec<usize> = Vec::new();
        for row in &rows {
            let depth = number(row, "depth");
            stack.truncate(depth);
            let index = tree.items.len();
            let kind = ItemKind::of(&text(row, "signature"));
            // Derived impls spell their paths through the macro's own aliases.
            let signature = match kind {
                ItemKind::Impl => text(row, "signature").replace(" :: ", "::").replace(":: __relax_crate_", "").replace("__relax_crate_", ""),
                _ => text(row, "signature"),
            };
            let item = Item {
                path: text(row, "path"),
                key: text(row, "key"),
                kind,
                signature,
                doc: text(row, "doc"),
                attrs: row
                    .get("badges")
                    .and_then(Value::as_arr)
                    .map_or_else(Vec::new, |a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()),
                depth,
                parent: stack.last().copied(),
                children: Vec::new(),
            };
            match item.parent {
                Some(parent) => tree.items[parent].children.push(index),
                None => tree.roots.push(index),
            }
            tree.by_key.entry(item.key.clone()).or_insert(index);
            tree.by_path.entry(item.path.clone()).or_insert(index);
            tree.items.push(item);
            stack.push(index);
        }
        Ok(tree)
    }

    /// Record the audit answers: each row's chain starts at the item in scope.
    pub fn mark_hazards(&mut self, source: &str, mark: impl Fn(&mut Hazards)) {
        let Ok((rows, _)) = answer(source) else { return };
        for row in &rows {
            if text(row, "kind") == "incomplete" {
                continue;
            }
            // The last hop is the item that holds the site.
            let path = text(row, "path");
            let holder = path.rsplit(" -> ").next().unwrap_or("");
            if let Some(&i) = self.by_path.get(holder) {
                mark(self.hazards.entry(i).or_default());
            }
        }
    }

    pub fn crates(&self) -> usize {
        self.roots.len()
    }

    /// The badges of a row, in the order they are drawn.
    pub fn badges(&self, index: usize) -> Vec<&'static str> {
        let item = &self.items[index];
        let mut out = Vec::new();
        let has = |name: &str| item.attrs.iter().any(|a| a == name);
        let hazards = self.hazards.get(&index).copied().unwrap_or_default();
        if has("forbid(unsafe_code)") {
            out.push("no_unsafe");
        }
        if hazards.unsafety {
            out.push("unsafe");
        }
        if has("no_std") {
            out.push("no_std");
        }
        if hazards.hot {
            out.push("hot");
        }
        if hazards.lock {
            out.push("lock");
        }
        if item.attrs.iter().any(|a| a.starts_with("derive(") && a.contains("Script") || a == "live") {
            out.push("splash");
        }
        if has("test") {
            out.push("test");
        }
        out
    }

    /// The effect contracts and audited exceptions declared on a row.
    pub fn effects(&self, index: usize) -> Vec<&str> {
        self.items[index]
            .attrs
            .iter()
            .map(String::as_str)
            // An exception's reason belongs to the effects query, not a chip.
            .map(|a| if a.starts_with("allow_effect(") { "allow_effect" } else { a })
            .filter(|a| {
                matches!(
                    *a,
                    "no_alloc" | "no_alloc_only" | "no_lock" | "no_io" | "no_net" | "no_panic" | "bounded_loop"
                        | "pure" | "rt_audio" | "irq_context" | "ui_thread" | "allow_effect"
                ) || a.starts_with("lock_rank(")
            })
            .collect()
    }

    pub fn visible(&self, expanded: &HashSet<usize>) -> Vec<VisibleRow> {
        let mut out = Vec::new();
        let mut stack: Vec<_> = self.roots.iter().rev().map(|&i| (i, 0)).collect();
        while let Some((item, depth)) = stack.pop() {
            out.push(VisibleRow { item, depth });
            if expanded.contains(&item) {
                stack.extend(self.items[item].children.iter().rev().map(|&c| (c, depth + 1)));
            }
        }
        out
    }

    /// Open every ancestor of `index`, so it shows in the tree.
    pub fn reveal(&self, index: usize, expanded: &mut HashSet<usize>) {
        let mut at = self.items[index].parent;
        while let Some(i) = at {
            expanded.insert(i);
            at = self.items[i].parent;
        }
    }

    /// Fuzzy symbol search, best first. A name match beats a path match,
    /// and a contiguous match beats a scattered one.
    pub fn search(&self, query: &str) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        // `#no_alloc` lists the items carrying an effect; `#` all of them.
        if let Some(effect) = query.strip_prefix('#') {
            return (0..self.items.len()).filter(|&i| self.effects(i).iter().any(|e| e.starts_with(effect))).collect();
        }
        let mut hits: Vec<(u32, usize, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let name = item.name().to_lowercase();
                let path = item.path.to_lowercase();
                let score = if name == query {
                    0
                } else if name.starts_with(&query) {
                    1
                } else if name.contains(&query) {
                    2
                } else if path.contains(&query) {
                    3
                } else if subsequence(&name, &query) {
                    4
                } else if subsequence(&path, &query) {
                    5
                } else {
                    return None;
                };
                Some((score, item.path.len(), i))
            })
            .collect();
        hits.sort_unstable();
        hits.into_iter().map(|h| h.2).collect()
    }

    /// A symbol by item key, full path or unique `::` suffix.
    pub fn find(&self, symbol: &str) -> Result<usize, String> {
        if let Some(&i) = self.by_key.get(symbol).or_else(|| self.by_path.get(symbol)) {
            return Ok(i);
        }
        let suffix = format!("::{symbol}");
        let mut matches = self.items.iter().enumerate().filter(|(_, it)| it.path.ends_with(&suffix));
        match (matches.next(), matches.next()) {
            (Some((i, _)), None) => Ok(i),
            (Some((_, a)), Some((_, b))) => Err(format!("`{symbol}` is ambiguous: {}, {}", a.path, b.path)),
            _ => Err(format!("no item `{symbol}`")),
        }
    }
}

fn subsequence(haystack: &str, needle: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|n| chars.any(|h| h == n))
}

/// One row of a relation or audit answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub kind: String,
    /// The item the row is about; audits give the call chain to it.
    pub path: String,
    pub detail: String,
    pub location: String,
    pub depth: usize,
}

impl Row {
    /// The item at the end of the row's chain.
    pub fn target(&self) -> &str {
        self.path.rsplit(" -> ").next().unwrap_or(&self.path)
    }
}

pub fn rows(source: &str) -> Result<Vec<Row>, String> {
    let (values, omitted) = answer(source)?;
    let mut out: Vec<Row> = values
        .iter()
        .map(|v| {
            let mut detail = text(v, "detail");
            if detail.is_empty() {
                detail = text(v, "text");
            }
            let mut path = text(v, "path");
            if path.is_empty() {
                path = text(v, "governs");
            }
            Row { kind: text(v, "kind"), path, detail, location: text(v, "location"), depth: number(v, "depth") }
        })
        .collect();
    if omitted > 0 {
        out.push(Row { kind: "omitted".into(), detail: format!("{omitted} more rows"), ..Default::default() });
    }
    Ok(out)
}

/// The item card (`item`): where it is and what it says.
#[derive(Clone, Debug, Default)]
pub struct Card {
    pub path: String,
    pub key: String,
    pub location: String,
    pub signature: String,
    pub source: String,
}

impl Card {
    pub fn parse(answer_json: &str) -> Result<Self, String> {
        let (rows, _) = answer(answer_json)?;
        let row = rows.iter().find(|r| r.get("source").is_some()).ok_or("the item did not fit the budget")?;
        Ok(Self {
            path: text(row, "path"),
            key: text(row, "key"),
            location: text(row, "location"),
            signature: text(row, "signature"),
            source: text(row, "source"),
        })
    }

    /// The first line number of the source.
    pub fn line(&self) -> usize {
        split_location(&self.location).map_or(1, |l| l.1)
    }

    pub fn visibility(&self) -> &'static str {
        if self.signature.starts_with("pub(") {
            "restricted"
        } else if self.signature.starts_with("pub ") {
            "public"
        } else {
            "private"
        }
    }
}

/// A whole source file (`file`), and the lines of the item asked about.
#[derive(Clone, Debug, Default)]
pub struct FileText {
    pub text: String,
    /// First and last line of the item, or zero when it is the whole file.
    pub focus: usize,
    pub focus_end: usize,
}

impl FileText {
    pub fn parse(answer_json: &str) -> Result<Self, String> {
        let (rows, omitted) = answer(answer_json)?;
        let head = rows.iter().find(|r| text(r, "kind") == "file").ok_or("the file did not fit the budget")?;
        let mut out = Self { text: String::new(), focus: number(head, "focus"), focus_end: number(head, "focus_end") };
        for row in rows.iter().filter(|r| text(r, "kind") == "line") {
            out.text.push_str(&text(row, "text"));
            out.text.push('\n');
        }
        if omitted > 0 {
            out.text.push_str(&format!("// {omitted} more lines\n"));
        }
        Ok(out)
    }
}

/// `file:line:col`, the file possibly holding colons of its own.
pub fn split_location(location: &str) -> Option<(&str, usize, usize)> {
    let mut parts = location.rsplitn(3, ':');
    let col = parts.next()?.parse().ok()?;
    let line = parts.next()?.parse().ok()?;
    Some((parts.next()?, line, col))
}

/// An `outline`/`tree` answer as folded source-like lines.
pub fn outline_lines(source: &str) -> Result<String, String> {
    let (values, omitted) = answer(source)?;
    let mut out = String::new();
    for v in &values {
        out.push_str(&"    ".repeat(number(v, "depth")));
        out.push_str(&text(v, "signature"));
        let folded = number(v, "folded");
        if folded > 0 {
            out.push_str(&format!(" {{+{folded}}}"));
        }
        let doc = text(v, "doc");
        if !doc.is_empty() {
            out.push_str(" // ");
            out.push_str(&doc);
        }
        out.push('\n');
    }
    if omitted > 0 {
        out.push_str(&format!("// {{+{omitted} items}}\n"));
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod fixture {
    pub const TREE: &str = r#"[
{"path":"trash","key":"00000000000000000000000000000001","signature":"crate trash","doc":"Trash operations.","badges":["forbid(unsafe_code)"],"depth":0,"items":2,"folded":0},
{"path":"trash::model","key":"00000000000000000000000000000002","signature":"mod model","doc":"","badges":[],"depth":1,"items":2,"folded":0},
{"path":"trash::model::TrashStore","key":"00000000000000000000000000000003","signature":"pub struct TrashStore","doc":"A store.","badges":["repr(C)"],"depth":2,"items":1,"folded":0},
{"path":"trash::model::TrashStore::root","key":"00000000000000000000000000000004","signature":"root: PathBuf","doc":"","badges":[],"depth":3,"items":0,"folded":0},
{"path":"trash::model::TrashStore::restore","key":"00000000000000000000000000000005","signature":"pub fn restore ( & self ) -> bool","doc":"","badges":[],"depth":2,"items":0,"folded":0},
{"path":"trash::tests","key":"00000000000000000000000000000006","signature":"mod tests","doc":"","badges":["test"],"depth":1,"items":0,"folded":0}
]"#;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_answer_nests_expands_and_searches() {
        let mut tree = Tree::parse(fixture::TREE).unwrap();
        assert_eq!((tree.items.len(), tree.crates()), (6, 1));
        assert_eq!(tree.items[2].kind, ItemKind::Struct);
        assert_eq!(tree.items[3].kind, ItemKind::Member);
        assert_eq!(tree.items[4].parent, Some(1));

        let mut expanded = HashSet::new();
        assert_eq!(tree.visible(&expanded).len(), 1);
        tree.reveal(3, &mut expanded);
        let shown: Vec<usize> = tree.visible(&expanded).iter().map(|r| r.item).collect();
        assert_eq!(shown, [0, 1, 2, 3, 4, 5]);

        assert_eq!(tree.search("restore")[0], 4);
        assert_eq!(tree.search("trst")[0], 2, "a scattered match still finds the store");
        assert!(tree.search("zzz").is_empty());
        assert_eq!(tree.find("TrashStore::restore"), Ok(4));
        assert_eq!(tree.find("00000000000000000000000000000003"), Ok(2));
        assert!(tree.find("nothing").is_err());

        tree.mark_hazards(
            r#"[{"kind":"lock","path":"trash::model::TrashStore::restore","detail":"m","location":"a.rs:1:1"}]"#,
            |h| h.lock = true,
        );
        assert_eq!(tree.badges(4), ["lock"]);
        assert_eq!(tree.badges(0), ["no_unsafe"]);
    }

    #[test]
    fn signatures_locations_and_budget_marks_parse() {
        let file = FileText::parse(r#"[{"kind":"file","path":"a.rs","lines":2,"focus":2,"focus_end":2},{"kind":"line","text":"a","line":1},{"kind":"line","text":"","line":2}]"#).unwrap();
        assert_eq!((file.text.as_str(), file.focus, file.focus_end), ("a\n\n", 2, 2));
        let badged = Tree::parse(r#"[{"path":"a","key":"1","signature":"fn a()","badges":["test","no_alloc","allow_effect(alloc,reason=\"x\")","lock_rank(3)"],"depth":0}]"#).unwrap();
        assert_eq!(badged.effects(0), ["no_alloc", "allow_effect", "lock_rank(3)"]);
        assert_eq!((badged.search("#no_al"), badged.search("#pure")), (vec![0], vec![]));
        for (signature, kind) in [
            ("pub(crate) const fn a ()", ItemKind::Fn),
            ("const A: u32", ItemKind::Const),
            ("unsafe impl Send for A", ItemKind::Impl),
            ("impl<T> B for A<T>", ItemKind::Impl),
            ("pub ( crate ) struct A", ItemKind::Struct),
            ("crate a", ItemKind::Crate),
        ] {
            assert_eq!(ItemKind::of(signature), kind, "{signature}");
        }
        assert_eq!(split_location("src/a.rs:12:3"), Some(("src/a.rs", 12, 3)));
        let rows = rows(r#"[{"kind":"static","path":"a::b","detail":"","depth":1},{"omitted":4}]"#).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].kind, "omitted");
        let card = Card::parse(r#"[{"path":"a::b","key":"k","location":"src/a.rs:7:1","signature":"pub fn b()","source":"pub fn b() {}"}]"#).unwrap();
        assert_eq!((card.line(), card.visibility()), (7, "public"));
    }
}
