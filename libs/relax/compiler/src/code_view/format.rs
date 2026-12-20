use super::{index::{span, Item}, quote, Query};
use crate::program::{DefId, Program};

/// A byte is a conservative token charge for any byte-level BPE. Charge the
/// actual serialization, including escaping, commas and the closing bracket.
/// Rows are atomic. On overflow retract whole rows for the omission count.
pub(super) struct Output {
    json: bool,
    budget: usize,
    buf: String,
    marks: Vec<usize>,
    omitted: usize,
}

impl Output {
    pub fn new(q: &Query<'_>) -> Self {
        Self { json: q.json, budget: q.budget, buf: if q.json { "[".into() } else { String::new() },
            marks: Vec::new(), omitted: 0 }
    }

    pub fn full(&self) -> bool { self.omitted != 0 }

    pub fn skip(&mut self, n: usize) { self.omitted += n; }

    fn push(&mut self, row: String) {
        let start = self.buf.len();
        if self.full() || row.len().saturating_add(start + 1 + usize::from(self.json && start > 1)) > self.budget {
            self.skip(1);
            return;
        }
        self.marks.push(start);
        if self.json && start > 1 { self.buf.push(','); }
        self.buf.push_str(&row);
        if !self.json { self.buf.push('\n'); }
    }

    pub fn row(&mut self, kind: &str, path: &str, detail: &str, depth: usize) {
        let row = if self.json {
            format!("{{\"kind\":{},\"path\":{},\"detail\":{},\"depth\":{depth}}}", quote(kind), quote(path), quote(detail))
        } else {
            format!("{}{}", "  ".repeat(depth), [kind, path, detail].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" "))
        };
        self.push(row);
    }

    pub fn site(&mut self, kind: &str, path: &str, detail: &str, loc: &str) {
        if self.json {
            self.push(format!("{{\"kind\":{},\"path\":{},\"detail\":{},\"location\":{}}}",
                quote(kind), quote(path), quote(detail), quote(loc)));
        } else {
            self.row(kind, path, format!("{detail} {loc}").trim(), 0);
        }
    }

    pub fn invariant(&mut self, id: &str, path: &str, note: &str) {
        if self.json {
            self.push(format!("{{\"kind\":\"invariant\",\"id\":{},\"governs\":{},\"text\":{}}}",
                quote(id), quote(path), quote(note)));
        } else { self.row(&format!("@invariant({id})"), path, note, 0); }
    }

    pub fn related(&mut self, kind: &str, it: &Item) {
        if self.json {
            self.push(format!("{{\"kind\":{},\"path\":{},\"key\":\"{:032x}\",\"signature\":{}}}",
                quote(kind), quote(&it.path), it.key, quote(&it.sig)));
        } else { self.row(kind, &it.path, if kind == "test" { "" } else { &it.sig }, 0); }
    }

    pub fn outline(&mut self, it: &Item, depth: usize, folded: usize) {
        let badges = it.badges.join(", ");
        let row = if self.json {
            format!("{{\"path\":{},\"key\":\"{:032x}\",\"signature\":{},\"doc\":{},\"badges\":[{}],\"depth\":{depth},\"items\":{},\"folded\":{folded}}}",
                quote(&it.path), it.key, quote(&it.sig), quote(&it.doc), it.badges.iter().map(|s|quote(s)).collect::<Vec<_>>().join(","), it.children.len())
        } else {
            let mut s = format!("{}{}", "  ".repeat(depth), it.sig);
            if !badges.is_empty() { s.push_str(&format!(" [{badges}]")); }
            if folded != 0 { s.push_str(&format!(" {{+{folded} items}}")); }
            else if !it.children.is_empty() { s.push_str(&format!(" ({} items)", it.children.len())); }
            if !it.doc.is_empty() { s.push_str(" // "); s.push_str(&it.doc); }
            s
        };
        self.push(row);
    }

    /// Emit an item within `limit` bytes of serialized output. A body that does
    /// not fit is cut at a line boundary and marked, never counted as an
    /// omission, so the rows that follow are still delivered.
    pub fn item(&mut self, p: &Program, d: DefId, it: &Item, src: &str, limit: usize) {
        let row = self.item_row(p, d, it, src);
        let limit = limit.min(self.budget);
        if row.len() + self.buf.len() + 1 <= limit { self.push(row); return; }
        let mark = |n: usize| format!("// ... [truncated {n} bytes; use code file/item]");
        let empty = self.item_row(p, d, it, &mark(src.len())).len();
        let mut used = empty + self.buf.len() + 2;
        let mut kept = 0;
        for line in src.split_inclusive('\n') {
            let cost = if self.json { quote(line).len() - 2 } else { line.len() };
            if used + cost > limit { break; }
            used += cost;
            kept += line.len();
        }
        if used <= limit {
            let cut = format!("{}{}", &src[..kept], mark(src.len() - kept));
            let row = self.item_row(p, d, it, &cut);
            self.push(row);
        } else {
            self.row("signature", &it.path, &format!("{} {}", it.sig, mark(src.len())), 0);
        }
    }

    pub fn item_len(&self, p: &Program, d: DefId, it: &Item, src: &str) -> usize {
        self.item_row(p, d, it, src).len()
    }

    fn item_row(&self, p: &Program, d: DefId, it: &Item, src: &str) -> String {
        let loc = location(p, d, 0);
        if self.json {
            let badges = if it.badges.is_empty() { String::new() } else {
                format!(",\"badges\":[{}]", it.badges.iter().map(|s| quote(s)).collect::<Vec<_>>().join(","))
            };
            format!("{{\"path\":{},\"key\":\"{:032x}\",\"location\":{},\"signature\":{}{badges},\"source\":{}}}",
                quote(&it.path), it.key, quote(&loc), quote(&it.sig), quote(src))
        } else {
            format!("{} {loc} key={:032x}\n{src}", it.path, it.key)
        }
    }

    /// An empty section of the same format, held back to `budget` bytes.
    pub fn section(&self, budget: usize) -> Self {
        Self { json: self.json, budget, buf: if self.json { "[".into() } else { String::new() },
            marks: Vec::new(), omitted: 0 }
    }

    pub fn len(&self) -> usize { self.buf.len() }

    pub fn append(&mut self, other: Self) {
        for (i, &lo) in other.marks.iter().enumerate() {
            let row = &other.buf[lo..other.marks.get(i + 1).copied().unwrap_or(other.buf.len())];
            let row = if self.json { row.strip_prefix(',').unwrap_or(row) } else { row.strip_suffix('\n').unwrap_or(row) };
            self.push(row.to_owned());
        }
        self.omitted += other.omitted;
    }

    /// One object with caller-serialized fields, or its text form.
    pub fn record(&mut self, fields: &[(&str, &str)], numbers: &[(&str, usize)], text: String) {
        let row = if self.json {
            let mut parts: Vec<_> = fields.iter().map(|(k, v)| format!("{}:{}", quote(k), quote(v))).collect();
            parts.extend(numbers.iter().map(|(k, v)| format!("{}:{v}", quote(k))));
            format!("{{{}}}", parts.join(","))
        } else { text };
        self.push(row);
    }

    pub fn finish(mut self) -> String {
        while self.full() {
            let n = self.omitted;
            let marker = if self.json {
                format!("{}{{\"omitted\":{n}}}", if self.buf.len() > 1 { "," } else { "" })
            } else { format!("{{+{n} items}}\n") };
            if self.buf.len() + marker.len() + usize::from(self.json) <= self.budget {
                self.buf.push_str(&marker);
                break;
            }
            let Some(offset) = self.marks.pop() else { break };
            self.buf.truncate(offset);
            self.skip(1);
        }
        if self.json { self.buf.push(']'); }
        self.buf
    }
}

pub(super) fn location(p: &Program, d: DefId, at: u32) -> String {
    let (file, lo, _) = span(p, d);
    let loc = p.source_location(file, lo.saturating_add(at));
    let (line, col) = loc.source.line_col(loc.span.lo);
    let path = loc.source.path();
    let workspace = crate::dirs::workspace_dir();
    let path = std::path::Path::new(path);
    let path = path.strip_prefix(workspace).unwrap_or(path);
    format!("{}:{line}:{col}", path.display())
}
