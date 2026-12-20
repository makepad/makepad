//! Stateful worker filters. Only an incomplete line, the preceding item for
//! uniq, or the requested tail survives a page boundary.

use crate::{formats, MshValue as Value, PathRef, Row, RowId, RunId, Stage, TableBatch};
use makepad_regex::{ParseOptions, Regex};
use std::collections::VecDeque;
use std::sync::Arc;

pub(crate) struct TextFilter {
    run: RunId,
    input: Input,
    filter: Filter,
}

enum Input {
    Unknown,
    Bytes(Vec<u8>),
    Rows(Vec<String>),
}

enum Filter {
    Grep(Search),
    Count(Counts),
    Uniq { line: Option<Vec<u8>>, row: Option<Vec<Value>> },
    Tail { count: usize, lines: VecDeque<Vec<u8>>, rows: VecDeque<Row> },
}

impl TextFilter {
    pub(crate) fn new(stage: &Stage, pattern: Option<&str>, run: RunId) -> Result<Self, String> {
        let filter = match stage.spec.name {
            "rg" | "grep" => {
                let regex = Regex::new_with_options(pattern.ok_or("missing pattern")?, ParseOptions {
                    ignore_case: stage.flag("-i"),
                    ..ParseOptions::default()
                }).map_err(|e| e.to_string())?;
                Filter::Grep(Search { regex: Box::new(regex), matches: 0, offset: 0, line: 0 })
            }
            "wc" => Filter::Count(Counts {
                selected: ["-l", "-w", "-c"].map(|flag| stage.flags.is_empty() || stage.flag(flag)),
                values: [0; 3], in_word: false,
            }),
            "tail" => Filter::Tail {
                count: stage.count.unwrap_or(10), lines: VecDeque::new(), rows: VecDeque::new(),
            },
            "uniq" => Filter::Uniq { line: None, row: None },
            _ => return Err(format!("unknown text filter {}", stage.spec.name)),
        };
        Ok(Self { run, input: Input::Unknown, filter })
    }

    pub(crate) fn no_match(&self) -> bool {
        matches!(&self.filter, Filter::Grep(g) if g.matches == 0)
    }

    /// An empty page with a path ends that file. None ends the stream.
    pub(crate) fn feed(&mut self, input: Option<Value>, origin: Option<&PathRef>) -> Result<Option<Value>, String> {
        if let Some(Value::Table(batch)) = &input {
            match &self.input {
                Input::Unknown => self.input = Input::Rows(batch.columns.clone()),
                Input::Rows(columns) if *columns == batch.columns => {}
                _ => return Err("schema changed between pages".into()),
            }
            return self.filter.rows(batch);
        }
        let eof = input.is_none();
        if eof {
            if let Filter::Count(counts) = &self.filter {
                return Ok(Some(counts.result(self.run)));
            }
            if let Input::Rows(columns) = &mut self.input {
                let rows = match &mut self.filter {
                    Filter::Tail { rows, .. } => rows.drain(..).collect(),
                    Filter::Grep(g) if g.matches == 0 => {
                        Search::spans(columns);
                        Vec::new()
                    }
                    _ => return Ok(None),
                };
                return Ok(Some(Value::Table(Arc::new(TableBatch { columns: columns.clone(), rows }))));
            }
        }
        if matches!(self.input, Input::Unknown) {
            self.input = Input::Bytes(Vec::new());
        }
        let Input::Bytes(pending) = &mut self.input else { return Err("bytes after rows".into()) };
        let data = input.as_ref().map(Value::bytes).transpose()?.unwrap_or_default();
        let file_end = origin.is_some() && data.is_empty();
        let mut output = Vec::new();
        match &mut self.filter {
            Filter::Count(counts) => {
                if counts.selected[0] {
                    counts.values[0] += data.iter().filter(|&&b| b == b'\n').count() as u64;
                }
                counts.add(data);
                return Ok(None);
            }
            Filter::Grep(search) => {
                let mut rows = Vec::new();
                lines(pending, data, eof || file_end, |line| {
                    let text = std::str::from_utf8(content(line))
                        .map_err(|e| format!("invalid UTF-8 at byte {}", search.offset + e.valid_up_to() as u64))?;
                    search.line += 1;
                    let id = RowId { origin: self.run, ordinal: search.matches };
                    if let Some([start, end]) = search.find(text, search.offset)? {
                        let path = origin.cloned().map_or(Value::Null, Value::Path);
                        rows.push(Row { id, values: vec![
                            path, Value::U64(search.line), Value::text(text), Value::U64(search.offset), start, end,
                        ] });
                    }
                    search.offset += line.len() as u64;
                    Ok(())
                })?;
                if file_end {
                    search.line = 0;
                    search.offset = 0;
                }
                if rows.is_empty() && !(eof && search.matches == 0) { return Ok(None); }
                return Ok(Some(Value::Table(Arc::new(TableBatch {
                    rows,
                    ..TableBatch::new(&["path", "line", "text", "line_offset", "match_start", "match_end"])
                }))));
            }
            Filter::Uniq { line: previous, .. } => {
                lines(pending, data, eof, |line| {
                    let key = content(line);
                    if previous.as_deref() != Some(key) {
                        let remembered = previous.get_or_insert_with(Vec::new);
                        remembered.clear();
                        remembered.extend_from_slice(key);
                        output.extend_from_slice(line);
                    }
                    Ok(())
                })?;
                if output.is_empty() && (!eof || previous.is_some()) { return Ok(None); }
            }
            Filter::Tail { count, lines: queue, .. } => {
                if *count > 0 {
                    lines(pending, data, eof, |line| {
                        let mut saved = if queue.len() == *count { queue.pop_front().unwrap_or_default() }
                            else { Vec::new() };
                        saved.clear();
                        saved.extend_from_slice(line);
                        queue.push_back(saved);
                        Ok(())
                    })?;
                }
                if !eof { return Ok(None); }
                for line in queue.drain(..) { output.extend_from_slice(&line); }
            }
        }
        Ok(Some(Value::Bytes(output.into())))
    }
}

impl Filter {
    fn rows(&mut self, batch: &TableBatch) -> Result<Option<Value>, String> {
        let mut columns = batch.columns.clone();
        let mut rows = Vec::new();
        match self {
            Self::Count(counts) => {
                if counts.selected[1] || counts.selected[2] {
                    let mut text = String::new();
                    for row in &batch.rows {
                        text.clear();
                        formats::write_row(&mut text, row, '\t')?;
                        counts.add(text.as_bytes());
                    }
                }
                // A table line is one record, even when a quoted field contains LF.
                counts.values[0] += batch.rows.len() as u64;
                return Ok(None);
            }
            Self::Tail { count, rows: queue, .. } => {
                for row in batch.rows.iter().skip(batch.rows.len().saturating_sub(*count)) {
                    if queue.len() == *count { queue.pop_front(); }
                    queue.push_back(row.clone());
                }
                return Ok(None);
            }
            Self::Uniq { row: previous, .. } => {
                for row in &batch.rows {
                    if previous.as_ref() != Some(&row.values) {
                        *previous = Some(row.values.clone());
                        rows.push(row.clone());
                    }
                }
                if rows.is_empty() && previous.is_some() { return Ok(None); }
            }
            Self::Grep(search) => {
                let field = ["name", "text", "path"].into_iter().find_map(|k| batch.column(k).ok())
                    .or_else(|| (columns.len() == 1).then_some(0)).ok_or("grep expects a name, text or path column")?;
                let base = batch.column("line_offset").ok();
                let [start, end] = Search::spans(&mut columns);
                for row in &batch.rows {
                    if row.values.len() != batch.columns.len() { return Err("invalid search row".into()); }
                    let value = row.values.get(field).ok_or("incomplete search row")?;
                    let text = match value {
                        Value::Text(s) => s.as_ref(),
                        Value::Path(p) => p.path.to_str().ok_or("path is not UTF-8")?,
                        Value::Null => continue,
                        _ => return Err("grep expects text or a path".into()),
                    };
                    let offset = match base.and_then(|i| row.values.get(i)) {
                        Some(Value::U64(n)) => *n,
                        _ => 0,
                    };
                    if let Some([from, to]) = search.find(text, offset)? {
                        let mut row = row.clone();
                        row.values.resize(columns.len(), Value::Null);
                        row.values[start] = from;
                        row.values[end] = to;
                        rows.push(row);
                    }
                }
                if rows.is_empty() { return Ok(None); }
            }
        }
        Ok(Some(Value::Table(Arc::new(TableBatch { columns, rows }))))
    }
}

struct Search {
    regex: Box<Regex>,
    matches: u64,
    offset: u64,
    line: u64,
}

impl Search {
    fn find(&mut self, text: &str, base: u64) -> Result<Option<[Value; 2]>, String> {
        let mut slots = [None; 2];
        if !self.regex.run(text, &mut slots) { return Ok(None); }
        let [Some(start), Some(end)] = slots else { return Err("regex returned no span".into()) };
        let point = |n: usize| base.checked_add(n as u64).map(Value::U64).ok_or("match offset overflow");
        self.matches += 1;
        Ok(Some([point(start)?, point(end)?]))
    }

    fn spans(columns: &mut Vec<String>) -> [usize; 2] {
        ["match_start", "match_end"].map(|key| {
            columns.iter().position(|k| k == key).unwrap_or_else(|| {
                columns.push(key.into());
                columns.len() - 1
            })
        })
    }
}

struct Counts {
    selected: [bool; 3],
    values: [u64; 3],
    in_word: bool,
}

impl Counts {
    fn add(&mut self, bytes: &[u8]) {
        self.values[2] += bytes.len() as u64;
        if !self.selected[1] { return; }
        for &byte in bytes {
            let word = !byte.is_ascii_whitespace() && byte != 0x0b;
            self.values[1] += u64::from(word && !self.in_word);
            self.in_word = word;
        }
    }

    fn result(&self, run: RunId) -> Value {
        let mut batch = TableBatch::new(&[]);
        let mut values = Vec::new();
        for (i, label) in ["lines", "words", "bytes"].into_iter().enumerate() {
            if self.selected[i] {
                batch.columns.push(label.into());
                values.push(Value::U64(self.values[i]));
            }
        }
        batch.push(run, values);
        Value::Table(Arc::new(batch))
    }
}

fn content(line: &[u8]) -> &[u8] {
    let Some(text) = line.strip_suffix(b"\n") else { return line };
    text.strip_suffix(b"\r").unwrap_or(text)
}

fn lines(pending: &mut Vec<u8>, page: &[u8], flush: bool, mut emit: impl FnMut(&[u8]) -> Result<(), String>)
    -> Result<(), String>
{
    for part in page.split_inclusive(|&b| b == b'\n') {
        if !part.ends_with(b"\n") {
            pending.extend_from_slice(part);
        } else if pending.is_empty() {
            emit(part)?;
        } else {
            pending.extend_from_slice(part);
            emit(pending)?;
            pending.clear();
        }
    }
    if flush && !pending.is_empty() {
        emit(pending)?;
        pending.clear();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockId, FsProvider, MockFsProvider, parse};
    use std::path::Path;

    const RUN: RunId = RunId { block: BlockId { session: 11, serial: 1 }, gen: 1 };

    fn filter(command: &str) -> TextFilter {
        let submission = parse(&format!("echo x | {command}"), None).unwrap();
        let stage = &submission.pipelines[0].stages[1];
        let pattern = stage.args.first().and_then(|w| w.literal());
        TextFilter::new(stage, pattern.as_deref(), RUN).unwrap()
    }

    fn page(bytes: &[u8]) -> Option<Value> { Some(Value::Bytes(bytes.into())) }

    fn table(value: Option<Value>) -> Arc<TableBatch> {
        let Some(Value::Table(batch)) = value else { panic!("expected rows") };
        batch
    }

    #[test]
    fn search_keeps_absolute_byte_spans_across_utf8_crlf_and_file_boundaries() {
        let path = MockFsProvider::new().path_ref(Path::new("/data")).unwrap();
        let mut grep = filter("rg -in 'a[0-9]$'");
        for bytes in [b"x\r\n\xc3".as_slice(), b"\xa9A1\r"] {
            assert!(grep.feed(page(bytes), Some(&path)).unwrap().is_none());
        }
        let first = table(grep.feed(page(b"\nA2"), Some(&path)).unwrap());
        assert_eq!(first.rows[0].values, [
            Value::Path(path.clone()), Value::U64(2), Value::text("éA1"), Value::U64(3), Value::U64(5), Value::U64(7),
        ]);
        let last = table(grep.feed(page(b""), Some(&path)).unwrap());
        assert_eq!(last.rows[0].values[1], Value::U64(3));
        assert_eq!(last.rows[0].values[4], Value::U64(9));
        let next = table(grep.feed(page(b"a3\n"), Some(&path)).unwrap());
        assert_eq!(next.rows[0].id, RowId { origin: RUN, ordinal: 2 });
        assert_eq!(next.rows[0].values[1], Value::U64(1));
        assert_eq!(next.rows[0].values[4], Value::U64(0));
        assert!(!grep.no_match());
        assert!(grep.feed(None, None).unwrap().is_none());
    }

    #[test]
    fn search_reports_invalid_utf8_and_preserves_no_match_schema() {
        let mut grep = filter("grep z");
        assert!(grep.feed(page(b"ok\n\xff"), None).unwrap().is_none());
        assert_eq!(grep.feed(None, None).unwrap_err(), "invalid UTF-8 at byte 3");
        let mut grep = filter("grep z");
        assert!(grep.feed(page(b"none"), None).unwrap().is_none());
        let empty = table(grep.feed(None, None).unwrap());
        assert!(grep.no_match() && empty.rows.is_empty());
        assert!(empty.column("text").is_ok());
    }

    #[test]
    fn entry_filter_retains_path_and_identity_and_refreshes_existing_spans() {
        let path = MockFsProvider::new().path_ref(Path::new("/test.rs")).unwrap();
        let mut entries = TableBatch::new(&["path", "name"]);
        entries.push(RUN, vec![Value::Null, Value::text("readme")]);
        entries.push(RUN, vec![Value::Path(path.clone()), Value::text("test.rs")]);
        let id = entries.rows[1].id;
        let mut grep = filter("grep 'rs$'");
        let matches = table(grep.feed(Some(Value::Table(Arc::new(entries))), None).unwrap());
        assert_eq!(matches.rows[0].id, id);
        assert_eq!(matches.rows[0].values[0], Value::Path(path));
        assert_eq!(matches.rows[0].values[2], Value::U64(5));
        let mut again = filter("rg '^test'");
        let result = table(again.feed(Some(Value::Table(matches)), None).unwrap());
        assert_eq!(result.columns, ["path", "name", "match_start", "match_end"]);
        assert_eq!(result.rows[0].values[2], Value::U64(0));
    }

    #[test]
    fn byte_transforms_retain_state_across_pages_and_final_partial_line() {
        for (command, expected) in [
            ("tail -n2", b"b\nlast".as_slice()),
            ("uniq", b"a\r\nb\nlast"),
            ("tail -n0", b""),
        ] {
            let mut stage = filter(command);
            let mut out = Vec::new();
            for bytes in [page(b"a\r"), page(b"\na\nb"), page(b"\nb\nla"), page(b"st"), None] {
                if let Some(value) = stage.feed(bytes, None).unwrap() {
                    out.extend_from_slice(value.bytes().unwrap());
                }
            }
            assert_eq!(out, expected);
        }
        let mut wc = filter("wc");
        wc.feed(page(b"a b"), None).unwrap();
        wc.feed(page(b"c\nd"), None).unwrap();
        let result = table(wc.feed(None, None).unwrap());
        assert_eq!(result.rows[0].values, [Value::U64(1), Value::U64(3), Value::U64(6)]);
    }

    #[test]
    fn rows_count_once_and_tail_keeps_first_adjacent_identity() {
        let mut batch = TableBatch::new(&["text"]);
        for v in ["a", "a", "b\nc"] { batch.push(RUN, vec![Value::text(v)]); }
        let mut uniq = filter("uniq");
        let mut tail = filter("tail -n 2");
        let mut wc = filter("wc -lw");
        for row in &batch.rows {
            let page = Value::Table(Arc::new(TableBatch { columns: batch.columns.clone(), rows: vec![row.clone()] }));
            wc.feed(Some(page.clone()), None).unwrap();
            if let Some(value) = uniq.feed(Some(page), None).unwrap() {
                tail.feed(Some(value), None).unwrap();
            }
        }
        let result = table(tail.feed(None, None).unwrap());
        assert_eq!(result.rows, [batch.rows[0].clone(), batch.rows[2].clone()]);
        let counts = table(wc.feed(None, None).unwrap());
        assert_eq!(counts.columns, ["lines", "words"]);
        assert_eq!(counts.rows[0].values, [Value::U64(3), Value::U64(4)]);
    }
}
