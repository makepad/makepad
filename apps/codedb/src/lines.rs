//! Source-like text as rows of tinted runs: line numbers, a small lexer for
//! comments, strings, numbers and keywords, and names that jump to items.

use crate::{
    model::Tree,
    row::{Click, Face, RowData, Run, Tone},
};
use makepad_strict_json::Value;
use std::collections::HashMap;

const KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self",
    "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while",
];

/// Names that name exactly one item; `preferred` paths win a shared name.
#[derive(Default)]
pub struct Links(HashMap<String, Option<usize>>);

impl Links {
    pub fn new<'a>(tree: &Tree, preferred: impl Iterator<Item = &'a str>) -> Self {
        let mut map: HashMap<String, Option<usize>> = HashMap::new();
        for (i, item) in tree.items.iter().enumerate() {
            map.entry(item.name().to_string()).and_modify(|e| *e = None).or_insert(Some(i));
        }
        for path in preferred {
            if let Some(&i) = tree.by_path.get(path) {
                map.insert(tree.items[i].name().to_string(), Some(i));
            }
        }
        Self(map)
    }

    fn get(&self, name: &str) -> Option<usize> {
        self.0.get(name).copied().flatten()
    }
}

fn push(runs: &mut Vec<Run>, text: &str, tone: Tone, click: Click) {
    match runs.last_mut() {
        Some(last) if last.tone == tone && last.click == click && last.face == Face::Mono => last.text.push_str(text),
        _ => runs.push(Run::new(text, Face::Mono, tone).on(click)),
    }
}

/// One line of Rust as runs.
pub fn tint(line: &str, links: &Links) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut rest = line;
    while let Some(first) = rest.chars().next() {
        let (len, tone, click) = if rest.starts_with("//") {
            (rest.len(), Tone::Dim, Click::None)
        } else if first == '"' {
            let mut escaped = false;
            let end = rest.char_indices().skip(1).find(|&(_, c)| {
                let end = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                end
            });
            (end.map_or(rest.len(), |e| e.0 + 1), Tone::Ok, Click::None)
        } else if first == '_' || first.is_alphanumeric() {
            let len = rest.find(|c: char| c != '_' && !c.is_alphanumeric()).unwrap_or(rest.len());
            let word = &rest[..len];
            if first.is_ascii_digit() {
                (len, Tone::Warning, Click::None)
            } else if KEYWORDS.contains(&word) {
                (len, Tone::Tertiary, Click::None)
            } else if let Some(item) = links.get(word) {
                (len, Tone::Accent, Click::Select(item))
            } else if first.is_uppercase() {
                (len, Tone::Info, Click::None)
            } else {
                (len, Tone::Text, Click::None)
            }
        } else {
            (first.len_utf8(), Tone::Text, Click::None)
        };
        push(&mut runs, &rest[..len], tone, click);
        rest = &rest[len..];
    }
    runs
}

/// `text` as numbered rows starting at line `first` (0: unnumbered), long
/// lines folded at `columns`.
pub fn code_rows(text: &str, first: usize, columns: usize, links: &Links) -> Vec<RowData> {
    let mut rows = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.replace('\t', "    ");
        let mut rest = line.as_str();
        let mut number = if first == 0 { String::new() } else { format!("{:>5}  ", first + n) };
        loop {
            let cut = rest.char_indices().nth(columns).map_or(rest.len(), |c| c.0);
            let mut runs = tint(&rest[..cut], links);
            if first != 0 {
                runs.insert(0, Run::new(number.clone(), Face::Mono, Tone::Dim));
                number = " ".repeat(number.len());
            }
            rows.push(RowData { runs, ..Default::default() });
            rest = &rest[cut..];
            if rest.is_empty() {
                break;
            }
        }
    }
    rows
}

/// A whole file as numbered rows with lines `focus..=focus_end` selected, and
/// the row the selection starts at.
pub fn file_rows(text: &str, focus: usize, focus_end: usize, columns: usize, links: &Links) -> (Vec<RowData>, usize) {
    let mut rows = Vec::new();
    let mut at = 0;
    for (n, line) in text.split_terminator('\n').enumerate() {
        let selected = (focus..=focus_end).contains(&(n + 1));
        if focus == n + 1 {
            at = rows.len();
        }
        // An empty line keeps its row and number.
        let line = if line.is_empty() { " " } else { line };
        rows.extend(code_rows(line, n + 1, columns, links).into_iter().map(|mut row| {
            row.selected = selected;
            row
        }));
    }
    (rows, at)
}

/// A JSON value indented, one member per line.
pub fn pretty(value: &Value, indent: usize, out: &mut String) {
    let pad = |out: &mut String, n: usize| out.push_str(&"  ".repeat(n));
    let (open, close, members): (char, char, Vec<(Option<&str>, &Value)>) = match value {
        Value::Arr(a) => ('[', ']', a.iter().map(|v| (None, v)).collect()),
        Value::Obj(o) => ('{', '}', o.iter().map(|(k, v)| (Some(k.as_str()), v)).collect()),
        other => return other.write_into(out),
    };
    out.push(open);
    for (i, (key, member)) in members.iter().enumerate() {
        out.push_str(if i == 0 { "\n" } else { ",\n" });
        pad(out, indent + 1);
        if let Some(key) = key {
            Value::Str(key.to_string()).write_into(out);
            out.push_str(": ");
        }
        pretty(member, indent + 1, out);
    }
    if !members.is_empty() {
        out.push('\n');
        pad(out, indent);
    }
    out.push(close);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_tints_and_links_without_losing_a_character() {
        let tree = Tree::parse(crate::model::fixture::TREE).unwrap();
        let links = Links::new(&tree, std::iter::empty());
        let line = "pub fn f(s: &TrashStore) -> u32 { s.restore(\"a\\\"b\") } // done";
        let runs = tint(line, &links);
        assert_eq!(runs.iter().map(|r| r.text.as_str()).collect::<String>(), line);
        assert!(runs.iter().any(|r| r.text == "TrashStore" && r.click == Click::Select(2)));
        assert!(runs.iter().any(|r| r.text == "\"a\\\"b\"" && r.tone == Tone::Ok));
        assert!(runs.last().is_some_and(|r| r.text == "// done" && r.tone == Tone::Dim));
        assert_eq!(code_rows("abcdef\nx", 7, 4, &links).len(), 3);
        let (rows, at) = file_rows("a\n\nfn f() {}\nz\n", 3, 3, 80, &links);
        assert_eq!((rows.len(), at, rows.iter().filter(|r| r.selected).count()), (4, 2, 1));
    }
}
