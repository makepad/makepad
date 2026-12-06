//! Text out of a PDF attachment, for the AI scanner. Built on
//! `makepad-pdf-parse`: pages are walked by their content streams (form
//! XObjects included), every glyph run is placed by its matrices, and the
//! runs are put back into lines with the columns of a table kept apart.
//! The file is untrusted: every input and every loop here is bounded, and a
//! file that cannot be read is reported, never passed on as text.
use makepad_pdf_parse::{
    content::{mat_x_scale, mat_y_scale, tj_adjustment_advance, tm_advance, tm_pre_translate},
    font::{char_width, decode_codes},
    page::{FontResource, XObjectResource},
    parse_content_stream, PdfDict, PdfDocument, PdfObj, PdfOp, PdfPage, TextArrayItem,
};
use std::collections::HashMap;

pub const MAX_PDF_BYTES: usize = 25 * 1024 * 1024;
pub const DEFAULT_PDF_PAGE_COUNT: usize = 8;
pub const MAX_PDF_PAGE_COUNT: usize = 20;
pub const DEFAULT_PDF_MAX_CHARS: usize = 10_000;
pub const MAX_PDF_MAX_CHARS: usize = 20_000;
const MAX_FORM_DEPTH: usize = 8;
const MAX_OPS_PER_PAGE: usize = 200_000;
/// A `TJ` adjustment that moves the next glyph this far right (thousandths
/// of the font size) is a space between words.
const WORD_GAP_ADJUSTMENT: f64 = -120.0;
/// Stands for a column gap while a line is put together.
const COLUMN_MARK: char = '\u{1f}';
const COLUMN_SEPARATOR: &str = "  |  ";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PdfExtractStatus {
    Ok,
    Truncated,
    Encrypted,
    ScannedImageOnly { image_count: usize },
    Empty,
    Malformed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfExtractResult {
    pub status: PdfExtractStatus,
    pub total_pages: usize,
    /// 1-based, inclusive.
    pub start_page: usize,
    /// 1-based, inclusive; 0 when no page was read.
    pub end_page: usize,
    pub text: String,
    pub diagnostic: Option<String>,
}

impl PdfExtractResult {
    fn failed(status: PdfExtractStatus, diagnostic: &str) -> Self {
        Self { status, total_pages: 0, start_page: 0, end_page: 0, text: String::new(), diagnostic: Some(diagnostic.to_owned()) }
    }
}

/// The text of `page_count` pages from `page_start` (1-based), at most
/// `max_chars` characters. Zero for a count or the character limit takes the
/// default; both are held to their maximum.
pub fn extract_pdf_text(bytes: &[u8], page_start: usize, page_count: usize, max_chars: usize) -> PdfExtractResult {
    // The parser is written for files that may be damaged, but one that
    // panics on a hostile file must not take the scan down with it.
    std::panic::catch_unwind(|| extract(bytes, page_start, page_count, max_chars)).unwrap_or_else(|_| {
        PdfExtractResult::failed(PdfExtractStatus::Malformed("The PDF could not be read".into()), "The PDF is damaged; its text is unavailable.")
    })
}

fn extract(bytes: &[u8], page_start: usize, page_count: usize, max_chars: usize) -> PdfExtractResult {
    let malformed = |why: String| {
        let diagnostic = format!("The PDF could not be read: {why}");
        PdfExtractResult::failed(PdfExtractStatus::Malformed(why), &diagnostic)
    };
    if bytes.len() > MAX_PDF_BYTES {
        return malformed(format!("File is larger than {} MiB", MAX_PDF_BYTES / (1024 * 1024)));
    }
    // Real files may begin with a byte order mark or blank lines.
    let head = &bytes[..bytes.len().min(1024)];
    let Some(start) = head.windows(5).position(|window| window == b"%PDF-") else {
        return malformed("File does not start with %PDF- header".into());
    };
    let mut doc = match PdfDocument::parse(&bytes[start..]) {
        Ok(doc) => doc,
        Err(error) => return malformed(error.to_string()),
    };
    if doc.trailer().get("Encrypt").is_some() {
        return PdfExtractResult::failed(
            PdfExtractStatus::Encrypted,
            "PDF is password-protected / encrypted; local text extraction is unavailable.",
        );
    }
    let total_pages = doc.page_count();
    let start_page = page_start.max(1);
    let page_count = if page_count == 0 { DEFAULT_PDF_PAGE_COUNT } else { page_count.min(MAX_PDF_PAGE_COUNT) };
    let max_chars = if max_chars == 0 { DEFAULT_PDF_MAX_CHARS } else { max_chars.min(MAX_PDF_MAX_CHARS) };
    let mut result = PdfExtractResult {
        status: PdfExtractStatus::Ok,
        total_pages,
        start_page,
        end_page: 0,
        text: String::new(),
        diagnostic: None,
    };
    if start_page > total_pages {
        result.status = PdfExtractStatus::Empty;
        result.diagnostic = Some(if total_pages == 0 {
            "The PDF has no pages.".to_owned()
        } else {
            format!("The PDF has {total_pages} pages; page {start_page} does not exist.")
        });
        return result;
    }
    let end_page = (start_page - 1 + page_count).min(total_pages);
    let (mut image_count, mut chars, mut letters) = (0usize, 0usize, 0usize);
    for index in start_page - 1..end_page {
        result.end_page = index + 1;
        let mut body = match page_text(&mut doc, index, &mut image_count) {
            Ok(text) => text,
            Err(error) => format!("[Page {} could not be decoded: {}]", index + 1, one_line(&error)),
        };
        letters += body.chars().filter(|c| c.is_alphanumeric()).count();
        body = format!("--- Page {} of {total_pages} ---\n{body}\n\n", index + 1);
        let room = max_chars - chars;
        let length = body.chars().count();
        if length > room {
            result.text.extend(body.chars().take(room));
            result.status = PdfExtractStatus::Truncated;
            result.diagnostic = Some(format!("The text was cut at {max_chars} characters; ask for later pages with page_start."));
            return result;
        }
        chars += length;
        result.text.push_str(&body);
    }
    result.text.truncate(result.text.trim_end().len());
    if letters < 20 && image_count > 0 {
        result.status = PdfExtractStatus::ScannedImageOnly { image_count };
        result.diagnostic = Some(
            "PDF appears to contain only scanned images (no embedded text layer). Rely on the email subject/body or inspect manually."
                .to_owned(),
        );
    } else if letters == 0 {
        result.status = PdfExtractStatus::Empty;
        result.diagnostic = Some("These pages hold no text.".to_owned());
    } else if end_page < total_pages {
        result.diagnostic = Some(format!("Pages {start_page} to {end_page} of {total_pages}; ask for later pages with page_start."));
    }
    result
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect()
}

/// A run of glyphs where the page shows it, in page units.
struct Fragment {
    x: f64,
    y: f64,
    width: f64,
    size: f64,
    text: String,
    /// A word gap came before it, however small the distance.
    space_before: bool,
}

/// What a content stream names: the page's, or a form's over its parent's.
#[derive(Clone, Default)]
struct Resources {
    fonts: HashMap<String, FontResource>,
    xobjects: HashMap<String, XObjectResource>,
    properties: HashMap<String, PdfDict>,
}

const IDENTITY: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// `a` then `b`.
fn mul_mat(a: &[f64; 6], b: &[f64; 6]) -> [f64; 6] {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

#[derive(Clone)]
struct GfxState {
    ctm: [f64; 6],
    font_name: String,
    font_size: f64,
    char_spacing: f64,
    word_spacing: f64,
    text_leading: f64,
    /// Percent.
    horiz_scaling: f64,
}

struct Walker<'d, 'a> {
    doc: &'d mut PdfDocument<'a>,
    fragments: Vec<Fragment>,
    image_count: usize,
    ops_budget: usize,
    /// One entry per open marked-content section: its `/ActualText` and
    /// whether that text was placed yet.
    marked: Vec<Option<(String, bool)>>,
    /// The forms being painted, outermost first: one that paints itself is
    /// not walked again.
    open_forms: Vec<u32>,
}

impl Walker<'_, '_> {
    fn walk(&mut self, ops: &[PdfOp], resources: &Resources, ctm: [f64; 6], depth: usize) {
        let mut state = GfxState {
            ctm,
            font_name: String::new(),
            font_size: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            text_leading: 0.0,
            horiz_scaling: 100.0,
        };
        let mut stack: Vec<GfxState> = Vec::new();
        let (mut tm, mut tlm) = (IDENTITY, IDENTITY);
        let marked_base = self.marked.len();
        for op in ops {
            if self.ops_budget == 0 {
                break;
            }
            self.ops_budget -= 1;
            match op {
                PdfOp::SaveState => {
                    // A stream that only ever saves cannot grow the stack without end.
                    if stack.len() < 256 {
                        stack.push(state.clone());
                    }
                }
                PdfOp::RestoreState => {
                    if let Some(saved) = stack.pop() {
                        state = saved;
                    }
                }
                PdfOp::ConcatMatrix(m) => state.ctm = mul_mat(m, &state.ctm),
                PdfOp::BeginText => (tm, tlm) = (IDENTITY, IDENTITY),
                PdfOp::SetFont(name, size) => (state.font_name, state.font_size) = (name.clone(), *size),
                PdfOp::MoveText(tx, ty) => {
                    tm_pre_translate(&mut tlm, *tx, *ty);
                    tm = tlm;
                }
                PdfOp::MoveTextSetLeading(tx, ty) => {
                    state.text_leading = -ty;
                    tm_pre_translate(&mut tlm, *tx, *ty);
                    tm = tlm;
                }
                PdfOp::SetTextMatrix(m) => (tm, tlm) = (*m, *m),
                PdfOp::NextLine => {
                    tm_pre_translate(&mut tlm, 0.0, -state.text_leading);
                    tm = tlm;
                }
                PdfOp::SetCharSpacing(v) => state.char_spacing = *v,
                PdfOp::SetWordSpacing(v) => state.word_spacing = *v,
                PdfOp::SetTextLeading(v) => state.text_leading = *v,
                PdfOp::SetHorizScaling(v) => state.horiz_scaling = *v,
                PdfOp::ShowText(bytes) => self.show(bytes, &state, resources, &mut tm, false),
                PdfOp::ShowTextNextLine(bytes) => {
                    tm_pre_translate(&mut tlm, 0.0, -state.text_leading);
                    tm = tlm;
                    self.show(bytes, &state, resources, &mut tm, false);
                }
                PdfOp::ShowTextNextLineSpacing(word, character, bytes) => {
                    (state.word_spacing, state.char_spacing) = (*word, *character);
                    tm_pre_translate(&mut tlm, 0.0, -state.text_leading);
                    tm = tlm;
                    self.show(bytes, &state, resources, &mut tm, false);
                }
                PdfOp::ShowTextArray(items) => {
                    let mut gap = false;
                    for item in items {
                        match item {
                            TextArrayItem::Text(bytes) => {
                                self.show(bytes, &state, resources, &mut tm, gap);
                                gap = false;
                            }
                            TextArrayItem::Adjustment(adjustment) => {
                                gap |= *adjustment <= WORD_GAP_ADJUSTMENT;
                                tm_advance(&mut tm, tj_adjustment_advance(*adjustment, state.font_size, state.horiz_scaling));
                            }
                        }
                    }
                }
                PdfOp::PaintXObject(name) => match resources.xobjects.get(name) {
                    Some(xobject) if xobject.subtype == "Form" => {
                        if depth < MAX_FORM_DEPTH {
                            self.form(xobject, resources, &state.ctm, depth);
                        }
                    }
                    Some(_) => self.image_count += 1,
                    None => {}
                },
                PdfOp::InlineImage { .. } => self.image_count += 1,
                PdfOp::BeginMarkedContent(_) => self.marked.push(None),
                PdfOp::BeginMarkedContentProps(_, properties) => {
                    let dict = match properties {
                        PdfObj::Dict(dict) => Some(dict),
                        PdfObj::Name(name) => resources.properties.get(name),
                        _ => None,
                    };
                    let actual = dict.and_then(|dict| dict.get_str("ActualText")).map(|bytes| (pdf_string(bytes), false));
                    self.marked.push(actual);
                }
                PdfOp::EndMarkedContent => {
                    if self.marked.len() > marked_base {
                        self.marked.pop();
                    }
                }
                _ => {}
            }
        }
        // A stream may leave sections open; they end with it.
        self.marked.truncate(marked_base);
    }

    /// Place one string of glyphs and move the text matrix past it.
    fn show(&mut self, bytes: &[u8], state: &GfxState, resources: &Resources, tm: &mut [f64; 6], space_before: bool) {
        let font = resources.fonts.get(&state.font_name);
        let scaling = state.horiz_scaling / 100.0;
        let (mut text, mut advance) = (String::new(), 0.0);
        match font {
            Some(font) => {
                for (code, glyph) in decode_codes(font, bytes) {
                    let mut step = char_width(font, code) / 1000.0 * state.font_size + state.char_spacing;
                    if code == 32 && glyph == " " {
                        step += state.word_spacing;
                    }
                    advance += step * scaling;
                    text.push_str(&glyph);
                }
            }
            // No such font in the resources: the bytes as Latin-1, half an em each.
            None => {
                for &byte in bytes {
                    advance += (0.5 * state.font_size + state.char_spacing) * scaling;
                    text.push(byte as char);
                }
            }
        }
        let trm = mul_mat(tm, &state.ctm);
        tm_advance(tm, advance);
        // The text a marked section stands for replaces its glyphs, once.
        if let Some((actual, placed)) = self.marked.iter_mut().rev().flatten().next() {
            if std::mem::replace(placed, true) {
                return;
            }
            text = actual.clone();
        }
        let text: String = text.chars().map(|c| if c == '\t' || c == '\u{a0}' { ' ' } else { c }).filter(|c| !c.is_control()).collect();
        if text.trim().is_empty() {
            return;
        }
        self.fragments.push(Fragment {
            x: trm[4],
            y: trm[5],
            width: advance * mat_x_scale(&trm),
            size: (state.font_size * mat_y_scale(&trm)).abs(),
            text,
            space_before,
        });
    }

    /// Walk a form XObject under its own matrix and resources.
    fn form(&mut self, xobject: &XObjectResource, parent: &Resources, ctm: &[f64; 6], depth: usize) {
        if self.open_forms.contains(&xobject.obj_ref.num) {
            return;
        }
        let Ok(PdfObj::Stream(stream)) = self.doc.resolve_ref(xobject.obj_ref) else { return };
        let Ok(data) = self.doc.decode_stream(&stream) else { return };
        let Ok(ops) = parse_content_stream(&data) else { return };
        let mut resources = parent.clone();
        if let Some(own) = stream.dict.get("Resources") {
            if let Some(own) = resources_of(self.doc, own) {
                resources.fonts.extend(own.fonts);
                resources.xobjects.extend(own.xobjects);
                resources.properties.extend(own.properties);
            }
        }
        let matrix = stream
            .dict
            .get("Matrix")
            .and_then(|matrix| self.doc.resolve(matrix).ok())
            .and_then(|matrix| matrix.as_number_array())
            .and_then(|numbers| <[f64; 6]>::try_from(numbers).ok())
            .unwrap_or(IDENTITY);
        self.open_forms.push(xobject.obj_ref.num);
        self.walk(&ops, &resources, mul_mat(&matrix, ctm), depth + 1);
        self.open_forms.pop();
    }
}

/// The fonts, XObjects and property lists of a resource dictionary, read
/// the way a page's are: as the resources of a page with nothing on it.
fn resources_of(doc: &mut PdfDocument, resources: &PdfObj) -> Option<Resources> {
    let mut page = PdfDict::new();
    let unit = [0, 0, 1, 1].into_iter().map(PdfObj::Int).collect();
    page.map.insert("MediaBox".into(), PdfObj::Array(unit));
    page.map.insert("Resources".into(), resources.clone());
    let page = PdfPage::from_obj(doc, &PdfObj::Dict(page)).ok()?;
    Some(Resources { fonts: page.fonts, xobjects: page.xobjects, properties: page.properties })
}

/// A PDF text string: UTF-16 with its byte order mark, else one byte a character.
fn pdf_string(bytes: &[u8]) -> String {
    match bytes {
        [0xfe, 0xff, rest @ ..] => {
            let units: Vec<u16> = rest.chunks_exact(2).map(|pair| u16::from_be_bytes([pair[0], pair[1]])).collect();
            String::from_utf16_lossy(&units)
        }
        _ => bytes.iter().map(|&byte| byte as char).collect(),
    }
}

fn page_text(doc: &mut PdfDocument, index: usize, image_count: &mut usize) -> Result<String, String> {
    let page = doc.page(index).map_err(|error| error.to_string())?;
    let ops = parse_content_stream(&page.content_data).map_err(|error| error.to_string())?;
    let resources = Resources { fonts: page.fonts, xobjects: page.xobjects, properties: page.properties };
    let mut walker = Walker { doc, fragments: Vec::new(), image_count: 0, ops_budget: MAX_OPS_PER_PAGE, marked: Vec::new(), open_forms: Vec::new() };
    walker.walk(&ops, &resources, IDENTITY, 0);
    *image_count += walker.image_count;
    Ok(lines_of(walker.fragments))
}

/// The fragments as lines from the top of the page down, each from left to
/// right, with a column separator where a gap is wider than words leave.
fn lines_of(mut fragments: Vec<Fragment>) -> String {
    fragments.retain(|fragment| fragment.x.is_finite() && fragment.y.is_finite() && fragment.width.is_finite());
    fragments.sort_by(|a, b| b.y.total_cmp(&a.y).then(a.x.total_cmp(&b.x)));
    let mut lines: Vec<Vec<Fragment>> = Vec::new();
    for fragment in fragments {
        match lines.last_mut() {
            Some(line) if (line[0].y - fragment.y).abs() <= 0.45 * line[0].size.max(fragment.size).max(6.0) => line.push(fragment),
            _ => lines.push(vec![fragment]),
        }
    }
    let mut out = String::new();
    for mut line in lines {
        line.sort_by(|a, b| a.x.total_cmp(&b.x));
        let mut text = String::new();
        let mut end: Option<f64> = None;
        for fragment in &line {
            if let Some(end) = end {
                let gap = fragment.x - end;
                let size = fragment.size.max(1.0);
                if gap > size * 1.6 {
                    text.push(COLUMN_MARK);
                } else if gap > size * 0.18 || fragment.space_before {
                    text.push(' ');
                }
            }
            text.push_str(&fragment.text);
            end = Some(fragment.x + fragment.width.max(0.0));
        }
        let columns: Vec<String> = text
            .split(COLUMN_MARK)
            .map(|column| column.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|column| !column.is_empty())
            .collect();
        if !columns.is_empty() {
            out.push_str(&columns.join(COLUMN_SEPARATOR));
            out.push('\n');
        }
    }
    out.truncate(out.trim_end().len());
    out
}

/// PDF files for tests, written object by object.
#[cfg(test)]
pub(crate) mod testpdf {
    /// A file of `objects` (numbered from 1; the first is the catalog), with
    /// `trailer_extra` in its trailer.
    pub fn build(objects: &[String], trailer_extra: &str) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", index + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for offset in offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R {trailer_extra} >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes(),
        );
        out
    }

    pub fn stream(dict: &str, content: &str) -> String {
        format!("<< {dict} /Length {} >>\nstream\n{content}\nendstream", content.len())
    }

    /// One page whose content is `content`, with Helvetica as `/F1` and
    /// whatever `resources` adds. `more` are objects 6 and up.
    pub fn one_page(content: &str, resources: &str, more: &[String], trailer_extra: &str) -> Vec<u8> {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 5 0 R /Resources << /Font << /F1 4 0 R >> {resources} >> >>"
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_owned(),
            stream("", content),
        ];
        objects.extend_from_slice(more);
        build(&objects, trailer_extra)
    }

    /// An invoice as a billing system prints it: a head, a table of lines
    /// and the three totals, each amount in its own column.
    pub fn invoice(vendor: &str, number: &str, date: &str, subtotal: &str, vat: &str, total: &str) -> Vec<u8> {
        let at = |x: u32, y: u32, text: &str| format!("1 0 0 1 {x} {y} Tm ({text}) Tj\n");
        let mut content = String::from("BT /F1 11 Tf\n");
        content.push_str(&at(72, 740, vendor));
        content.push_str(&format!("1 0 0 1 72 720 Tm [(Inv) 15 (oice) -260 (number) -260 ({number})] TJ\n"));
        content.push_str(&at(72, 704, &format!("Invoice date: {date}")));
        for (x, head) in [(72, "Description"), (330, "Qty"), (430, "Amount")] {
            content.push_str(&at(x, 670, head));
        }
        for (x, cell) in [(72, "Cloud servers"), (330, "1"), (430, subtotal)] {
            content.push_str(&at(x, 652, cell));
        }
        for (y, label, amount) in [(610, "Subtotal", subtotal), (594, "VAT", vat), (578, "Total", total)] {
            content.push_str(&at(330, y, label));
            content.push_str(&at(430, y, amount));
        }
        content.push_str("ET");
        one_page(&content, "", &[], "")
    }
}

#[cfg(test)]
mod tests {
    use super::{testpdf::*, *};

    #[test]
    fn extracts_invoice_table_kerning_and_form_xobject() {
        // A head set with kerning, a table of three columns, and the table's
        // line in a form XObject that has a matrix and a font of its own.
        let content = "BT /F1 10 Tf 72 700 Td [(Inv) 20 (oice) -260 (number) -260 (INV-2023-0412)] TJ ET\n\
            BT /F1 10 Tf 1 0 0 1 72 660 Tm (Description) Tj 1 0 0 1 300 660 Tm (Qty) Tj 1 0 0 1 400 660 Tm (Amount) Tj ET\n\
            q 1 0 0 1 0 -20 cm /Fm1 Do Q\n\
            /Span << /ActualText (Total due) >> BDC BT /F1 10 Tf 72 600 Td (T) Tj (otal) Tj ET EMC\n\
            BT /F1 10 Tf 1 0 0 1 400 600 Tm ($1,234.56) Tj ET";
        let form = stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 612 792] /Matrix [1 0 0 1 0 -4] /Resources << /Font << /FX 7 0 R >> >>",
            "BT /FX 10 Tf 1 0 0 1 72 664 Tm (Cloud servers) Tj 1 0 0 1 300 664 Tm (2) Tj 1 0 0 1 400 664 Tm ($1,234.56) Tj ET",
        );
        let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>".to_owned();
        let pdf = one_page(content, "/XObject << /Fm1 6 0 R >>", &[form, font], "");
        let result = extract_pdf_text(&pdf, 1, 8, 10_000);
        assert_eq!(result.status, PdfExtractStatus::Ok, "{:?}", result.diagnostic);
        assert_eq!((result.total_pages, result.start_page, result.end_page), (1, 1, 1));
        assert_eq!(
            result.text,
            "--- Page 1 of 1 ---\n\
             Invoice number INV-2023-0412\n\
             Description  |  Qty  |  Amount\n\
             Cloud servers  |  2  |  $1,234.56\n\
             Total due  |  $1,234.56",
            "kerning joins a word and parts two, columns stay apart, and the form's line is in its place"
        );
        // Leading bytes before the header, as mail gateways leave them.
        let mut padded = b"\xef\xbb\xbf\r\n".to_vec();
        padded.extend_from_slice(&pdf);
        assert_eq!(extract_pdf_text(&padded, 1, 0, 0).text, result.text);

        // The generated invoice the scanner's tests attach.
        let invoice = extract_pdf_text(&invoice("Hetzner Online GmbH", "INV-2023-0412", "2023-05-14", "100.00", "21.00", "121.00"), 1, 8, 10_000);
        assert_eq!(
            invoice.text,
            "--- Page 1 of 1 ---\n\
             Hetzner Online GmbH\n\
             Invoice number INV-2023-0412\n\
             Invoice date: 2023-05-14\n\
             Description  |  Qty  |  Amount\n\
             Cloud servers  |  1  |  100.00\n\
             Subtotal  |  100.00\n\
             VAT  |  21.00\n\
             Total  |  121.00"
        );

        // Pages are asked for by number, and a long text is cut cleanly.
        let three = makepad_pdf_parse::generate_test_pdf(3);
        let second = extract_pdf_text(&three, 2, 1, 10_000);
        assert_eq!((second.status.clone(), second.total_pages, second.start_page, second.end_page), (PdfExtractStatus::Ok, 3, 2, 2));
        assert!(second.text.starts_with("--- Page 2 of 3 ---\nData Table\nID  |  Name  |  Category  |  Value  |  Status\n"), "{}", second.text);
        assert!(second.text.contains("\n0011  |  Alpha  |  Engineering  |  $113,000  |  "), "{}", second.text);
        assert!(second.text.ends_with("Page 2 of 3") && !second.text.contains("Makepad PDF Viewer Demo"), "only the second page: {}", second.text);
        assert!(second.diagnostic.as_deref().is_some_and(|note| note.contains("page_start")), "there is a third page to ask for");
        let all = extract_pdf_text(&three, 1, 0, 0);
        assert_eq!((all.status.clone(), all.end_page), (PdfExtractStatus::Ok, 3));
        assert!(all.text.contains("--- Page 3 of 3 ---") && all.text.contains("Makepad PDF Viewer Demo"));
        let cut = extract_pdf_text(&three, 1, 3, 120);
        assert_eq!((cut.status.clone(), cut.text.chars().count()), (PdfExtractStatus::Truncated, 120));
        assert!(all.text.starts_with(&cut.text), "the cut text is the start of the whole");
        let past = extract_pdf_text(&three, 4, 1, 0);
        assert_eq!((past.status, past.end_page, past.text.as_str()), (PdfExtractStatus::Empty, 0, ""));
    }

    #[test]
    fn detects_encrypted_scanned_image_only_and_corrupt_pdfs() {
        let text = "BT /F1 10 Tf 72 700 Td (Secret invoice total 99.00) Tj ET";
        let encrypted = one_page(text, "", &["<< /Filter /Standard /V 1 /R 2 /Length 40 /P -44 >>".to_owned()], "/Encrypt 6 0 R");
        let result = extract_pdf_text(&encrypted, 1, 8, 10_000);
        assert_eq!((result.status, result.text.as_str()), (PdfExtractStatus::Encrypted, ""), "no ciphertext is passed on as text");
        assert!(result.diagnostic.unwrap().contains("encrypted"));

        // A scan: one image as an XObject and one inline, and no text.
        let image = stream("/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", "A");
        let scanned = one_page(
            "q 612 0 0 792 0 0 cm /Im1 Do Q\nq 10 0 0 10 0 0 cm BI /W 1 /H 1 /CS /G /BPC 8 ID A\nEI Q",
            "/XObject << /Im1 6 0 R >>",
            &[image],
            "",
        );
        let result = extract_pdf_text(&scanned, 1, 8, 10_000);
        assert!(matches!(result.status, PdfExtractStatus::ScannedImageOnly { image_count } if image_count >= 1), "{:?}", result.status);
        assert!(result.diagnostic.unwrap().contains("scanned images"));
        // No text and no image is an empty page, not a scan.
        assert_eq!(extract_pdf_text(&one_page("0 0 10 10 re f", "", &[], ""), 1, 1, 0).status, PdfExtractStatus::Empty);

        // A form that paints itself is walked once.
        let looping = stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 9 9] /Resources << /XObject << /Fm1 6 0 R >> >>",
            "BT /F1 10 Tf 72 500 Td (again) Tj ET /Fm1 Do",
        );
        let result = extract_pdf_text(&one_page("/Fm1 Do", "/XObject << /Fm1 6 0 R >>", &[looping], ""), 1, 1, 0);
        assert_eq!(result.status, PdfExtractStatus::Ok);
        assert_eq!(result.text.matches("again").count(), 1, "one line however often the form repeats: {}", result.text);

        let good = one_page(text, "", &[], "");
        for (name, bytes) in [
            ("no header", b"GIF89a not a pdf at all".to_vec()),
            ("empty", Vec::new()),
            ("header only", b"%PDF-1.7\n".to_vec()),
            ("cut short", good[..good.len() / 2].to_vec()),
            ("garbage after the header", [b"%PDF-1.4\n".as_slice(), &[0xff; 300]].concat()),
        ] {
            let result = extract_pdf_text(&bytes, 1, 8, 10_000);
            assert!(matches!(result.status, PdfExtractStatus::Malformed(_)), "{name}: {:?}", result.status);
            assert!(result.text.is_empty() && result.diagnostic.is_some(), "{name}");
        }
        assert_eq!(
            extract_pdf_text(b"plain text", 1, 1, 0).status,
            PdfExtractStatus::Malformed("File does not start with %PDF- header".into())
        );
        // Every byte of a good file damaged in turn: an answer each time, never a panic.
        for at in (0..good.len()).step_by(7) {
            let mut damaged = good.clone();
            damaged[at] = damaged[at].wrapping_add(0x55);
            let _ = extract_pdf_text(&damaged, 1, 8, 10_000);
        }
    }
}
