//! The shown page as a paginated vector PDF (Cmd/Ctrl+P).
//!
//! The list on screen covers only the viewport and its overscan, so the whole document is read
//! by [`extract_script`], run on the page's site thread: blocks of text with their headings,
//! lists, quotes, code, tables, rules and image sizes. [`export_page_pdf`] flows those down the
//! paper. It is a reading layout, not the screen's: floats, columns, inline styles and picture
//! pixels are not reproduced (an image prints as a frame with its description).
//!
//! Characters none of the embedded faces has (CJK, emoji) print as `?`, and scripts that need
//! shaping or right-to-left order are set glyph by glyph in logical order.
//!
//! Cost: O(characters) to parse, wrap and paginate, on a worker thread.
#![forbid(unsafe_code)]

use makepad_pdf_write::*;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use ttf_parser::Face;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PaperSize {
    #[default]
    A4,
    Letter,
}

impl PaperSize {
    /// Portrait width and height in points.
    fn portrait(self) -> (f32, f32) {
        match self {
            Self::A4 => (595.276, 841.89),
            Self::Letter => (612.0, 792.0),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Orientation {
    #[default]
    Portrait,
    Landscape,
}

/// Page margins in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Margins {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Default for Margins {
    fn default() -> Self {
        Self { top: 36.0, right: 36.0, bottom: 36.0, left: 36.0 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrintPageOptions {
    pub paper: PaperSize,
    pub orientation: Orientation,
    pub margins: Margins,
    /// Date and title above, address and `Page N of M` below.
    pub include_headers_footers: bool,
    pub include_backgrounds: bool,
    /// Text and spacing size, `0.1..=5`.
    pub scale: f32,
}

impl Default for PrintPageOptions {
    fn default() -> Self {
        Self {
            paper: PaperSize::A4,
            orientation: Orientation::Portrait,
            margins: Margins::default(),
            include_headers_footers: true,
            include_backgrounds: false,
            scale: 1.0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrintablePageSnapshot {
    pub title: String,
    pub url: String,
    pub date: String,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub kind: BlockKind,
    /// The text colour; the ink of the paper when `None`.
    pub color: Option<[u8; 3]>,
    pub background: Option<[u8; 3]>,
    pub border: bool,
}

impl From<BlockKind> for Block {
    fn from(kind: BlockKind) -> Self {
        Self { kind, color: None, background: None, border: false }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum BlockKind {
    Heading(u8, String),
    Paragraph(String),
    ListItem { depth: u8, marker: String, text: String },
    Preformatted(String),
    Quote(String),
    Table(Vec<TableRow>),
    Rule,
    /// Size in CSS px.
    Image { alt: String, width: f32, height: f32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableRow {
    pub header: bool,
    pub cells: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrintExportError {
    InvalidOptions(&'static str),
    Font(String),
}

impl fmt::Display for PrintExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidOptions(why) => write!(f, "invalid print options: {why}"),
            Self::Font(why) => write!(f, "print font: {why}"),
        }
    }
}

impl std::error::Error for PrintExportError {}

/// What the UI thread hands the export worker: the page's answer is parsed there.
#[derive(Clone, Debug, PartialEq)]
pub struct PrintRequest {
    pub title: String,
    pub url: String,
    /// The answer of [`extract_script`], or why there is none.
    pub content: Result<Arc<str>, &'static str>,
}

const NOT_READ: &str = "The text of this page could not be read for printing.";
const EMPTY: &str = "This page has no printable text.";

impl PrintRequest {
    /// A page without readable content still prints: its title, address and the reason.
    pub fn into_snapshot(self, date: String) -> PrintablePageSnapshot {
        let blocks = self.content.and_then(|text| parse_extraction(&text).ok_or(NOT_READ));
        let blocks = match blocks {
            Ok(blocks) if !blocks.is_empty() => blocks,
            other => {
                let why = other.err().unwrap_or(EMPTY);
                let heading = if self.title.is_empty() { "Untitled page".to_string() } else { self.title.clone() };
                vec![BlockKind::Heading(1, heading).into(), BlockKind::Paragraph(why.into()).into()]
            }
        };
        PrintablePageSnapshot { title: self.title, url: self.url, date, blocks }
    }
}

/// A file name for the page's PDF. The download store makes it safe and unique.
pub fn file_name(title: &str, url: &str) -> String {
    let stem = [title, url.split("://").nth(1).unwrap_or("")].into_iter()
        .map(|name| name.replace(['/', '\\'], " ").split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| "page".into());
    format!("{}.pdf", stem.chars().take(100).collect::<String>().trim_end())
}

// ----------------------------------------------------------------------
// Reading the page
// ----------------------------------------------------------------------

const SCRIPT: &str = r##"(() => {
const marker = "@MARKER@";
try {
  const out = [];
  const esc = s => String(s).split('\\').join('\\\\').split('\r').join('').split('\n').join('\\n')
    .split('\x1f').join(' ').split('/').join('\\s').split('=').join('\\e').split('%').join('\\p');
  const put = (...fields) => out.push(fields.map(esc).join('\x1f'));
  const skip = { SCRIPT: 1, STYLE: 1, NOSCRIPT: 1, TEMPLATE: 1, HEAD: 1, TITLE: 1, IFRAME: 1, SELECT: 1 };
  let run = '', at = null;
  const flush = () => {
    if (run.trim()) { put('B', at.kind, at.level, at.color, at.bg, at.border, at.marker, run); at.marker = ''; }
    run = '';
  };
  const paint = (cs, under) => {
    const bg = cs.backgroundColor;
    return { color: cs.color || under.color, bg: bg && bg !== 'transparent' ? bg : under.bg,
      // A container's frame is not repeated around each block inside it.
      border: (parseFloat(cs.borderTopWidth) > 0 && cs.borderTopStyle !== 'none') ? 1 : 0 };
  };
  const table = node => {
    put('TB');
    for (const tr of node.querySelectorAll('tr')) {
      if (getComputedStyle(tr).display === 'none') continue;
      const cells = [];
      let header = 1;
      for (const cell of tr.children) {
        if (cell.tagName !== 'TD' && cell.tagName !== 'TH') continue;
        if (cell.tagName === 'TD') header = 0;
        cells.push(cell.textContent.replace(/\s+/g, ' ').trim());
      }
      if (cells.length) put('R', header, ...cells);
    }
    put('TE');
  };
  const walk = (node, ctx) => {
    if (node.nodeType === 3) {
      if (ctx.hidden) return;
      if (!run.trim()) at = ctx;
      run += ctx.kind === 'C' ? node.data : node.data.replace(/\s+/g, ' ');
      return;
    }
    if (node.nodeType !== 1) return;
    const tag = String(node.tagName).toUpperCase();
    if (skip[tag]) return;
    const cs = getComputedStyle(node);
    if (cs.display === 'none') return;
    const hidden = cs.visibility === 'hidden';
    if (tag === 'BR') { if (run.trim()) run += '\n'; return; }
    if (tag === 'HR') { flush(); put('HR'); return; }
    if (tag === 'IMG') {
      if (hidden) return;
      flush(); put('IMG', node.width || node.naturalWidth || 0, node.height || node.naturalHeight || 0, node.alt || '');
      return;
    }
    if (tag === 'TEXTAREA') { flush(); if (!hidden && node.value) put('B', 'C', 0, '', '', 1, '', node.value); return; }
    if (tag === 'TABLE' && !node.querySelector('table')) { flush(); table(node); return; }
    const heading = tag.length === 2 && tag[0] === 'H' && tag[1] >= '1' && tag[1] <= '6';
    const special = heading || tag === 'LI' || tag === 'PRE' || tag === 'BLOCKQUOTE' || tag === 'UL' || tag === 'OL';
    const block = special || !(String(cs.display).startsWith('inline') || cs.display === 'contents');
    let next = ctx;
    if (block) {
      flush();
      next = Object.assign({}, ctx, paint(cs, ctx), { marker: '' });
      if (heading) { next.kind = 'H'; next.level = +tag[1]; }
      else if (tag === 'PRE') next.kind = 'C';
      else if (tag === 'BLOCKQUOTE') next.kind = 'Q';
      else if (tag === 'UL' || tag === 'OL') next.depth = ctx.depth + 1;
      else if (tag === 'LI') {
        next.kind = 'L';
        next.level = Math.max(ctx.depth, 1);
        const list = node.parentElement;
        next.marker = list && list.tagName === 'OL'
          ? (Array.prototype.indexOf.call(list.children, node) + (+list.getAttribute('start') || 1)) + '.' : '•';
      }
    }
    if (hidden !== !!next.hidden) next = Object.assign({}, next, { hidden });
    let children = node.shadowRoot ? node.shadowRoot.childNodes : node.childNodes;
    if (tag === 'SLOT' && node.assignedNodes && node.assignedNodes().length) children = node.assignedNodes();
    for (const child of children) walk(child, next);
    if (block) flush();
  };
  const root = document.body || document.documentElement;
  if (root) walk(root, { kind: 'P', level: 0, depth: 0, color: '', bg: '', border: 0, marker: '' });
  flush();
  return marker + '\n' + out.join('\n') + '\nEND';
} catch (error) {
  return marker + '\nERROR';
}
})()"##;

/// The script that reads the document. Its answer starts with `marker` on its own line.
pub fn extract_script(marker: &str) -> String {
    SCRIPT.replace("@MARKER@", marker)
}

/// A field as the script escaped it: no `/`, `=` or `%` is left in the answer, so the filter
/// for sign-in addresses in page logs does not take page text for one.
fn unescape(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('s') => out.push('/'),
            Some('e') => out.push('='),
            Some('p') => out.push('%'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// A computed `rgb()` / `rgba()` colour; `None` when it paints nothing.
fn parse_color(text: &str) -> Option<[u8; 3]> {
    let inner = text.strip_prefix("rgb")?.trim_start_matches('a').strip_prefix('(')?.strip_suffix(')')?;
    let parts: Vec<f32> = inner.split([',', ' ', '/']).filter(|p| !p.is_empty()).filter_map(|p| p.parse().ok()).collect();
    if parts.len() < 3 || parts.get(3).is_some_and(|&alpha| alpha <= 0.0) {
        return None;
    }
    Some([parts[0] as u8, parts[1] as u8, parts[2] as u8])
}

/// The blocks in the script's answer; `None` when the script did not finish.
fn parse_extraction(answer: &str) -> Option<Vec<Block>> {
    let body = answer.split_once('\n')?.1.strip_suffix("END")?;
    let mut blocks = Vec::new();
    let mut rows: Option<Vec<TableRow>> = None;
    for line in body.lines() {
        let fields: Vec<String> = line.split('\x1f').map(unescape).collect();
        let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
        match fields[..] {
            ["TB"] => rows = Some(Vec::new()),
            ["TE"] => {
                if let Some(rows) = rows.take().filter(|rows| !rows.is_empty()) {
                    blocks.push(BlockKind::Table(rows).into());
                }
            }
            ["R", header, ref cells @ ..] => rows.as_mut()?.push(TableRow {
                header: header == "1",
                cells: cells.iter().map(|cell| cell.to_string()).collect(),
            }),
            ["HR"] => blocks.push(BlockKind::Rule.into()),
            ["IMG", width, height, alt] => {
                let (width, height) = (width.parse().unwrap_or(0.0), height.parse().unwrap_or(0.0));
                // Spacers and tracking pixels are not pictures.
                if !alt.is_empty() || (width > 2.0 && height > 2.0) {
                    blocks.push(BlockKind::Image { alt: alt.into(), width, height }.into());
                }
            }
            ["B", kind, level, color, background, border, marker, text] => {
                let level: u8 = level.parse().unwrap_or(0);
                let text = if kind == "C" { text.trim_end().to_string() } else { text.trim().to_string() };
                let kind = match kind {
                    "H" => BlockKind::Heading(level, text),
                    "L" => BlockKind::ListItem { depth: level, marker: marker.into(), text },
                    "C" => BlockKind::Preformatted(text),
                    "Q" => BlockKind::Quote(text),
                    _ => BlockKind::Paragraph(text),
                };
                let background = parse_color(background).filter(|&rgb| rgb != [255; 3]);
                blocks.push(Block { kind, color: parse_color(color), background, border: border == "1" });
            }
            _ => {}
        }
    }
    Some(blocks)
}

// ----------------------------------------------------------------------
// Type
// ----------------------------------------------------------------------

const REGULAR: usize = 0;
const BOLD: usize = 1;
const ITALIC: usize = 2;
const MONO: usize = 3;

const FACES: [(&str, &[u8]); 4] = [
    ("IBMPlexSans-Text", include_bytes!("../../../widgets/resources/IBMPlexSans-Text.ttf")),
    ("IBMPlexSans-SemiBold", include_bytes!("../../../widgets/resources/IBMPlexSans-SemiBold.ttf")),
    ("IBMPlexSans-Italic", include_bytes!("../../../widgets/resources/IBMPlexSans-Italic.ttf")),
    ("LiberationMono", include_bytes!("../../../widgets/resources/LiberationMono-Regular.ttf")),
];

struct Typeface {
    id: FontId,
    face: Face<'static>,
}

struct Type {
    faces: Vec<Typeface>,
}

/// One character as a face sets it.
#[derive(Clone, Copy)]
struct Set {
    face: usize,
    glyph: u16,
    advance: u16,
    /// In ems.
    width: f32,
    ch: char,
}

impl Type {
    fn new(writer: &mut PdfWriter) -> Result<Self, PrintExportError> {
        let faces = FACES.iter().map(|(name, data)| {
            let face = Face::parse(data, 0).map_err(|e| PrintExportError::Font(format!("{name}: {e}")))?;
            let b = face.global_bounding_box();
            let id = writer.add_font(FontMetrics {
                postscript_name: name.to_string(),
                units_per_em: face.units_per_em(),
                ascent: face.ascender(),
                descent: face.descender(),
                cap_height: face.capital_height().unwrap_or(face.ascender()),
                bbox: [b.x_min, b.y_min, b.x_max, b.y_max],
            });
            Ok(Typeface { id, face })
        }).collect::<Result<Vec<_>, _>>()?;
        Ok(Self { faces })
    }

    /// `ch` in `face`, or in the first other face that has it.
    fn set(&self, face: usize, ch: char) -> Set {
        let ch = if ch.is_control() { ' ' } else { ch };
        let find = |index: usize, ch| self.faces[index].face.glyph_index(ch).map(|id| (index, id, ch));
        let (face, id, ch) = find(face, ch)
            .or_else(|| (0..self.faces.len()).find_map(|other| find(other, ch)))
            .or_else(|| find(face, '?'))
            .unwrap_or((face, ttf_parser::GlyphId(0), ch));
        let font = &self.faces[face].face;
        let advance = font.glyph_hor_advance(id).unwrap_or(0);
        Set { face, glyph: id.0, advance, width: advance as f32 / font.units_per_em() as f32, ch }
    }

    fn width(&self, face: usize, text: &str, size: f32) -> f32 {
        text.chars().map(|ch| self.set(face, ch).width * size).sum()
    }

    /// Breaks one line of `text` into lines no wider than `room`: after a space or an
    /// ideograph when there is one, else inside the word.
    fn wrap(&self, face: usize, text: &str, size: f32, room: f32, lines: &mut Vec<String>) {
        let mut line = String::new();
        let mut width = 0.0;
        // Bytes of `line` up to the last break opportunity, and their width.
        let mut cut: Option<(usize, f32)> = None;
        for ch in text.chars() {
            let advance = self.set(face, ch).width * size;
            if width + advance > room && !line.is_empty() {
                if ch == ' ' {
                    lines.push(std::mem::take(&mut line));
                    width = 0.0;
                    cut = None;
                    continue;
                }
                let (at, before) = cut.take().unwrap_or((line.len(), width));
                let rest = line.split_off(at);
                line.truncate(line.trim_end_matches(' ').len());
                lines.push(std::mem::replace(&mut line, rest));
                width -= before;
                // The carried word may still leave no room for this character.
                if width + advance > room && !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                    width = 0.0;
                }
            }
            line.push(ch);
            width += advance;
            // Not after leading spaces: they indent code.
            if (ch == ' ' && !line.trim_start().is_empty()) || ('\u{2e80}'..='\u{9fff}').contains(&ch) {
                cut = Some((line.len(), width));
            }
        }
        lines.push(line);
    }

    /// The lines of a block's text, its own line breaks kept.
    fn lines(&self, face: usize, text: &str, size: f32, room: f32, pre: bool) -> Vec<String> {
        let mut lines = Vec::new();
        for hard in text.split('\n') {
            if pre {
                self.wrap(face, &hard.replace('\t', "    "), size, room, &mut lines);
            } else {
                self.wrap(face, &hard.split_whitespace().collect::<Vec<_>>().join(" "), size, room, &mut lines);
            }
        }
        lines
    }

    /// The runs of `text` from `origin`, one for each stretch in the same face.
    fn show(&self, page: &mut Page, face: usize, text: &str, size: f32, color: [f32; 4], origin: [f32; 2]) {
        let (mut x, mut start) = (0.0, 0.0);
        let mut run: Vec<Glyph> = Vec::new();
        let mut current = face;
        let mut emit = |face: usize, at: f32, glyphs: Vec<Glyph>| {
            if !glyphs.is_empty() {
                page.text.push(TextRun {
                    font: self.faces[face].id, size, color, origin: [origin[0] + at, origin[1]], clip: None,
                    mode: TextMode::Fill, glyphs, stretch: 1.0, tag: RunTag::None, replacement: Replacement::None,
                });
            }
        };
        for ch in text.chars() {
            let set = self.set(face, ch);
            if set.face != current {
                emit(current, start, std::mem::take(&mut run));
                (current, start) = (set.face, x);
            }
            run.push(Glyph { id: set.glyph, advance: set.advance, x: x - start, y: 0.0, text: set.ch.to_string() });
            x += set.width * size;
        }
        emit(current, start, run);
    }

    /// `text` cut with an ellipsis to fit `room`.
    fn fit(&self, face: usize, text: &str, size: f32, room: f32) -> String {
        if self.width(face, text, size) <= room {
            return text.to_string();
        }
        let mut width = self.width(face, "…", size);
        let mut out: String = text.chars().take_while(|&ch| {
            width += self.set(face, ch).width * size;
            width <= room
        }).collect();
        out.push('…');
        out
    }
}

// ----------------------------------------------------------------------
// Layout
// ----------------------------------------------------------------------

const INK: [u8; 3] = [0x14, 0x17, 0x1c];
const MUTED: [u8; 3] = [0x66, 0x6b, 0x75];
const RULE_RGB: [u8; 3] = [0xc4, 0xc9, 0xd1];
const HEADER_RGB: [u8; 3] = [0xec, 0xef, 0xf4];
const CODE_RGB: [u8; 3] = [0xf4, 0xf5, 0xf7];
const TEXT_SIZE: f32 = 10.5;
const HEADING_SIZES: [f32; 6] = [21.0, 17.0, 14.0, 12.0, 11.0, 10.5];
/// Line height over text size.
const LEADING: f32 = 1.38;
const RULE: f32 = 0.6;
/// Room for the running header and footer.
const RUNNING: f32 = 18.0;

/// Positions are from the atom's top left, in the content area.
enum Draw {
    Text { x: f32, baseline: f32, face: usize, size: f32, color: [u8; 3], text: String },
    Fill { x: f32, y: f32, w: f32, h: f32, rgb: [u8; 3] },
}

/// What a page break never cuts: a line of text, one line of a table row, a rule, a picture.
#[derive(Default)]
struct Atom {
    height: f32,
    /// Space above, dropped at the top of a page.
    gap: f32,
    /// On the same page as the next atom when the two fit on one.
    keep: bool,
    draws: Vec<Draw>,
    /// The table header a new page starts with.
    repeat: Option<Rc<Vec<Atom>>>,
}

fn rgb(color: [u8; 3]) -> [f32; 4] {
    [color[0] as f32 / 255.0, color[1] as f32 / 255.0, color[2] as f32 / 255.0, 1.0]
}

/// Light text is unreadable on bare paper.
fn readable(color: Option<[u8; 3]>, background: Option<[u8; 3]>) -> [u8; 3] {
    let luma = |[r, g, b]: [u8; 3]| (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000;
    match color {
        Some(color) if luma(color).abs_diff(background.map_or(255, luma)) >= 90 => color,
        _ if background.is_some_and(|bg| luma(bg) < 128) => [255; 3],
        _ => INK,
    }
}

struct Flow<'a> {
    ty: &'a Type,
    width: f32,
    height: f32,
    scale: f32,
    backgrounds: bool,
    atoms: Vec<Atom>,
}

/// How a block's lines are set.
struct Style {
    face: usize,
    size: f32,
    color: [u8; 3],
    background: Option<[u8; 3]>,
    border: bool,
    indent: f32,
}

impl Flow<'_> {
    /// A text size that leaves room for at least two lines on a page.
    fn size(&self, points: f32) -> f32 {
        (points * self.scale).min(self.height / (2.0 * LEADING))
    }

    fn text(&mut self, text: &str, style: Style, marker: Option<&str>, pre: bool, keep_last: bool, gap: f32) {
        let pad = if style.border || style.background.is_some() { 4.0 * self.scale } else { 0.0 };
        let indent = style.indent.min(self.width / 2.0);
        let room = (self.width - indent - 2.0 * pad).max(1.0);
        let lines = self.ty.lines(style.face, text, style.size, room, pre);
        let count = lines.len();
        let line_height = style.size * LEADING;
        for (i, line) in lines.into_iter().enumerate() {
            let (first, last) = (i == 0, i + 1 == count);
            let top = if first { pad } else { 0.0 };
            let height = line_height + top + if last { pad } else { 0.0 };
            let mut draws = Vec::new();
            let (x, w) = (indent, self.width - indent);
            if let Some(rgb) = style.background {
                draws.push(Draw::Fill { x, y: 0.0, w, h: height, rgb });
            }
            if style.border {
                for x in [x, x + w - RULE] {
                    draws.push(Draw::Fill { x, y: 0.0, w: RULE, h: height, rgb: RULE_RGB });
                }
                if first { draws.push(Draw::Fill { x, y: 0.0, w, h: RULE, rgb: RULE_RGB }); }
                if last { draws.push(Draw::Fill { x, y: height - RULE, w, h: RULE, rgb: RULE_RGB }); }
            }
            let baseline = top + style.size * 1.02;
            if let Some(marker) = marker.filter(|_| first) {
                let at = indent - self.ty.width(style.face, marker, style.size) - 4.0 * self.scale;
                draws.push(Draw::Text { x: at.max(0.0), baseline, face: style.face, size: style.size, color: style.color, text: marker.into() });
            }
            draws.push(Draw::Text { x: indent + pad, baseline, face: style.face, size: style.size, color: style.color, text: line });
            // A short block stays whole; a long one keeps two lines at each end.
            let keep = if last { keep_last } else { count <= 3 || i == 0 || i + 2 == count };
            self.atoms.push(Atom { height, gap: if first { gap * self.scale } else { 0.0 }, keep, draws, repeat: None });
        }
    }

    /// The lines of one table row. The row moves to a new page whole when it fits on one.
    fn row(&mut self, row: &TableRow, columns: &[f32]) -> Vec<Atom> {
        let size = self.size(TEXT_SIZE * 0.9);
        let pad = 3.0 * self.scale;
        let face = if row.header { BOLD } else { REGULAR };
        let cells: Vec<Vec<String>> = columns.iter().enumerate().map(|(i, &width)| {
            let text = row.cells.get(i).map_or("", String::as_str);
            self.ty.lines(face, text, size, (width - 2.0 * pad).max(1.0), false)
        }).collect();
        let count = cells.iter().map(Vec::len).max().unwrap_or(1);
        let total: f32 = columns.iter().sum();
        (0..count).map(|line| {
            let (first, last) = (line == 0, line + 1 == count);
            let top = if first { pad } else { 0.0 };
            let height = size * LEADING + top + if last { pad } else { 0.0 };
            let mut draws = Vec::new();
            if row.header && self.backgrounds {
                draws.push(Draw::Fill { x: 0.0, y: 0.0, w: total, h: height, rgb: HEADER_RGB });
            }
            if first { draws.push(Draw::Fill { x: 0.0, y: 0.0, w: total, h: RULE, rgb: RULE_RGB }); }
            if last { draws.push(Draw::Fill { x: 0.0, y: height - RULE, w: total, h: RULE, rgb: RULE_RGB }); }
            draws.push(Draw::Fill { x: 0.0, y: 0.0, w: RULE, h: height, rgb: RULE_RGB });
            let mut x = 0.0;
            for (cell, &width) in cells.iter().zip(columns) {
                if let Some(text) = cell.get(line) {
                    draws.push(Draw::Text { x: x + pad, baseline: top + size * 1.02, face, size, color: INK, text: text.clone() });
                }
                x += width;
                draws.push(Draw::Fill { x: x - RULE, y: 0.0, w: RULE, h: height, rgb: RULE_RGB });
            }
            Atom { height, keep: !last, draws, ..Atom::default() }
        }).collect()
    }

    fn table(&mut self, rows: &[TableRow]) {
        let count = rows.iter().map(|row| row.cells.len()).max().unwrap_or(0);
        if count == 0 {
            return;
        }
        // Columns share the width by their longest text, each with at least a sliver.
        let size = self.size(TEXT_SIZE * 0.9);
        let mut natural = vec![3.0 * size; count];
        for row in rows {
            for (slot, cell) in natural.iter_mut().zip(&row.cells) {
                let width = self.ty.width(REGULAR, cell, size) + 8.0 * self.scale;
                *slot = slot.max(width.min(self.width * 0.7));
            }
        }
        let total: f32 = natural.iter().sum();
        let columns: Vec<f32> = if total <= self.width {
            natural
        } else {
            // Narrow columns keep their width; the wide ones share what is left.
            let fair = self.width / count as f32;
            let narrow: f32 = natural.iter().filter(|&&w| w <= fair).sum();
            let wide: f32 = total - narrow;
            natural.iter().map(|&w| if w <= fair { w } else { w * (self.width - narrow) / wide }).collect()
        };
        let header = rows.first().filter(|row| row.header && rows.len() > 1).map(|row| Rc::new(self.row(row, &columns)));
        for (i, row) in rows.iter().enumerate() {
            let mut atoms = self.row(row, &columns);
            if i == 0 {
                if let Some(first) = atoms.first_mut() { first.gap = 8.0 * self.scale; }
                // The header goes with the first row under it.
                if header.is_some() { atoms.iter_mut().for_each(|atom| atom.keep = true); }
            } else {
                atoms.iter_mut().for_each(|atom| atom.repeat = header.clone());
            }
            self.atoms.append(&mut atoms);
        }
    }

    fn block(&mut self, block: &Block) {
        let background = block.background.filter(|_| self.backgrounds);
        let style = |face, size, indent| Style {
            face, size, indent, background, border: block.border, color: readable(block.color, background),
        };
        let body = self.size(TEXT_SIZE);
        let step = 18.0 * self.scale;
        match &block.kind {
            BlockKind::Heading(level, text) => {
                let size = self.size(HEADING_SIZES[(*level).clamp(1, 6) as usize - 1]);
                self.text(text, style(BOLD, size, 0.0), None, false, true, 12.0);
            }
            BlockKind::Paragraph(text) => self.text(text, style(REGULAR, body, 0.0), None, false, false, 7.0),
            BlockKind::ListItem { depth, marker, text } => {
                let indent = (*depth).max(1) as f32 * step;
                self.text(text, style(REGULAR, body, indent), Some(marker), false, false, 3.0);
            }
            BlockKind::Preformatted(text) => {
                let size = self.size(TEXT_SIZE * 0.86);
                let mut style = style(MONO, size, 0.0);
                if self.backgrounds {
                    style.background = style.background.or(Some(CODE_RGB));
                    style.color = readable(block.color, style.background);
                }
                style.border = true;
                self.text(text, style, None, true, false, 8.0);
            }
            BlockKind::Quote(text) => self.text(text, style(ITALIC, body, step), None, false, false, 8.0),
            BlockKind::Table(rows) => self.table(rows),
            BlockKind::Rule => self.atoms.push(Atom {
                height: RULE, gap: 9.0 * self.scale,
                draws: vec![Draw::Fill { x: 0.0, y: 0.0, w: self.width, h: RULE, rgb: RULE_RGB }],
                ..Atom::default()
            }),
            BlockKind::Image { alt, width, height } => {
                // A CSS px is three quarters of a point.
                let natural = |px: f32, or: f32| if px.is_finite() && px > 0.0 { px * 0.75 * self.scale } else { or * self.scale };
                let (w, h) = (natural(*width, 150.0), natural(*height, 90.0));
                let fit = (self.width / w).min(self.height / h).min(1.0);
                let (w, h) = (w * fit, h * fit);
                let size = self.size(TEXT_SIZE * 0.85);
                let mut draws = vec![
                    Draw::Fill { x: 0.0, y: 0.0, w, h: RULE, rgb: RULE_RGB },
                    Draw::Fill { x: 0.0, y: h - RULE, w, h: RULE, rgb: RULE_RGB },
                    Draw::Fill { x: 0.0, y: 0.0, w: RULE, h, rgb: RULE_RGB },
                    Draw::Fill { x: w - RULE, y: 0.0, w: RULE, h, rgb: RULE_RGB },
                ];
                if h >= size * LEADING && !alt.is_empty() {
                    let text = self.ty.fit(ITALIC, alt, size, (w - 8.0).max(0.0));
                    draws.push(Draw::Text { x: 4.0, baseline: size * 1.1, face: ITALIC, size, color: MUTED, text });
                }
                self.atoms.push(Atom { height: h, gap: 8.0 * self.scale, draws, ..Atom::default() });
            }
        }
    }
}

/// Where each atom goes: per page, the atoms and their tops.
fn paginate(atoms: &[Atom], room: f32) -> Vec<Vec<(f32, &Atom)>> {
    // The height each atom and the ones it is kept with need.
    let mut chain = vec![0.0; atoms.len()];
    for (i, atom) in atoms.iter().enumerate().rev() {
        chain[i] = atom.gap + atom.height + if atom.keep { chain.get(i + 1).copied().unwrap_or(0.0) } else { 0.0 };
    }
    let mut pages: Vec<Vec<(f32, &Atom)>> = vec![Vec::new()];
    let mut y = 0.0;
    for (i, atom) in atoms.iter().enumerate() {
        let held = i > 0 && atoms[i - 1].keep;
        let empty = pages.last().is_some_and(Vec::is_empty);
        let too_tall = y + atom.gap + atom.height > room + 0.01;
        let chain_moves = !held && y + chain[i] > room + 0.01 && chain[i] - atom.gap <= room;
        if !empty && (too_tall || chain_moves) {
            pages.push(Vec::new());
            y = 0.0;
            if let Some(header) = &atom.repeat {
                if header.iter().map(|a| a.height).sum::<f32>() + atom.height <= room {
                    for line in header.iter() {
                        pages.last_mut().unwrap().push((y, line));
                        y += line.height;
                    }
                }
            }
        }
        let page = pages.last_mut().unwrap();
        if !page.is_empty() {
            y += atom.gap;
        }
        page.push((y, atom));
        y += atom.height;
    }
    pages
}

fn fill(page: &mut Page, rect: Rect, color: [u8; 3]) {
    let mut pixel = RgbImageEncoder::new(1, 1);
    pixel.write(&color);
    page.images.push(PageImage { rect, image: pixel.finish() });
}

/// Lays `snapshot` out on paper. A snapshot with no blocks gives one page.
pub fn export_page_pdf(snapshot: &PrintablePageSnapshot, options: &PrintPageOptions) -> Result<Vec<u8>, PrintExportError> {
    let (short, long) = options.paper.portrait();
    let (page_width, page_height) = match options.orientation {
        Orientation::Portrait => (short, long),
        Orientation::Landscape => (long, short),
    };
    let Margins { top, right, bottom, left } = options.margins;
    if ![top, right, bottom, left].iter().all(|m| m.is_finite() && *m >= 0.0) {
        return Err(PrintExportError::InvalidOptions("margins must not be negative"));
    }
    if !(0.1..=5.0).contains(&options.scale) {
        return Err(PrintExportError::InvalidOptions("scale must be from 0.1 to 5"));
    }
    let running = if options.include_headers_footers { RUNNING } else { 0.0 };
    let width = page_width - left - right;
    let height = page_height - top - bottom - 2.0 * running;
    if width < 72.0 || height < 72.0 {
        return Err(PrintExportError::InvalidOptions("margins leave no room to print"));
    }

    let mut writer = PdfWriter::new(DocInfo { title: snapshot.title.clone(), producer: "Makepad Browser".into() });
    let ty = Type::new(&mut writer)?;
    let mut flow = Flow {
        ty: &ty, width, height, scale: options.scale, backgrounds: options.include_backgrounds, atoms: Vec::new(),
    };
    for block in &snapshot.blocks {
        flow.block(block);
    }

    let pages = paginate(&flow.atoms, height);
    let count = pages.len();
    for (number, atoms) in pages.into_iter().enumerate() {
        let mut page = Page { width: page_width, height: page_height, images: vec![], text: vec![], links: vec![] };
        if options.include_headers_footers {
            let size = 8.0;
            let line = |page: &mut Page, y: f32, start: &str, end: &str, end_first: bool| {
                // One side is short and fixed; the other takes what it leaves.
                let (short, long) = if end_first { (end, start) } else { (start, end) };
                let short = ty.fit(REGULAR, short, size, width);
                let short_width = ty.width(REGULAR, &short, size);
                let long = ty.fit(REGULAR, long, size, (width - short_width - 12.0).max(0.0));
                let (start, end) = if end_first { (long, short) } else { (short, long) };
                ty.show(page, REGULAR, &start, size, rgb(MUTED), [left, y]);
                let x = left + width - ty.width(REGULAR, &end, size);
                ty.show(page, REGULAR, &end, size, rgb(MUTED), [x, y]);
            };
            line(&mut page, top + size, &snapshot.date, &snapshot.title, false);
            let label = format!("Page {} of {count}", number + 1);
            line(&mut page, page_height - bottom - 2.0, &snapshot.url, &label, true);
        }
        let origin_y = top + running;
        for (y, atom) in atoms {
            for draw in &atom.draws {
                match draw {
                    Draw::Fill { x, y: dy, w, h, rgb } => {
                        fill(&mut page, Rect { x: left + x, y: origin_y + y + dy, w: *w, h: *h }, *rgb);
                    }
                    Draw::Text { x, baseline, face, size, color, text } => {
                        ty.show(&mut page, *face, text, *size, rgb(*color), [left + x, origin_y + y + baseline]);
                    }
                }
            }
        }
        writer.add_page(page);
    }

    for (typeface, (_, data)) in ty.faces.iter().zip(FACES) {
        if !writer.used_glyphs(typeface.id).is_empty() {
            writer.set_font_program(typeface.id, data.to_vec());
        }
    }
    Ok(writer.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::{Block, BlockKind};
    use crate::webview::WebViewAction;
    use makepad_pdf_parse::{parse_content_stream, PdfDocument, PdfOp, TextArrayItem};
    use makepad_widgets::*;
    use std::collections::HashMap;

    struct PageText {
        size: (f64, f64),
        runs: Vec<String>,
        /// Text and baseline height of every run.
        baselines: Vec<f64>,
    }

    impl PageText {
        fn has(&self, text: &str) -> bool {
            self.runs.iter().any(|run| run.contains(text))
        }
    }

    /// Reads every page back through the parser and its ToUnicode maps.
    fn read(bytes: &[u8]) -> Vec<PageText> {
        let mut pdf = PdfDocument::parse(bytes).unwrap();
        (0..pdf.page_count()).map(|index| {
            let page = pdf.page(index).unwrap();
            assert!(!page.content_data.is_empty(), "page {index}");
            let mut out = PageText { size: (page.media_box[2], page.media_box[3]), runs: Vec::new(), baselines: Vec::new() };
            let mut map: Option<&HashMap<u32, String>> = None;
            for op in parse_content_stream(&page.content_data).unwrap() {
                match op {
                    PdfOp::BeginText => {
                        out.runs.push(String::new());
                        out.baselines.push(f64::NAN);
                    }
                    PdfOp::SetFont(name, _) => map = page.fonts[&name].to_unicode.as_ref().map(|m| &m.mappings),
                    PdfOp::SetTextMatrix(m) => {
                        let baseline = out.baselines.last_mut().unwrap();
                        if baseline.is_nan() { *baseline = m[5]; }
                    }
                    PdfOp::ShowTextArray(items) => for item in items {
                        let TextArrayItem::Text(codes) = item else { continue };
                        for code in codes.chunks_exact(2) {
                            let id = u16::from_be_bytes([code[0], code[1]]) as u32;
                            out.runs.last_mut().unwrap().push_str(&map.unwrap()[&id]);
                        }
                    }
                    _ => {}
                }
            }
            out
        }).collect()
    }

    fn snapshot(blocks: Vec<BlockKind>) -> PrintablePageSnapshot {
        PrintablePageSnapshot {
            title: "Field notes".into(), url: "https://example.org/notes".into(), date: "Sun 13 Dec 2026".into(),
            blocks: blocks.into_iter().map(Block::from).collect(),
        }
    }

    fn assert_inside(page: &PageText, options: &PrintPageOptions) {
        for &y in &page.baselines {
            assert!(y > options.margins.bottom as f64 && y < page.size.1 - options.margins.top as f64, "{y}");
        }
    }

    #[test]
    fn a_short_page_is_one_sheet_of_the_chosen_paper_and_orientation() {
        let snapshot = snapshot(vec![
            BlockKind::Heading(1, "Weather".into()),
            BlockKind::Paragraph("Rain (mostly) \\ Zürich — Ω".into()),
            BlockKind::ListItem { depth: 1, marker: "•".into(), text: "umbrella".into() },
            BlockKind::Preformatted("fn main() {\n    run();\n}".into()),
            BlockKind::Quote("so it goes".into()),
            BlockKind::Rule,
            BlockKind::Image { alt: "a map".into(), width: 320.0, height: 200.0 },
        ]);
        for (paper, orientation, width, height) in [
            (PaperSize::A4, Orientation::Portrait, 595.276, 841.89),
            (PaperSize::Letter, Orientation::Landscape, 792.0, 612.0),
        ] {
            let options = PrintPageOptions { paper, orientation, ..Default::default() };
            let pages = read(&export_page_pdf(&snapshot, &options).unwrap());
            assert_eq!(pages.len(), 1);
            let page = &pages[0];
            assert!((page.size.0 - width).abs() < 0.01 && (page.size.1 - height).abs() < 0.01, "{:?}", page.size);
            for text in ["Field notes", "Sun 13 Dec 2026", "https://example.org/notes", "Page 1 of 1", "Weather",
                "Rain (mostly) \\ Zürich — Ω", "•", "umbrella", "    run();", "so it goes", "a map"] {
                assert!(page.has(text), "{text}: {:?}", page.runs);
            }
            assert_inside(page, &options);
        }
        let bare = PrintPageOptions { include_headers_footers: false, include_backgrounds: true, ..Default::default() };
        let page = &read(&export_page_pdf(&snapshot, &bare).unwrap())[0];
        assert!(page.has("Weather") && !page.has("Page 1 of 1") && !page.has("example.org"));
    }

    #[test]
    fn long_pages_break_between_lines_and_repeat_table_headers() {
        let mut blocks: Vec<BlockKind> = (0..150).map(|i| BlockKind::Paragraph(format!("line number {i} ends."))).collect();
        let row = |header, a: String, b: String| TableRow { header, cells: vec![a, b] };
        blocks.push(BlockKind::Table(std::iter::once(row(true, "Item".into(), "Count".into()))
            .chain((0..100).map(|i| row(false, format!("item-{i}"), format!("{i}")))).collect()));
        let options = PrintPageOptions::default();
        let pages = read(&export_page_pdf(&snapshot(blocks), &options).unwrap());
        assert!(pages.len() > 3, "{}", pages.len());
        for (i, page) in pages.iter().enumerate() {
            assert!(page.has(&format!("Page {} of {}", i + 1, pages.len())), "page {i}");
            assert!(page.has("Field notes") && page.has("https://example.org/notes"), "page {i}");
            assert_inside(page, &options);
            if page.runs.iter().any(|run| run.starts_with("item-")) {
                assert!(page.has("Item") && page.has("Count"), "page {i}");
            }
        }
        let runs: Vec<&String> = pages.iter().flat_map(|page| &page.runs).collect();
        for i in 0..150 {
            assert_eq!(runs.iter().filter(|run| ***run == format!("line number {i} ends.")).count(), 1, "{i}");
        }
        for i in 0..100 {
            assert_eq!(runs.iter().filter(|run| ***run == format!("item-{i}")).count(), 1, "{i}");
        }
        let bigger = PrintPageOptions { scale: 1.6, ..Default::default() };
        let paragraphs = (0..150).map(|i| BlockKind::Paragraph(format!("line number {i} ends."))).collect();
        assert!(read(&export_page_pdf(&snapshot(paragraphs), &bigger).unwrap()).len() > 4);
    }

    #[test]
    fn odd_content_wraps_whole_and_bad_options_are_refused() {
        let options = PrintPageOptions { include_headers_footers: false, ..Default::default() };
        assert_eq!(read(&export_page_pdf(&PrintablePageSnapshot::default(), &Default::default()).unwrap()).len(), 1);

        // Nothing is cut: a word or a table cell longer than a page runs over on following lines.
        let word = "w".repeat(9000);
        let table = BlockKind::Table(vec![TableRow { header: false, cells: vec!["x".repeat(9000), "y".into()] }]);
        for (block, letter) in [(BlockKind::Paragraph(word), 'w'), (table, 'x')] {
            let pages = read(&export_page_pdf(&snapshot(vec![block]), &options).unwrap());
            assert!(pages.len() > 1);
            let printed: usize = pages.iter().flat_map(|p| &p.runs).map(|run| run.matches(letter).count()).sum();
            assert_eq!(printed, 9000);
        }

        // No embedded face has these; they print as `?` and never panic.
        let pages = read(&export_page_pdf(&snapshot(vec![BlockKind::Paragraph("漢字 🙂 ok\u{0}".into())]), &options).unwrap());
        assert!(pages[0].has("?? ? ok"), "{:?}", pages[0].runs);

        for bad in [
            PrintPageOptions { scale: f32::NAN, ..Default::default() },
            PrintPageOptions { margins: Margins { left: 400.0, right: 400.0, ..Default::default() }, ..Default::default() },
            PrintPageOptions { margins: Margins { top: -1.0, ..Default::default() }, ..Default::default() },
        ] {
            assert!(matches!(export_page_pdf(&snapshot(Vec::new()), &bad), Err(PrintExportError::InvalidOptions(_))));
        }
        assert_eq!(file_name("A/B:  c", "https://example.org/"), "A B: c.pdf");
        assert_eq!(file_name("", "https://example.org/a/b"), "example.org a b.pdf");
        assert_eq!(file_name("", ""), "page.pdf");
    }

    #[test]
    fn an_unread_page_prints_its_reason() {
        for (content, why) in [(Err("This page is blank."), "This page is blank."), (Ok("m\nERROR".into()), NOT_READ),
            (Ok("m\nEND".into()), EMPTY)] {
            let request = PrintRequest { title: "T".into(), url: "u".into(), content };
            assert_eq!(request.into_snapshot(String::new()).blocks[1].kind, BlockKind::Paragraph(why.into()));
        }
    }

    fn requests(actions: &[Action]) -> Vec<Arc<PrintRequest>> {
        actions.iter().filter_map(|action| match action.as_widget_action()?.cast::<WebViewAction>() {
            WebViewAction::Print(request) => Some(request),
            _ => None,
        }).collect()
    }

    #[test]
    fn cmd_and_ctrl_p_print_the_whole_native_page_into_the_downloads() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        let html = "<title>Report</title><style>.gone{display:none}</style><body>
            <div style='border:1px solid'><h2>Results</h2></div><p>Paths a/b, x=1 and 50% of /callback <b>pages</b>.</p>
            <p class=gone>hidden words</p><ol><li>first</li><li>second</li></ol>
            <pre>let a = 1;\n  indented</pre><table><tr><th>Key</th></tr><tr><td>Value</td></tr></table>
            <div style='height:6000px'></div><p>far below the window</p><script>var secret = 1;</script>";
        app.with_webview(&mut cx, |cx, view| {
            view.native = Some(crate::native_backend::NativeBackend::new(view.widget_uid(), false, Default::default()));
            let id = view.new_tab(cx, "about:blank", true);
            view.native.as_mut().unwrap().command(cx, &mut view.native_surface, id, makepad_web_renderer::wt::PageCommand::LoadHtml {
                base_url: "https://example.org/report".into(), html: html.into(),
            });
            view.after_native(cx);
        }).unwrap();

        for (logo, control) in [(true, false), (false, true)] {
            let modifiers = KeyModifiers { logo, control, ..Default::default() };
            let key = KeyEvent { key_code: KeyCode::KeyP, modifiers, ..Default::default() };
            assert!(crate::is_app_shortcut(&key));
            let actions = cx.capture_actions(|cx| assert!(app.handle_shortcut(cx, &key)));
            let requests = requests(&actions);
            assert_eq!(requests.len(), 1, "{actions:?}");
            assert_eq!((requests[0].title.as_str(), requests[0].url.as_str()), ("Report", "https://example.org/report"));
        }
        app.with_webview(&mut cx, |_, view| {
            let console = view.console().unwrap().2;
            assert!(console.iter().all(|entry| !entry.text.contains("MPPRINT")), "the answer does not stay in the console");
        }).unwrap();

        let actions = cx.capture_actions(|cx| app.print_page(cx));
        let request = requests(&actions).pop().unwrap();
        let blocks = request.as_ref().clone().into_snapshot(String::new()).blocks;
        assert!(!blocks[0].border, "a container's frame is not the heading's");
        let kinds: Vec<&BlockKind> = blocks.iter().map(|block| &block.kind).collect();
        let item = |marker: &str, text: &str| BlockKind::ListItem { depth: 1, marker: marker.into(), text: text.into() };
        assert_eq!(kinds, [
            &BlockKind::Heading(2, "Results".into()),
            &BlockKind::Paragraph("Paths a/b, x=1 and 50% of /callback pages.".into()),
            &item("1.", "first"), &item("2.", "second"),
            &BlockKind::Preformatted("let a = 1;\n  indented".into()),
            &BlockKind::Table(vec![
                TableRow { header: true, cells: vec!["Key".into()] },
                TableRow { header: false, cells: vec!["Value".into()] },
            ]),
            &BlockKind::Paragraph("far below the window".into()),
        ]);

        // The worker's PDF lands in the downloads folder through the download writer.
        let dir = std::env::temp_dir().join(format!("browser-print-{}", std::process::id()));
        app.downloads = crate::downloads::DownloadManager::load(dir.clone(), None);
        app.export_print(&mut cx, request);
        let printed = app.print_queue.ready.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        app.print_queue.done.send(printed).unwrap();
        app.finish_prints(&mut cx);
        app.downloads.wait_for_completion();
        let pages = read(&std::fs::read(dir.join("Report.pdf")).unwrap());
        assert!(pages[0].has("Results") && pages.last().unwrap().has("far below the window"));
        app.with_webview(&mut cx, |cx, view| view.shutdown_all(cx)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
