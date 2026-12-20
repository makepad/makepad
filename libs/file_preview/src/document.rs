use crate::PreviewKind;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Ink {
    Plain, Keyword, String, Number, Comment, Heading, Fence, List,
}

pub(crate) struct Span {
    pub bytes: Range<usize>,
    pub ink: Ink,
}

pub(crate) struct Line {
    pub chars: Range<usize>,
    pub style: Ink,
}

/// Character and byte indexes are built on the worker. Even a single
/// minified line can be clipped without shaping its off-screen prefix.
pub struct Document {
    pub source: String,
    pub(crate) lines: Vec<Line>,
    pub(crate) spans: Vec<Span>,
    pub(crate) columns: usize,
    offsets: Vec<u32>,
}

impl Document {
    pub(crate) fn new(source: String, kind: PreviewKind) -> Self {
        let mut lines = Vec::new();
        let mut spans = Vec::new();
        let mut offsets = Vec::new();
        let mut columns = 0;
        let mut fenced = false;
        let mut start = 0;
        let ascii = source.is_ascii();
        for row in source.split_inclusive('\n') {
            let text = row.trim_end_matches(['\n', '\r']);
            let char_start = if ascii { start } else { offsets.len() };
            if !ascii {
                offsets.extend(row.char_indices().map(|(i, _)| (start + i) as u32));
            }
            let end = if ascii { start + text.len() } else { offsets.len() - (row.len() - text.len()) };
            columns = columns.max(end - char_start);
            let mut style = Ink::Plain;
            if kind == PreviewKind::Markdown {
                if text.starts_with("```") || text.starts_with("~~~") {
                    fenced = !fenced;
                    style = Ink::Fence;
                } else if fenced {
                    style = Ink::String;
                } else if text.starts_with('#') {
                    style = Ink::Heading;
                } else if text.starts_with("- ") || text.starts_with("* ") || text.starts_with("> ") {
                    style = Ink::List;
                }
            }
            if kind == PreviewKind::Code || style == Ink::String {
                tokenize(text, start, &mut spans);
            }
            lines.push(Line { chars: char_start..end, style });
            start += row.len();
        }
        if !ascii { offsets.push(source.len() as u32); }
        Self { source, lines, spans, columns, offsets }
    }

    /// Reflow on width changes only. Prefer breaks between words, with a
    /// hard break for unspaced records wider than the viewport.
    pub(crate) fn reflow(&self, width: usize, rows: &mut Vec<(usize, usize)>) {
        rows.clear();
        if width == 0 { return; }
        for (i, line) in self.lines.iter().enumerate() {
            let mut start = line.chars.start;
            rows.push((i, start));
            while start + width < line.chars.end {
                let part = &self.source[self.byte(start)..self.byte(start + width)];
                let tail = part.rsplit_once(char::is_whitespace).map_or(0, |(_, s)| s.chars().count());
                start += width - tail;
                rows.push((i, start));
            }
        }
    }

    pub(crate) fn byte(&self, index: usize) -> usize {
        if self.offsets.is_empty() { index } else { self.offsets[index] as usize }
    }
}

fn tokenize(line: &str, base: usize, spans: &mut Vec<Span>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let b = bytes[i];
        i += 1;
        let ink = match b {
            b'#' | b'/' if b == b'#' || bytes.get(i) == Some(&b'/') => {
                i = bytes.len();
                Ink::Comment
            }
            b'"' | b'\'' | b'`' => {
                while i < bytes.len() {
                    let c = bytes[i];
                    i += 1;
                    if c == b { break; }
                    if c == b'\\' && i < bytes.len() { i += 1; }
                }
                Ink::String
            }
            b'0'..=b'9' => {
                while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || matches!(bytes[i], b'.' | b'x' | b'_')) { i += 1; }
                Ink::Number
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') { i += 1; }
                match &line[start..i] {
                    "fn" | "let" | "mut" | "use" | "pub" | "struct" | "enum" | "impl" | "match" | "mod"
                    | "if" | "else" | "return" | "for" | "in" | "while" | "loop" | "break" | "continue"
                    | "true" | "false" | "null" | "const" | "var" | "class" | "def" | "import" | "from"
                    | "int" | "void" | "auto" | "function" | "export" | "async" | "await" => Ink::Keyword,
                    _ => continue,
                }
            }
            _ => continue,
        };
        spans.push(Span { bytes: base + start..base + i, ink });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_at_word_boundaries_and_split_long_words() {
        let doc = Document::new("one two 🌎🌎🌎🌎🌎".into(), PreviewKind::Text);
        let mut rows = Vec::new();
        doc.reflow(4, &mut rows);
        assert_eq!(rows, [(0, 0), (0, 4), (0, 8), (0, 12)]);
    }

    #[test]
    fn unicode_crlf_and_fenced_code_keep_byte_offsets() {
        let doc = Document::new("# π\r\n```rs\nlet a = \"🌎\";\n```".into(), PreviewKind::Markdown);
        assert!(doc.lines[0].style == Ink::Heading);
        assert_eq!(&doc.source[..doc.byte(doc.lines[0].chars.end)], "# π");
        assert_eq!(&doc.source[doc.spans[0].bytes.clone()], "let");
        assert_eq!(&doc.source[doc.spans[1].bytes.clone()], "\"🌎\"");
    }
}
