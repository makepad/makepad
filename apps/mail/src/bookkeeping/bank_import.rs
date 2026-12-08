//! Bank statements into [`BankTransaction`]s: ISO 20022 CAMT.053 XML,
//! SWIFT MT940 and bank CSV exports, read with nothing but std. A PDF
//! statement has no reader here; its text goes to a model, and the rows
//! that come back enter through [`report_from_extracted_rows`].
//!
//! Every file is untrusted: the parsers bound what they read, never panic
//! on arbitrary bytes, and keep money as integer cents from the first
//! digit on. Each transaction gets a fingerprint that is the same whenever
//! the same statement line is read again, so importing overlapping exports
//! adds nothing twice.

use makepad_network::digest::sha256_hash;
use std::collections::HashMap;

pub const MAX_STATEMENT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TRANSACTIONS_PER_IMPORT: usize = 25_000;
/// A PDF statement goes to the model this many pages at a time, and no further than the last.
pub const PDF_PAGES_PER_CHUNK: usize = 4;
pub const PDF_MAX_PAGES: usize = 20;
const MAX_WARNINGS: usize = 100;
const MAX_XML_DEPTH: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatementFormat {
    Camt053Xml,
    SwiftMt940,
    Csv,
    Pdf,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BankTransaction {
    /// The fingerprint: `"tx-"` and 16 hex digits of a SHA-256.
    pub tx_id: String,
    /// `YYYY-MM-DD`, a date that exists.
    pub booking_date: String,
    /// `YYYY-MM-DD`; the booking date when the statement has none.
    pub value_date: String,
    /// Cents: above zero is money in, below zero is money out.
    pub amount_cents: i64,
    /// ISO 4217 in upper case.
    pub currency: String,
    /// The statement's own account, when it names one.
    pub account_iban: String,
    pub counterparty_name: String,
    pub counterparty_iban: String,
    pub description: String,
    /// The bank's reference for the line, or the payment's own, or empty.
    pub reference: String,
    /// The statement file's name, without its folder.
    pub source_file: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatementParseReport {
    pub format: StatementFormat,
    pub account_iban: String,
    pub transactions: Vec<BankTransaction>,
    pub skipped_pending: usize,
    pub warnings: Vec<String>,
}

impl StatementParseReport {
    fn new(format: StatementFormat) -> Self {
        Self { format, account_iban: String::new(), transactions: Vec::new(), skipped_pending: 0, warnings: Vec::new() }
    }

    fn warn(&mut self, warning: String) {
        if self.warnings.len() < MAX_WARNINGS {
            self.warnings.push(warning);
        } else if self.warnings.len() == MAX_WARNINGS {
            self.warnings.push("Further warnings are not listed.".to_owned());
        }
    }

    fn push(&mut self, tx: BankTransaction) -> Result<(), BankImportError> {
        if self.transactions.len() >= MAX_TRANSACTIONS_PER_IMPORT {
            return Err(BankImportError::TooManyTransactions);
        }
        self.transactions.push(tx);
        Ok(())
    }

    /// Oldest first, each transaction with its fingerprint.
    fn finish(mut self) -> Self {
        let newest_first = match (self.transactions.first(), self.transactions.last()) {
            (Some(first), Some(last)) => first.booking_date > last.booking_date,
            _ => false,
        };
        if newest_first {
            self.transactions.reverse();
        }
        assign_deterministic_tx_ids(&mut self.transactions);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BankImportError {
    Empty,
    TooLarge { bytes: usize },
    TooManyTransactions,
    /// A PDF: its text is extracted elsewhere and read by a model.
    RequiresPdfExtraction,
    UnknownFormat,
    Malformed(String),
}

impl std::fmt::Display for BankImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("The statement file is empty."),
            Self::TooLarge { bytes } => write!(f, "The statement file is {} MB; the largest that is read is {} MB. Export a shorter period.", bytes / (1024 * 1024), MAX_STATEMENT_BYTES / (1024 * 1024)),
            Self::TooManyTransactions => write!(f, "The statement holds more than {MAX_TRANSACTIONS_PER_IMPORT} transactions. Export a shorter period."),
            Self::RequiresPdfExtraction => f.write_str("A PDF statement is read from its extracted text."),
            Self::UnknownFormat => f.write_str("This is not a CAMT.053, MT940 or CSV bank statement."),
            Self::Malformed(why) => write!(f, "The statement could not be read: {why}"),
        }
    }
}

impl std::error::Error for BankImportError {}

fn malformed(why: impl Into<String>) -> BankImportError {
    BankImportError::Malformed(why.into())
}

fn check_size(bytes: &[u8]) -> Result<(), BankImportError> {
    if bytes.is_empty() {
        Err(BankImportError::Empty)
    } else if bytes.len() > MAX_STATEMENT_BYTES {
        Err(BankImportError::TooLarge { bytes: bytes.len() })
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// text, dates and money
// ---------------------------------------------------------------------------

/// UTF-8 (or UTF-16 with a byte order mark) as it is; anything else as
/// Windows-1252, which is what Dutch banks write `.STA` files in.
fn decode_text(bytes: &[u8]) -> String {
    if let Some(body) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(body).into_owned();
    }
    for (mark, big_endian) in [([0xFF, 0xFE], false), ([0xFE, 0xFF], true)] {
        if let Some(body) = bytes.strip_prefix(&mark) {
            let units: Vec<u16> = body.chunks_exact(2).map(|pair| if big_endian { u16::from_be_bytes([pair[0], pair[1]]) } else { u16::from_le_bytes([pair[0], pair[1]]) }).collect();
            return String::from_utf16_lossy(&units);
        }
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| windows_1252(b)).collect(),
    }
}

fn windows_1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{81}', '\u{201A}', '\u{192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{2C6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8D}', '\u{17D}', '\u{8F}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}',
        '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}', '\u{2DC}', '\u{2122}', '\u{161}', '\u{203A}', '\u{153}', '\u{9D}', '\u{17E}', '\u{178}',
    ];
    match byte {
        0x80..=0x9F => HIGH[(byte - 0x80) as usize],
        _ => byte as char,
    }
}

/// One line of text: white space runs as single spaces, no control characters.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect()
}

fn base_name(filename: &str) -> String {
    filename.rsplit(['/', '\\']).next().unwrap_or(filename).to_owned()
}

/// `YYYY-MM-DD` of a date that exists.
fn iso_date(year: i32, month: u32, day: u32) -> Option<String> {
    if !(1900..=2200).contains(&year) || !(1..=12).contains(&month) || day == 0 || day > makepad_civil_time::days_in_month(year, month) {
        return None;
    }
    Some(makepad_civil_time::format_iso(makepad_civil_time::from_ymd(year, month, day)))
}

/// The date at the start of `text` (`2023-01-20` or `2023-01-20T10:11:12`).
fn leading_iso_date(text: &str) -> Option<String> {
    let day = makepad_civil_time::parse_iso(text.trim().get(..10)?)?;
    let (year, month, day) = makepad_civil_time::to_ymd(day);
    iso_date(year, month, day)
}

/// `"2023-05-14"` is `"2023 Q2"`; empty for what is not a date.
pub fn quarter_of_iso_date(iso: &str) -> String {
    super::QuarterPeriod::of_iso_date(iso).map(super::QuarterPeriod::label).unwrap_or_default()
}

/// Cents of an unsigned amount given as its whole digits and its decimals.
/// Decimals past the second round half away from zero.
fn cents_from_parts(whole: &str, decimals: &str) -> Result<i64, String> {
    let digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    if (whole.is_empty() && decimals.is_empty()) || !digits(whole) || !digits(decimals) {
        return Err("not a number".to_owned());
    }
    let out_of_range = || "amount out of range".to_owned();
    let mut cents: i64 = 0;
    for b in whole.bytes() {
        cents = cents.checked_mul(10).and_then(|c| c.checked_add(i64::from(b - b'0'))).ok_or_else(out_of_range)?;
    }
    let decimal = |at: usize| decimals.as_bytes().get(at).map_or(0, |b| i64::from(b - b'0'));
    cents = cents.checked_mul(100).and_then(|c| c.checked_add(decimal(0) * 10 + decimal(1))).ok_or_else(out_of_range)?;
    if decimal(2) >= 5 {
        cents = cents.checked_add(1).ok_or_else(out_of_range)?;
    }
    Ok(cents)
}

/// Cents of `1234.56` as XML writes it: a point for the decimals and
/// nothing else, so `1.234` is one and a bit, never a thousand.
pub(crate) fn parse_point_decimal(text: &str) -> Result<i64, String> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (whole, decimals) = digits.split_once('.').unwrap_or((digits, ""));
    let cents = cents_from_parts(whole, decimals)?;
    Ok(if negative { -cents } else { cents })
}

/// An amount as a bank or a person writes it, in cents, without ever
/// passing through a float: `"1.234,56"`, `"1,234.56"`, `"-45,00"`,
/// `"45,00-"`, `"(45.00)"`, `"€ 120,50"`, `"120,"`, `"12,5"` and `"120"`.
pub fn parse_amount_to_cents(raw: &str) -> Result<i64, String> {
    let fail = || format!("{:?} is not an amount", raw.trim());
    let mut text: String = raw.chars().filter(|c| !c.is_whitespace() && !matches!(c, '€' | '$' | '£' | '\'' | '\u{2019}')).collect();
    for code in ["EUR", "USD", "GBP", "CHF"] {
        for _ in 0..2 {
            if text.len() >= 3 && text.is_char_boundary(3) && text[..3].eq_ignore_ascii_case(code) {
                text.drain(..3);
            }
            let cut = text.len().saturating_sub(3);
            if text.len() >= 3 && text.is_char_boundary(cut) && text[cut..].eq_ignore_ascii_case(code) {
                text.truncate(cut);
            }
        }
    }
    let mut negative = false;
    let mut body = text.as_str();
    if let Some(inner) = body.strip_prefix('(').and_then(|rest| rest.strip_suffix(')')) {
        negative = true;
        body = inner;
    }
    if let Some(rest) = body.strip_prefix(['-', '\u{2212}']) {
        negative = !negative;
        body = rest;
    } else if let Some(rest) = body.strip_prefix('+') {
        body = rest;
    }
    if let Some(rest) = body.strip_suffix(['-', '\u{2212}']) {
        negative = !negative;
        body = rest;
    } else if let Some(rest) = body.strip_suffix('+') {
        body = rest;
    }
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit() || b == b',' || b == b'.') || !body.bytes().any(|b| b.is_ascii_digit()) {
        return Err(fail());
    }
    // Groups of thousands: one to three digits, then threes.
    let grouped = |text: &str, separator: char| {
        let mut groups = text.split(separator);
        let first = groups.next().unwrap_or("");
        (1..=3).contains(&first.len()) && groups.all(|group| group.len() == 3)
    };
    let (whole, decimals) = match (body.rfind(','), body.rfind('.')) {
        // Both: the one that comes last separates the decimals.
        (Some(comma), Some(point)) => {
            let (at, thousands) = if comma > point { (comma, '.') } else { (point, ',') };
            let (whole, decimals) = (&body[..at], &body[at + 1..]);
            if !grouped(whole, thousands) {
                return Err(fail());
            }
            (whole.replace(thousands, ""), decimals)
        }
        (Some(at), None) | (None, Some(at)) => {
            let separator = if body.as_bytes()[at] == b',' { ',' } else { '.' };
            let (whole, decimals) = (&body[..at], &body[at + 1..]);
            if body.matches(separator).count() > 1 {
                // Repeated: it can only group thousands.
                if !grouped(body, separator) {
                    return Err(fail());
                }
                (body.replace(separator, ""), "")
            } else if decimals.len() == 3 && (1..=3).contains(&whole.len()) && !whole.starts_with('0') {
                // "1.234" and "1,234": one group of thousands. One or two
                // digits after it ("12,5") are always decimals.
                (format!("{whole}{decimals}"), "")
            } else {
                (whole.to_owned(), decimals)
            }
        }
        (None, None) => (body.to_owned(), ""),
    };
    let cents = cents_from_parts(&whole, decimals).map_err(|_| fail())?;
    Ok(if negative { -cents } else { cents })
}

/// `-12150` is `"-121.50"`.
pub fn format_cents_decimal(cents: i64) -> String {
    let magnitude = cents.unsigned_abs();
    format!("{}{}.{:02}", if cents < 0 { "-" } else { "" }, magnitude / 100, magnitude % 100)
}

fn norm_iban(text: &str) -> String {
    text.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_uppercase()).collect()
}

fn iban_checksum_ok(iban: &str) -> bool {
    let bytes = iban.as_bytes();
    if !(15..=34).contains(&bytes.len()) || !bytes[..2].iter().all(u8::is_ascii_uppercase) || !bytes[2..4].iter().all(u8::is_ascii_digit) || !bytes.iter().all(u8::is_ascii_alphanumeric) {
        return false;
    }
    let mut remainder: u32 = 0;
    for &b in bytes[4..].iter().chain(&bytes[..4]) {
        remainder = if b.is_ascii_digit() { (remainder * 10 + u32::from(b - b'0')) % 97 } else { (remainder * 100 + u32::from(b.to_ascii_uppercase() - b'A') + 10) % 97 };
    }
    remainder == 1
}

// ---------------------------------------------------------------------------
// fingerprints
// ---------------------------------------------------------------------------

/// Lower-case ASCII, white space runs as one space, at most 160 characters.
fn norm_fp(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase().chars().take(160).collect()
}

/// What identifies a statement line, apart from how often it occurs. A
/// line with a reference of its own is that reference on that account,
/// day and amount; any other line is everything the statement says of it.
fn fingerprint_base(tx: &BankTransaction) -> String {
    let reference = norm_fp(&tx.reference);
    if !reference.is_empty() && reference != "nonref" && reference != "notprovided" {
        format!("ref|{}|{}|{}|{}|{}", norm_iban(&tx.account_iban), tx.booking_date, tx.amount_cents, tx.currency, reference)
    } else {
        format!(
            "row|{}|{}|{}|{}|{}|{}|{}",
            tx.booking_date,
            tx.value_date,
            tx.amount_cents,
            tx.currency,
            norm_fp(&tx.counterparty_name),
            norm_iban(&tx.counterparty_iban),
            norm_fp(&tx.description)
        )
    }
}

/// Give every transaction of one statement its `tx_id`.
///
/// Two lines that are the same in every respect (two coffees of 3.50 on
/// one day) are numbered 0 and 1 and both kept. The numbering follows the
/// lines' content, not their order in the file, so another export that
/// covers the same day yields the same two ids, whichever way it is sorted.
pub fn assign_deterministic_tx_ids(txs: &mut [BankTransaction]) {
    let bases: Vec<String> = txs.iter().map(fingerprint_base).collect();
    let mut order: Vec<usize> = (0..txs.len()).collect();
    order.sort_by(|&a, &b| {
        let key = |i: usize| {
            let tx = &txs[i];
            (&tx.booking_date, tx.amount_cents, &bases[i], &tx.value_date, &tx.counterparty_name, &tx.counterparty_iban, &tx.description, &tx.reference)
        };
        key(a).cmp(&key(b)).then(a.cmp(&b))
    });
    let mut seen: HashMap<&str, u32> = HashMap::new();
    for i in order {
        let count = seen.entry(bases[i].as_str()).or_insert(0);
        let digest = sha256_hash(format!("{}|{count}", bases[i]).as_bytes());
        *count += 1;
        let mut id = String::from("tx-");
        for byte in &digest[..8] {
            id.push_str(&format!("{byte:02x}"));
        }
        txs[i].tx_id = id;
    }
}

// ---------------------------------------------------------------------------
// format detection
// ---------------------------------------------------------------------------

/// What kind of statement `bytes` is, from its content first and its
/// file name second. A PDF answers `Err(RequiresPdfExtraction)`.
pub fn detect_statement_format(filename: &str, bytes: &[u8]) -> Result<StatementFormat, BankImportError> {
    check_size(bytes)?;
    let extension = filename.rsplit_once('.').map_or(String::new(), |(_, extension)| extension.to_ascii_lowercase());
    if bytes.starts_with(b"%PDF") || extension == "pdf" {
        return Err(BankImportError::RequiresPdfExtraction);
    }
    // A spreadsheet or another archive, or binary data.
    if bytes.starts_with(b"PK\x03\x04") || (!bytes.starts_with(&[0xFF, 0xFE]) && !bytes.starts_with(&[0xFE, 0xFF]) && bytes[..bytes.len().min(4096)].contains(&0)) {
        return Err(BankImportError::UnknownFormat);
    }
    let head = decode_text(&bytes[..bytes.len().min(64 * 1024)]);
    let start = head.trim_start();
    if start.starts_with('<') && (head.contains("BkToCstmrStmt") || head.contains("camt.05") || head.contains("<Document") || head.contains(":Document")) {
        return Ok(StatementFormat::Camt053Xml);
    }
    let tagged = |tag: &str| head.lines().any(|line| line.starts_with(tag));
    if tagged(":20:") && (tagged(":25:") || tagged(":60F:") || tagged(":61:")) {
        return Ok(StatementFormat::SwiftMt940);
    }
    match extension.as_str() {
        "xml" => Ok(StatementFormat::Camt053Xml),
        "sta" | "940" | "mt940" | "swi" => Ok(StatementFormat::SwiftMt940),
        _ if start.starts_with('<') => Err(BankImportError::UnknownFormat),
        _ => Ok(StatementFormat::Csv),
    }
}

pub fn parse_bank_statement(filename: &str, bytes: &[u8]) -> Result<StatementParseReport, BankImportError> {
    match detect_statement_format(filename, bytes)? {
        StatementFormat::Camt053Xml => parse_camt053_xml(filename, bytes),
        StatementFormat::SwiftMt940 => parse_mt940(filename, bytes),
        StatementFormat::Csv => parse_bank_csv(filename, bytes),
        StatementFormat::Pdf => Err(BankImportError::RequiresPdfExtraction),
    }
}

// ---------------------------------------------------------------------------
// XML
// ---------------------------------------------------------------------------

/// An element with its namespace prefix dropped.
#[derive(Default)]
struct XmlNode {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<XmlNode>,
}

impl XmlNode {
    fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|child| child.name == name)
    }
    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlNode> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }
    fn at(&self, path: &[&str]) -> Option<&XmlNode> {
        path.iter().try_fold(self, |node, name| node.child(name))
    }
    fn text_at(&self, path: &[&str]) -> &str {
        self.at(path).map_or("", |node| node.text.trim())
    }
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }
    /// Every element called `name` below this one, in document order; not what is inside them.
    fn descendants<'a>(&'a self, name: &str, out: &mut Vec<&'a XmlNode>) {
        let mut stack: Vec<&XmlNode> = self.children.iter().rev().collect();
        while let Some(node) = stack.pop() {
            if node.name == name {
                out.push(node);
            } else {
                stack.extend(node.children.iter().rev());
            }
        }
    }
}

fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// The five named entities and numeric character references. Anything
/// else stays as written: a statement declares no entities of its own.
fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest.find(';').filter(|end| *end <= 10).and_then(|end| {
            let name = &rest[1..end];
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                _ => {
                    let code = name.strip_prefix('#')?;
                    let value = match code.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => code.parse().ok()?,
                    };
                    char::from_u32(value)?
                }
            };
            Some((c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The tree of a document. Processing instructions, comments and the
/// document type are skipped; no entity is ever expanded into markup.
fn parse_xml(text: &str) -> Result<XmlNode, String> {
    let unterminated = |what: &str| format!("unterminated {what}");
    let mut stack: Vec<XmlNode> = vec![XmlNode::default()];
    let mut rest = text;
    while !rest.is_empty() {
        let Some(open) = rest.find('<') else {
            break;
        };
        if open > 0 {
            let chunk = &rest[..open];
            if !chunk.trim().is_empty() {
                stack.last_mut().unwrap().text.push_str(&decode_entities(chunk));
            }
        }
        rest = &rest[open..];
        if let Some(body) = rest.strip_prefix("<!--") {
            rest = &body[body.find("-->").ok_or_else(|| unterminated("comment"))? + 3..];
        } else if let Some(body) = rest.strip_prefix("<![CDATA[") {
            let end = body.find("]]>").ok_or_else(|| unterminated("CDATA section"))?;
            stack.last_mut().unwrap().text.push_str(&body[..end]);
            rest = &body[end + 3..];
        } else if let Some(body) = rest.strip_prefix("<?") {
            rest = &body[body.find("?>").ok_or_else(|| unterminated("processing instruction"))? + 2..];
        } else if rest.starts_with("<!") {
            // A document type, with or without an internal subset.
            let mut depth = 0usize;
            let end = rest.char_indices().find(|(_, c)| match c {
                '[' => {
                    depth += 1;
                    false
                }
                ']' => {
                    depth = depth.saturating_sub(1);
                    false
                }
                '>' => depth == 0,
                _ => false,
            });
            rest = &rest[end.ok_or_else(|| unterminated("declaration"))?.0 + 1..];
        } else if let Some(body) = rest.strip_prefix("</") {
            let end = body.find('>').ok_or_else(|| unterminated("closing tag"))?;
            let name = local_name(body[..end].trim());
            if stack.len() < 2 || stack.last().unwrap().name != name {
                return Err(format!("unexpected </{name}>"));
            }
            let node = stack.pop().unwrap();
            stack.last_mut().unwrap().children.push(node);
            rest = &body[end + 1..];
        } else {
            let mut quote = None;
            let end = rest.char_indices().find(|(_, c)| match (quote, c) {
                (Some(open), c) if open == *c => {
                    quote = None;
                    false
                }
                (None, '"' | '\'') => {
                    quote = Some(*c);
                    false
                }
                (None, '>') => true,
                _ => false,
            });
            let end = end.ok_or_else(|| unterminated("tag"))?.0;
            let inner = &rest[1..end];
            let (inner, empty) = match inner.strip_suffix('/') {
                Some(inner) => (inner, true),
                None => (inner, false),
            };
            let name_end = inner.find(char::is_whitespace).unwrap_or(inner.len());
            let name = local_name(&inner[..name_end]);
            if name.is_empty() {
                return Err("a tag without a name".to_owned());
            }
            let mut node = XmlNode { name: name.to_owned(), ..Default::default() };
            let mut attrs = inner[name_end..].trim_start();
            while let Some((key, after)) = attrs.split_once('=') {
                let after = after.trim_start();
                let Some(quote) = after.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
                    break;
                };
                let Some(close) = after[1..].find(quote) else {
                    break;
                };
                node.attrs.push((local_name(key.trim()).to_owned(), decode_entities(&after[1..1 + close])));
                attrs = after[close + 2..].trim_start();
            }
            if empty {
                stack.last_mut().unwrap().children.push(node);
            } else {
                if stack.len() > MAX_XML_DEPTH {
                    return Err("elements are nested too deep".to_owned());
                }
                stack.push(node);
            }
            rest = &rest[end + 1..];
        }
    }
    if stack.len() != 1 {
        return Err(format!("<{}> is not closed", stack.last().unwrap().name));
    }
    stack.pop().unwrap().children.into_iter().next().ok_or_else(|| "no root element".to_owned())
}

// ---------------------------------------------------------------------------
// CAMT.053
// ---------------------------------------------------------------------------

fn camt_amount(node: &XmlNode) -> Option<(i64, String)> {
    let cents = parse_point_decimal(&node.text).ok()?.checked_abs()?;
    Some((cents, node.attr("Ccy").unwrap_or("").trim().to_ascii_uppercase()))
}

/// The amount of one transaction of a batch: its own element in the
/// newer versions, inside `AmtDtls` in the older ones.
fn camt_detail_amount(detail: &XmlNode) -> Option<(i64, String)> {
    detail.child("Amt").or_else(|| detail.at(&["AmtDtls", "TxAmt", "Amt"])).and_then(camt_amount)
}

fn camt_sign(indicator: &str) -> Option<i64> {
    match indicator.to_ascii_uppercase().as_str() {
        "CRDT" => Some(1),
        "DBIT" => Some(-1),
        _ => None,
    }
}

fn camt_date(node: Option<&XmlNode>) -> Option<String> {
    let node = node?;
    ["Dt", "DtTm"].into_iter().find_map(|name| leading_iso_date(node.text_at(&[name])))
}

/// A party's name: directly under it (versions 2 to 7) or under `Pty` (8 and later).
fn camt_party_name(parties: &XmlNode, tags: &[&str]) -> String {
    tags.iter()
        .filter_map(|tag| parties.child(tag))
        .map(|party| match party.text_at(&["Nm"]) {
            "" => party.text_at(&["Pty", "Nm"]),
            name => name,
        })
        .find(|name| !name.is_empty())
        .map(collapse)
        .unwrap_or_default()
}

#[derive(Default)]
struct CamtDetail {
    name: String,
    iban: String,
    remittance: Vec<String>,
    end_to_end: String,
    reference: String,
}

/// What one `TxDtls` says. The counterparty of money out is the creditor,
/// of money in the debtor.
fn camt_detail(detail: &XmlNode, money_out: bool) -> CamtDetail {
    let mut out = CamtDetail::default();
    if let Some(parties) = detail.child("RltdPties") {
        let (party, ultimate, account) = if money_out { ("Cdtr", "UltmtCdtr", "CdtrAcct") } else { ("Dbtr", "UltmtDbtr", "DbtrAcct") };
        out.name = camt_party_name(parties, &[party, ultimate]);
        if let Some(account) = parties.child(account) {
            out.iban = match account.text_at(&["Id", "IBAN"]) {
                "" => norm_iban(account.text_at(&["Id", "Othr", "Id"])),
                iban => norm_iban(iban),
            };
        }
    }
    if let Some(info) = detail.child("RmtInf") {
        out.remittance.extend(info.children_named("Ustrd").map(|line| collapse(&line.text)));
        out.remittance.extend(info.children_named("Strd").map(|structured| collapse(structured.text_at(&["CdtrRefInf", "Ref"]))));
    }
    out.remittance.push(collapse(detail.text_at(&["AddtlTxInf"])));
    out.remittance.retain(|line| !line.is_empty());
    let end_to_end = detail.text_at(&["Refs", "EndToEndId"]);
    if !end_to_end.eq_ignore_ascii_case("NOTPROVIDED") {
        out.end_to_end = collapse(end_to_end);
    }
    out.reference = collapse(detail.text_at(&["Refs", "AcctSvcrRef"]));
    out
}

/// Every version of `camt.053.001` (02 to 11), and the `camt.052` report
/// and `camt.054` notification that share its entries.
pub fn parse_camt053_xml(filename: &str, bytes: &[u8]) -> Result<StatementParseReport, BankImportError> {
    check_size(bytes)?;
    let root = parse_xml(&decode_text(bytes)).map_err(malformed)?;
    let mut statements = Vec::new();
    for name in ["Stmt", "Rpt", "Ntfctn"] {
        root.descendants(name, &mut statements);
        if !statements.is_empty() {
            break;
        }
    }
    if statements.is_empty() {
        return Err(malformed("no <Stmt> element: not a CAMT.053 statement"));
    }
    let source_file = base_name(filename);
    let mut report = StatementParseReport::new(StatementFormat::Camt053Xml);
    for statement in statements {
        let account_iban = match statement.text_at(&["Acct", "Id", "IBAN"]) {
            "" => norm_iban(statement.text_at(&["Acct", "Id", "Othr", "Id"])),
            iban => norm_iban(iban),
        };
        if report.account_iban.is_empty() {
            report.account_iban = account_iban.clone();
        }
        for (index, entry) in statement.children_named("Ntry").enumerate() {
            let status = match entry.child("Sts") {
                Some(status) => match status.text_at(&["Cd"]) {
                    "" => status.text.trim(),
                    code => code,
                },
                None => "",
            };
            if status.eq_ignore_ascii_case("PDNG") || status.eq_ignore_ascii_case("INFO") {
                report.skipped_pending += 1;
                continue;
            }
            let indicator = entry.text_at(&["CdtDbtInd"]);
            let (Some((amount, currency)), Some(sign)) = (entry.child("Amt").and_then(camt_amount), camt_sign(indicator)) else {
                report.warn(format!("Entry {}: no readable amount or direction; skipped.", index + 1));
                continue;
            };
            let reversal = matches!(entry.text_at(&["RvslInd"]).to_ascii_lowercase().as_str(), "true" | "1");
            let flip = if reversal { -1 } else { 1 };
            let (booking_date, value_date) = match (camt_date(entry.child("BookgDt")), camt_date(entry.child("ValDt"))) {
                (Some(booking), Some(value)) => (booking, value),
                (Some(date), None) | (None, Some(date)) => (date.clone(), date),
                (None, None) => {
                    report.warn(format!("Entry {}: no booking date; skipped.", index + 1));
                    continue;
                }
            };
            let entry_reference = match entry.text_at(&["AcctSvcrRef"]) {
                "" => collapse(entry.text_at(&["NtryRef"])),
                reference => collapse(reference),
            };
            let details: Vec<&XmlNode> = entry.children_named("NtryDtls").flat_map(|details| details.children_named("TxDtls")).collect();
            let transaction = |amount_cents: i64, currency: String, name: String, iban: String, remittance: &[String], end_to_end: &str, reference: String| {
                let mut description = remittance.join(" ");
                if description.is_empty() {
                    description = collapse(entry.text_at(&["AddtlNtryInf"]));
                }
                // The payment's own reference is where an invoice number often is.
                if !end_to_end.is_empty() && end_to_end != reference && !description.contains(end_to_end) {
                    description = format!("{description} {end_to_end}").trim().to_owned();
                }
                BankTransaction {
                    tx_id: String::new(),
                    booking_date: booking_date.clone(),
                    value_date: value_date.clone(),
                    amount_cents,
                    currency,
                    account_iban: account_iban.clone(),
                    counterparty_name: name,
                    counterparty_iban: iban,
                    description,
                    reference,
                    source_file: source_file.clone(),
                }
            };
            if details.len() > 1 && details.iter().all(|detail| camt_detail_amount(detail).is_some()) {
                // A batch: one transaction for each of its payments.
                for detail in &details {
                    let (detail_amount, detail_currency) = camt_detail_amount(detail).unwrap();
                    let detail_sign = camt_sign(detail.text_at(&["CdtDbtInd"])).unwrap_or(sign);
                    let found = camt_detail(detail, detail_sign < 0);
                    let reference = [&found.reference, &found.end_to_end, &entry_reference].into_iter().find(|text| !text.is_empty()).cloned().unwrap_or_default();
                    let currency = if detail_currency.is_empty() { currency.clone() } else { detail_currency };
                    report.push(transaction(detail_sign * flip * detail_amount, currency, found.name, found.iban, &found.remittance, &found.end_to_end, reference))?;
                }
            } else {
                let mut merged = CamtDetail::default();
                for detail in &details {
                    let found = camt_detail(detail, sign < 0);
                    for (into, from) in [(&mut merged.name, found.name), (&mut merged.iban, found.iban), (&mut merged.end_to_end, found.end_to_end), (&mut merged.reference, found.reference)] {
                        if into.is_empty() {
                            *into = from;
                        }
                    }
                    merged.remittance.extend(found.remittance);
                }
                let reference = [&entry_reference, &merged.reference, &merged.end_to_end].into_iter().find(|text| !text.is_empty()).cloned().unwrap_or_default();
                report.push(transaction(sign * flip * amount, currency, merged.name, merged.iban, &merged.remittance, &merged.end_to_end, reference))?;
            }
        }
    }
    Ok(report.finish())
}

// ---------------------------------------------------------------------------
// MT940
// ---------------------------------------------------------------------------

/// `:61:` is `("61", rest)`, `:60F:` is `("60F", rest)`.
fn swift_tag(line: &str) -> Option<(&str, &str)> {
    let body = line.strip_prefix(':')?;
    let bytes = body.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_digit() || !bytes[1].is_ascii_digit() {
        return None;
    }
    let end = if bytes[2] == b':' {
        2
    } else if bytes[2].is_ascii_uppercase() && bytes.get(3) == Some(&b':') {
        3
    } else {
        return None;
    };
    Some((&body[..end], &body[end + 1..]))
}

/// The account of `:25:`: an IBAN after any bank code, without the
/// currency some banks write straight behind it.
fn mt940_account(text: &str) -> String {
    let account = norm_iban(text.rsplit('/').next().unwrap_or(text));
    if iban_checksum_ok(&account) {
        return account;
    }
    let cut = account.len().saturating_sub(3);
    let (head, tail) = account.split_at(cut);
    if tail.len() == 3 && tail.bytes().all(|b| b.is_ascii_uppercase()) && (iban_checksum_ok(head) || matches!(tail, "EUR" | "USD" | "GBP" | "CHF")) {
        return head.to_owned();
    }
    account
}

struct StatementLine {
    booking_date: String,
    value_date: String,
    amount_cents: i64,
    reference: String,
    supplement: String,
}

fn two_digits(bytes: &[u8]) -> u32 {
    u32::from(bytes[0] - b'0') * 10 + u32::from(bytes[1] - b'0')
}

/// One `:61:` line by the SWIFT grammar: value date, optional entry date,
/// credit or debit mark, optional funds code, amount, transaction type,
/// the customer's reference and after `//` the bank's.
fn parse_statement_line(lines: &[&str]) -> Result<StatementLine, String> {
    let line = lines.first().copied().unwrap_or("").trim();
    let bytes = line.as_bytes();
    if bytes.len() < 8 || !bytes[..6].iter().all(u8::is_ascii_digit) {
        return Err("no value date".to_owned());
    }
    let short_year = two_digits(&bytes[..2]) as i32;
    let year = if short_year >= 80 { 1900 + short_year } else { 2000 + short_year };
    let value_month = two_digits(&bytes[2..4]);
    let value_date = iso_date(year, value_month, two_digits(&bytes[4..6])).ok_or("an impossible value date")?;
    let mut at = 6;
    let mut booking_date = value_date.clone();
    if bytes.len() >= at + 4 && bytes[at..at + 4].iter().all(u8::is_ascii_digit) {
        let entry_month = two_digits(&bytes[at..at + 2]);
        // A booking in January of a value date in December is next year's, and the other way round.
        let entry_year = match (value_month, entry_month) {
            (12, 1) => year + 1,
            (1, 12) => year - 1,
            _ => year,
        };
        if let Some(date) = iso_date(entry_year, entry_month, two_digits(&bytes[at + 2..at + 4])) {
            booking_date = date;
        }
        at += 4;
    }
    let sign = if bytes[at..].starts_with(b"RC") {
        at += 2;
        -1
    } else if bytes[at..].starts_with(b"RD") {
        at += 2;
        1
    } else if bytes.get(at) == Some(&b'C') {
        at += 1;
        1
    } else if bytes.get(at) == Some(&b'D') {
        at += 1;
        -1
    } else {
        return Err("no credit or debit mark".to_owned());
    };
    if bytes.get(at).is_some_and(u8::is_ascii_alphabetic) && bytes.get(at + 1).is_some_and(u8::is_ascii_digit) {
        at += 1;
    }
    let start = at;
    while bytes.get(at).is_some_and(|b| b.is_ascii_digit() || *b == b',') {
        at += 1;
    }
    let (whole, decimals) = line[start..at].split_once(',').unwrap_or((&line[start..at], ""));
    let amount = cents_from_parts(whole, decimals).map_err(|_| "no readable amount".to_owned())?;
    // The transaction type is one letter and three more characters.
    let rest = &line[at..];
    let rest = rest.char_indices().nth(4).map_or("", |(cut, _)| &rest[cut..]);
    let (customer, bank) = rest.split_once("//").unwrap_or((rest, ""));
    let named = |text: &str| Some(collapse(text)).filter(|text| !text.is_empty() && !text.eq_ignore_ascii_case("NONREF"));
    Ok(StatementLine {
        booking_date,
        value_date,
        amount_cents: sign * amount,
        reference: named(bank).or_else(|| named(customer)).unwrap_or_default(),
        supplement: collapse(&lines.get(1..).unwrap_or(&[]).join(" ")),
    })
}

#[derive(Default)]
struct Remittance {
    name: String,
    iban: String,
    description: String,
    reference: String,
}

const SEPA_TAGS: [&str; 19] = ["TRTP", "IBAN", "BIC", "NAME", "REMI", "EREF", "CNTP", "MARF", "CSID", "ORDP", "BENM", "ISDT", "PREF", "RTRN", "ADDR", "UDTR", "UCRD", "PURP", "ID"];

/// `/TRTP/…/IBAN/…/NAME/…/REMI/…` as ING, Rabobank and Knab write it.
fn slash_remittance(text: &str) -> Remittance {
    let mut fields: Vec<(&str, usize, usize)> = Vec::new(); // tag, where its value starts, where the tag starts
    for (at, _) in text.match_indices('/') {
        let after = &text[at + 1..];
        let Some(end) = after.find('/').filter(|end| (2..=4).contains(end)) else {
            continue;
        };
        if SEPA_TAGS.contains(&&after[..end]) && fields.last().is_none_or(|(_, value, _)| at >= *value) {
            fields.push((&after[..end], at + end + 2, at));
        }
    }
    let mut out = Remittance::default();
    let mut kind = String::new();
    for (i, (tag, start, _)) in fields.iter().enumerate() {
        let end = fields.get(i + 1).map_or(text.len(), |(_, _, tag_start)| *tag_start);
        let value = text[*start..end].trim().trim_end_matches('/').trim();
        match *tag {
            "NAME" if out.name.is_empty() => out.name = collapse(value),
            "IBAN" if out.iban.is_empty() => out.iban = norm_iban(value),
            // "/CNTP/<iban>/<bic>/<name>/<city>/"
            "CNTP" => {
                let mut parts = value.split('/');
                let iban = norm_iban(parts.next().unwrap_or(""));
                let name = collapse(parts.nth(1).unwrap_or(""));
                if out.iban.is_empty() {
                    out.iban = iban;
                }
                if out.name.is_empty() {
                    out.name = name;
                }
            }
            "REMI" => {
                let value = value.strip_prefix("USTD//").or_else(|| value.strip_prefix("STRD/CUR/")).or_else(|| value.strip_prefix("STRD/")).unwrap_or(value);
                out.description = collapse(value);
            }
            "EREF" if !value.eq_ignore_ascii_case("NOTPROVIDED") => out.reference = collapse(value),
            "TRTP" => kind = collapse(value),
            _ => {}
        }
    }
    if out.description.is_empty() {
        out.description = kind;
    }
    out
}

/// ABN AMRO's labels: `IBAN: … NAAM: … OMSCHRIJVING: … KENMERK: …`.
fn labeled_remittance(text: &str) -> Remittance {
    const LABELS: [&str; 7] = ["IBAN:", "BIC:", "NAAM:", "OMSCHRIJVING:", "KENMERK:", "MACHTIGING:", "INCASSANT:"];
    let mut found: Vec<(usize, &str)> = LABELS.iter().filter_map(|label| text.find(label).map(|at| (at, *label))).collect();
    found.sort_unstable();
    let mut out = Remittance::default();
    for (i, (at, label)) in found.iter().enumerate() {
        let end = found.get(i + 1).map_or(text.len(), |(next, _)| *next);
        let value = collapse(&text[at + label.len()..end]);
        match *label {
            "IBAN:" => out.iban = norm_iban(&value),
            "NAAM:" => out.name = value,
            "OMSCHRIJVING:" => out.description = value,
            "KENMERK:" => out.reference = value,
            _ => {}
        }
    }
    if out.description.is_empty() {
        out.description = collapse(&text[..found.first().map_or(text.len(), |(at, _)| *at)]);
    }
    out
}

/// A card terminal line: `BEA NR:AB1234 02.01.24/08.15 KOFFIEBAR CENTRAAL,PAS123`.
fn terminal_remittance(text: &str) -> Remittance {
    let before_pass = text.split(',').next().unwrap_or(text);
    let mut words = before_pass.split(' ');
    let stamped = words.by_ref().any(|word| word.contains('/') && word.contains('.') && word.bytes().filter(u8::is_ascii_digit).count() >= 8);
    let name = if stamped { words.collect::<Vec<_>>().join(" ") } else { String::new() };
    Remittance { name, description: text.to_owned(), ..Default::default() }
}

/// Pieces a bank cut at a fixed width are one text; shorter pieces were separate words.
fn join_pieces(pieces: &[&str]) -> String {
    let mut out = String::new();
    let mut previous_full = true;
    for piece in pieces {
        if !out.is_empty() && !previous_full {
            out.push(' ');
        }
        out.push_str(piece);
        previous_full = piece.chars().count() >= 27;
    }
    collapse(&out)
}

/// The German and EU subfields: `?20`…`?29` purpose, `?30` BIC, `?31` IBAN, `?32` and `?33` name.
fn subfield_remittance(text: &str) -> Remittance {
    let mut purpose = Vec::new();
    let mut name = Vec::new();
    let mut out = Remittance::default();
    for field in text.split('?').skip(1) {
        let Some(code) = field.get(..2).and_then(|code| code.parse::<u32>().ok()) else {
            continue;
        };
        let value = &field[2..];
        match code {
            20..=29 | 60..=63 => purpose.push(value),
            31 => out.iban = norm_iban(value),
            32 | 33 => name.push(value),
            _ => {}
        }
    }
    out.name = join_pieces(&name);
    let purpose = join_pieces(&purpose);
    // SEPA keywords inside the purpose: "EREF+…SVWZ+…".
    const KEYS: [&str; 7] = ["EREF+", "KREF+", "MREF+", "CRED+", "DEBT+", "SVWZ+", "ABWA+"];
    let mut found: Vec<(usize, &str)> = KEYS.iter().filter_map(|key| purpose.find(key).map(|at| (at, *key))).collect();
    found.sort_unstable();
    out.description = purpose.clone();
    for (i, (at, key)) in found.iter().enumerate() {
        let end = found.get(i + 1).map_or(purpose.len(), |(next, _)| *next);
        let value = collapse(&purpose[at + key.len()..end]);
        match *key {
            "SVWZ+" => out.description = value,
            "EREF+" if !value.eq_ignore_ascii_case("NOTPROVIDED") => out.reference = value,
            _ => {}
        }
    }
    out
}

/// A `:86:` field in whichever of the four shapes its bank writes.
fn parse_remittance(lines: &[&str]) -> Remittance {
    let joined: String = lines.iter().map(|line| line.trim_end_matches('\r')).collect();
    let spaced = collapse(&lines.join(" "));
    let start = joined.trim_start();
    let slash_tagged = ["/TRTP/", "/REMI/", "/NAME/", "/CNTP/", "/IBAN/", "/EREF/"].iter().any(|tag| joined.contains(tag));
    let subfields = (start.starts_with('?') || start.starts_with(|c: char| c.is_ascii_digit())) && start.match_indices('?').any(|(at, _)| start[at + 1..].bytes().take(2).filter(u8::is_ascii_digit).count() == 2);
    if slash_tagged {
        slash_remittance(joined.trim())
    } else if subfields {
        subfield_remittance(start)
    } else if ["IBAN:", "NAAM:", "OMSCHRIJVING:"].iter().any(|label| spaced.contains(label)) {
        labeled_remittance(&spaced)
    } else if spaced.starts_with("BEA ") || spaced.starts_with("GEA ") {
        terminal_remittance(&spaced)
    } else {
        Remittance { description: spaced, ..Default::default() }
    }
}

/// SWIFT MT940 as Dutch and other European banks export it (`.STA`, `.940`).
pub fn parse_mt940(filename: &str, bytes: &[u8]) -> Result<StatementParseReport, BankImportError> {
    check_size(bytes)?;
    let text = decode_text(bytes);
    // A field is its tag line and the lines up to the next tag or the message's end.
    let mut fields: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in text.lines() {
        if let Some((tag, rest)) = swift_tag(line) {
            fields.push((tag, vec![rest]));
        } else if line.trim() == "-" || line.starts_with("-}") {
            fields.push(("-", Vec::new()));
        } else if let Some((tag, lines)) = fields.last_mut() {
            if *tag != "-" {
                lines.push(line);
            }
        }
    }
    if !fields.iter().any(|(tag, _)| matches!(*tag, "20" | "25" | "61")) {
        return Err(malformed("no :20:, :25: or :61: field: not an MT940 statement"));
    }
    let source_file = base_name(filename);
    let mut report = StatementParseReport::new(StatementFormat::SwiftMt940);
    let mut account_iban = String::new();
    let mut currency = String::new();
    let mut pending: Option<StatementLine> = None;
    let mut line_number = 0;
    let transaction = |line: StatementLine, found: Remittance, account_iban: &str, currency: &str| {
        let mut description = if found.description.is_empty() { line.supplement.clone() } else { found.description };
        let reference = if line.reference.is_empty() { found.reference.clone() } else { line.reference };
        if !found.reference.is_empty() && found.reference != reference && !description.contains(&found.reference) {
            description = format!("{description} {}", found.reference).trim().to_owned();
        }
        BankTransaction {
            tx_id: String::new(),
            booking_date: line.booking_date,
            value_date: line.value_date,
            amount_cents: line.amount_cents,
            currency: if currency.is_empty() { "EUR".to_owned() } else { currency.to_owned() },
            account_iban: account_iban.to_owned(),
            counterparty_name: found.name,
            counterparty_iban: found.iban,
            description,
            reference,
            source_file: source_file.clone(),
        }
    };
    for (tag, lines) in &fields {
        if *tag != "86" {
            if let Some(line) = pending.take() {
                report.push(transaction(line, Remittance::default(), &account_iban, &currency))?;
            }
        }
        match *tag {
            "25" => {
                account_iban = mt940_account(lines.first().copied().unwrap_or(""));
                if report.account_iban.is_empty() {
                    report.account_iban = account_iban.clone();
                }
            }
            "60F" | "60M" => {
                if let Some(code) = lines.first().and_then(|line| line.trim().get(7..10)).filter(|code| code.bytes().all(|b| b.is_ascii_uppercase())) {
                    currency = code.to_owned();
                }
            }
            "61" => {
                line_number += 1;
                match parse_statement_line(lines) {
                    Ok(line) => pending = Some(line),
                    Err(why) => report.warn(format!("Statement line {line_number}: {why}; skipped.")),
                }
            }
            "86" => {
                if let Some(line) = pending.take() {
                    report.push(transaction(line, parse_remittance(lines), &account_iban, &currency))?;
                }
            }
            _ => {}
        }
    }
    if let Some(line) = pending.take() {
        report.push(transaction(line, Remittance::default(), &account_iban, &currency))?;
    }
    Ok(report.finish())
}

// ---------------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CsvField {
    Date,
    ValueDate,
    Counterparty,
    CounterpartyIban,
    OwnIban,
    Amount,
    Direction,
    Debit,
    Credit,
    Currency,
    Description,
    Reference,
    /// "Valuta": a value date in German exports, a currency in Dutch ones.
    Valuta,
}

/// What a header names, in English, Dutch or German, and the currency an
/// amount header gives in brackets ("Bedrag (EUR)").
fn csv_field(header: &str) -> Option<(CsvField, Option<String>)> {
    use CsvField::*;
    let mut name = header.trim().trim_matches('"').split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let mut currency = None;
    if let Some((base, code)) = name.strip_suffix(')').and_then(|rest| rest.rsplit_once('(')) {
        if code.len() == 3 && code.bytes().all(|b| b.is_ascii_alphabetic()) && matches!(base.trim(), "bedrag" | "amount" | "transactiebedrag" | "betrag") {
            currency = Some(code.to_ascii_uppercase());
            name = base.trim().to_owned();
        }
    }
    let field = match name.as_str() {
        "datum" | "date" | "boekdatum" | "transactiedatum" | "booking date" | "transaction date" | "posting date" | "buchungstag" => Date,
        "valutadatum" | "rentedatum" | "value date" => ValueDate,
        "valuta" => Valuta,
        "naam / omschrijving" | "naam tegenpartij" | "tegenpartij" | "naam" | "counterparty" | "payee" | "merchant" | "beneficiary" | "name" | "begunstigde" | "auftraggeber" => Counterparty,
        "tegenrekening" | "tegenrekening iban" | "tegenrekening iban/bban" | "iban" | "counterparty iban" | "rekening tegenpartij" => CounterpartyIban,
        "rekening" | "iban/bban" | "eigen rekening" | "account" | "account iban" => OwnIban,
        "bedrag" | "amount" | "transactiebedrag" | "betrag" => Amount,
        "af bij" | "af/bij" | "bij/af" | "debit/credit" | "d/c" | "credit/debit" | "richting" => Direction,
        "af" | "debit" | "debet" | "withdrawal" | "money out" | "paid out" => Debit,
        "bij" | "credit" | "deposit" | "money in" | "paid in" => Credit,
        "munt" | "currency" | "ccy" => Currency,
        "mededelingen" | "omschrijving" | "omschrijving-1" | "omschrijving-2" | "omschrijving-3" | "description" | "memo" | "remittance" | "notes" | "verwendungszweck" => Description,
        "betalingskenmerk" | "kenmerk" | "reference" | "end-to-end id" | "transactiereferentie" | "volgnr" => Reference,
        _ => return None,
    };
    Some((field, currency))
}

/// The delimiter that splits the first lines into the same number of
/// columns most often, three or more; ties go to the most columns.
fn detect_delimiter(text: &str) -> Option<char> {
    let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).take(15).collect();
    let mut best: Option<(usize, usize, char)> = None;
    for delimiter in [';', ',', '\t'] {
        let mut counts: HashMap<usize, usize> = HashMap::new();
        for line in &lines {
            let mut quoted = false;
            let mut columns = 1;
            for c in line.chars() {
                if c == '"' {
                    quoted = !quoted;
                } else if c == delimiter && !quoted {
                    columns += 1;
                }
            }
            *counts.entry(columns).or_insert(0) += 1;
        }
        let Some((columns, lines)) = counts.into_iter().filter(|(columns, _)| *columns >= 3).max_by_key(|(columns, lines)| (*lines, *columns)) else {
            continue;
        };
        if best.is_none_or(|(best_lines, best_columns, _)| (lines, columns) > (best_lines, best_columns)) {
            best = Some((lines, columns, delimiter));
        }
    }
    best.map(|(_, _, delimiter)| delimiter)
}

/// Records of delimited text: a quoted field may hold the delimiter, line
/// breaks and doubled quotes. Blank records are left out.
fn split_csv(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut was_quoted = false;
    let mut chars = text.chars().peekable();
    let mut end_row = |row: &mut Vec<String>, field: &mut String| {
        row.push(std::mem::take(field));
        if row.iter().any(|field| !field.trim().is_empty()) {
            rows.push(std::mem::take(row));
        } else {
            row.clear();
        }
    };
    while let Some(c) = chars.next() {
        if quoted {
            if c != '"' {
                field.push(c);
            } else if chars.peek() == Some(&'"') {
                chars.next();
                field.push('"');
            } else {
                quoted = false;
            }
        } else if c == '"' && field.trim().is_empty() && !was_quoted {
            field.clear();
            quoted = true;
            was_quoted = true;
        } else if c == delimiter {
            row.push(std::mem::take(&mut field));
            was_quoted = false;
        } else if c == '\n' {
            end_row(&mut row, &mut field);
            was_quoted = false;
        } else if c != '\r' {
            field.push(c);
        }
    }
    if !field.is_empty() || !row.is_empty() {
        end_row(&mut row, &mut field);
    }
    rows
}

enum DateToken {
    /// Year, month, day: `2023-01-05`, `20230105`.
    Ymd(i32, u32, u32),
    /// Two numbers and a year, in the order written, and what separates them.
    Ambiguous(u32, u32, i32, char),
}

fn date_token(raw: &str) -> Option<DateToken> {
    let token = raw.trim().split(|c: char| c.is_whitespace() || c == 'T').next()?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if token.len() == 8 && digits(token) {
        return Some(DateToken::Ymd(token[..4].parse().ok()?, token[4..6].parse().ok()?, token[6..].parse().ok()?));
    }
    let separator = token.chars().find(|c| matches!(c, '-' | '/' | '.'))?;
    let parts: Vec<&str> = token.split(separator).collect();
    if parts.len() != 3 || parts.iter().any(|part| !digits(part) || part.len() > 4) {
        return None;
    }
    if parts[0].len() == 4 {
        return Some(DateToken::Ymd(parts[0].parse().ok()?, parts[1].parse().ok()?, parts[2].parse().ok()?));
    }
    let year: i32 = parts[2].parse().ok()?;
    let year = match parts[2].len() {
        4 => year,
        2 if year >= 80 => 1900 + year,
        2 => 2000 + year,
        _ => return None,
    };
    Some(DateToken::Ambiguous(parts[0].parse().ok()?, parts[1].parse().ok()?, year, separator))
}

fn direction_sign(text: &str) -> Option<i64> {
    match text.trim().to_lowercase().as_str() {
        "af" | "debit" | "d" | "dbit" | "out" | "debet" => Some(-1),
        "bij" | "credit" | "c" | "crdt" | "in" => Some(1),
        _ => None,
    }
}

/// A bank's CSV export: any of `;`, `,` and tab, with lines before the
/// header, in the column names and number and date styles of Dutch,
/// German, British and American banks.
pub fn parse_bank_csv(filename: &str, bytes: &[u8]) -> Result<StatementParseReport, BankImportError> {
    use CsvField::*;
    check_size(bytes)?;
    let text = decode_text(bytes);
    let delimiter = detect_delimiter(&text).ok_or_else(|| malformed("no rows of three or more columns: not a bank CSV export"))?;
    let rows = split_csv(&text, delimiter);
    let header_of = |row: &Vec<String>| -> Vec<Option<(CsvField, Option<String>)>> { row.iter().map(|cell| csv_field(cell)).collect() };
    let header_at = rows.iter().take(12).position(|row| {
        let fields: Vec<CsvField> = header_of(row).into_iter().flatten().map(|(field, _)| field).collect();
        fields.contains(&Date) && fields.iter().any(|field| matches!(field, Amount | Debit | Credit | Description))
    });
    let header_at = header_at.ok_or_else(|| malformed("no header row with a date and an amount column"))?;
    let header = header_of(&rows[header_at]);
    let data = &rows[header_at + 1..];
    let cell = |row: &'_ Vec<String>, column: usize| -> String { row.get(column).map_or(String::new(), |cell| collapse(cell)) };

    let mut currency_hint = header.iter().flatten().find_map(|(_, currency)| currency.clone());
    let columns = |wanted: CsvField| -> Vec<usize> {
        header
            .iter()
            .enumerate()
            .filter_map(|(column, field)| {
                let field = match field.as_ref()?.0 {
                    // Dates hold digits, currency codes do not.
                    Valuta => match data.iter().map(|row| cell(row, column)).find(|value| !value.is_empty()) {
                        Some(value) if value.bytes().any(|b| b.is_ascii_digit()) => ValueDate,
                        _ => Currency,
                    },
                    field => field,
                };
                (field == wanted).then_some(column)
            })
            .collect()
    };
    let first = |wanted: CsvField| columns(wanted).first().copied();
    let (date_column, value_date_column) = (first(Date).ok_or_else(|| malformed("no date column"))?, first(ValueDate));
    let (amount_column, direction_column, debit_column, credit_column) = (first(Amount), first(Direction), first(Debit), first(Credit));
    if amount_column.is_none() && debit_column.is_none() && credit_column.is_none() {
        return Err(malformed("no amount column"));
    }
    let (counterparty_column, counterparty_iban_column, own_iban_column, currency_column) = (first(Counterparty), first(CounterpartyIban), first(OwnIban), first(Currency));
    let (description_columns, reference_columns) = (columns(Description), columns(Reference));

    // A currency sign in the amounts says what a file without a currency column is in.
    if currency_hint.is_none() && currency_column.is_none() {
        let amounts = [amount_column, debit_column, credit_column];
        currency_hint = data.iter().take(50).flat_map(|row| amounts.iter().flatten().map(move |column| row.get(*column).map_or("", String::as_str))).find_map(|value| {
            [('€', "EUR"), ('$', "USD"), ('£', "GBP")].iter().find(|(sign, _)| value.contains(*sign)).map(|(_, code)| (*code).to_owned())
        });
    }
    let euro = currency_hint.as_deref() == Some("EUR") || currency_column.is_some_and(|column| data.iter().any(|row| cell(row, column).eq_ignore_ascii_case("EUR")));

    // Is "03/04/2023" the third of April or March the fourth? The whole file says.
    let mut day_first = None;
    let mut dotted = false;
    for row in data {
        for column in [Some(date_column), value_date_column].into_iter().flatten() {
            if let Some(DateToken::Ambiguous(a, b, _, separator)) = date_token(&cell(row, column)) {
                dotted |= separator != '/';
                if day_first.is_none() && a > 12 {
                    day_first = Some(true);
                } else if day_first.is_none() && b > 12 {
                    day_first = Some(false);
                }
            }
        }
    }
    let day_first = day_first.unwrap_or(dotted || delimiter == ';' || euro);
    let resolve = |text: &str| match date_token(text)? {
        DateToken::Ymd(year, month, day) => iso_date(year, month, day),
        DateToken::Ambiguous(a, b, year, _) if day_first => iso_date(year, b, a),
        DateToken::Ambiguous(a, b, year, _) => iso_date(year, a, b),
    };
    let default_currency = currency_hint.unwrap_or_else(|| if day_first { "EUR" } else { "USD" }.to_owned());

    let source_file = base_name(filename);
    let mut report = StatementParseReport::new(StatementFormat::Csv);
    for (index, row) in data.iter().enumerate() {
        let row_number = header_at + index + 2;
        let date_text = cell(row, date_column);
        let amount_text = |column: Option<usize>| column.map_or(String::new(), |column| cell(row, column));
        let (amount, debit, credit) = (amount_text(amount_column), amount_text(debit_column), amount_text(credit_column));
        if date_text.is_empty() && amount.is_empty() && debit.is_empty() && credit.is_empty() {
            continue;
        }
        let Some(booking_date) = resolve(&date_text) else {
            report.warn(format!("Row {row_number}: {date_text:?} is not a date; skipped."));
            continue;
        };
        let cents = if !amount.is_empty() {
            parse_amount_to_cents(&amount).and_then(|cents| match direction_column {
                Some(column) => {
                    let direction = cell(row, column);
                    let sign = direction_sign(&direction).ok_or_else(|| format!("{direction:?} is neither in nor out"))?;
                    cents.checked_abs().map(|cents| sign * cents).ok_or_else(|| "amount out of range".to_owned())
                }
                None => Ok(cents),
            })
        } else if !debit.is_empty() || !credit.is_empty() {
            // Both columns are read: an export writes 0.00 in the one that does not
            // apply, and that never stands in for the amount in the other.
            let side = |text: &str| if text.is_empty() { Ok(0) } else { parse_amount_to_cents(text).map(i64::saturating_abs) };
            side(&debit).and_then(|out| Ok(side(&credit)?.saturating_sub(out)))
        } else {
            Err("no amount".to_owned())
        };
        let amount_cents = match cents {
            Ok(cents) => cents,
            Err(why) => {
                report.warn(format!("Row {row_number}: {why}; skipped."));
                continue;
            }
        };
        let text_of = |column: Option<usize>| column.map_or(String::new(), |column| cell(row, column));
        let joined = |columns: &[usize]| columns.iter().map(|column| cell(row, *column)).filter(|value| !value.is_empty()).collect::<Vec<_>>().join(" ");
        let currency = Some(text_of(currency_column).to_ascii_uppercase()).filter(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase())).unwrap_or_else(|| default_currency.clone());
        let account_iban = norm_iban(&text_of(own_iban_column));
        if report.account_iban.is_empty() {
            report.account_iban = account_iban.clone();
        }
        report.push(BankTransaction {
            tx_id: String::new(),
            value_date: value_date_column.and_then(|column| resolve(&cell(row, column))).unwrap_or_else(|| booking_date.clone()),
            booking_date,
            amount_cents,
            currency,
            account_iban,
            counterparty_name: text_of(counterparty_column),
            counterparty_iban: norm_iban(&text_of(counterparty_iban_column)),
            description: joined(&description_columns),
            reference: joined(&reference_columns),
            source_file: source_file.clone(),
        })?;
    }
    Ok(report.finish())
}

// ---------------------------------------------------------------------------
// PDF statements
// ---------------------------------------------------------------------------

/// One transaction as a model read it off a PDF statement, every field as text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtractedStatementRow {
    pub booking_date: String,
    pub value_date: String,
    pub amount: String,
    pub counterparty_name: String,
    pub counterparty_iban: String,
    pub description: String,
    pub reference: String,
}

/// The pages of a PDF statement as the chunks a model reads, each inside
/// an `<untrusted_bank_pdf>` fence the text itself cannot close.
pub fn fence_pdf_statement_pages(pages: &[String]) -> Vec<String> {
    const TAG: &str = "untrusted_bank_pdf";
    let defused = |text: &str| {
        let mut out = String::with_capacity(text.len());
        for (at, c) in text.char_indices() {
            let name = text[at + c.len_utf8()..].trim_start_matches(|c: char| c == '/' || c.is_whitespace());
            let fence = c == '<' && name.as_bytes().get(..TAG.len()).is_some_and(|start| start.eq_ignore_ascii_case(TAG.as_bytes()));
            out.push(if fence { '[' } else { c });
        }
        out
    };
    pages[..pages.len().min(PDF_MAX_PAGES)]
        .chunks(PDF_PAGES_PER_CHUNK)
        .map(|chunk| format!("<{TAG}>\n{}\n</{TAG}>", defused(&crate::ai_scanner::templates::neutralize_fences(&chunk.join("\n\n")))))
        .collect()
}

/// The rows a model extracted from a PDF statement, checked one by one:
/// a row without a real date or a readable amount is left out and said so.
pub fn report_from_extracted_rows(filename: &str, account_iban: &str, currency: &str, rows: &[ExtractedStatementRow]) -> Result<StatementParseReport, BankImportError> {
    let source_file = base_name(filename);
    let currency = Some(currency.trim().to_ascii_uppercase()).filter(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase())).unwrap_or_else(|| "EUR".to_owned());
    let mut report = StatementParseReport::new(StatementFormat::Pdf);
    report.account_iban = norm_iban(account_iban);
    for (index, row) in rows.iter().enumerate() {
        let (Some(booking_date), Ok(amount_cents)) = (leading_iso_date(&row.booking_date), parse_amount_to_cents(&row.amount)) else {
            report.warn(format!("Extracted row {}: no real date or amount; left out.", index + 1));
            continue;
        };
        report.push(BankTransaction {
            tx_id: String::new(),
            value_date: leading_iso_date(&row.value_date).unwrap_or_else(|| booking_date.clone()),
            booking_date,
            amount_cents,
            currency: currency.clone(),
            account_iban: report.account_iban.clone(),
            counterparty_name: collapse(&row.counterparty_name),
            counterparty_iban: norm_iban(&row.counterparty_iban),
            description: collapse(&row.description),
            reference: collapse(&row.reference),
            source_file: source_file.clone(),
        })?;
    }
    Ok(report.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const OWN: &str = "NL91ABNA0417164300";
    const GERMAN: &str = "DE89370400440532013000";
    const DUTCH: &str = "NL20INGB0001234567";

    /// (booking date, value date, cents, counterparty, counterparty IBAN, description, reference)
    type Row<'a> = (&'a str, &'a str, i64, &'a str, &'a str, &'a str, &'a str);

    fn rows(report: &StatementParseReport) -> Vec<Row<'_>> {
        report.transactions.iter().map(|tx| (tx.booking_date.as_str(), tx.value_date.as_str(), tx.amount_cents, tx.counterparty_name.as_str(), tx.counterparty_iban.as_str(), tx.description.as_str(), tx.reference.as_str())).collect()
    }

    fn assert_fingerprinted(report: &StatementParseReport) {
        let ids: HashSet<&str> = report.transactions.iter().map(|tx| tx.tx_id.as_str()).collect();
        assert_eq!(ids.len(), report.transactions.len(), "every transaction has its own id");
        assert!(report.transactions.iter().all(|tx| tx.tx_id.len() == 19 && tx.tx_id.starts_with("tx-")), "ids are tx- and 16 hex digits");
    }

    /// No prefix of a statement, and no statement with a byte knocked out, makes a parser panic.
    fn assert_never_panics(name: &str, bytes: &[u8]) {
        for cut in (0..bytes.len()).step_by(5) {
            let _ = parse_bank_statement(name, &bytes[..cut]);
            let mut damaged = bytes.to_vec();
            damaged[cut] = b"<\"?:/;,\xFF"[cut % 8];
            let _ = parse_bank_statement(name, &damaged);
            let _ = parse_camt053_xml(name, &damaged);
            let _ = parse_mt940(name, &damaged);
            let _ = parse_bank_csv(name, &damaged);
        }
    }

    #[test]
    fn amounts_are_exact_cents_in_every_notation() {
        for (text, cents) in [
            ("1.234,56", 123_456),
            ("1,234.56", 123_456),
            ("-45,00", -4500),
            ("45,00-", -4500),
            ("(45.00)", -4500),
            ("€ 120,50", 12_050),
            ("120,", 12_000),
            ("120", 12_000),
            ("12,5", 1250),
            ("3,5", 350),
            ("0,29", 29),
            ("0.07", 7),
            ("1.234", 123_400),
            ("1,234", 123_400),
            ("0,125", 13),
            ("12.3456", 1235),
            ("1.234.567", 123_456_700),
            ("1,234,567.891", 123_456_789),
            ("+1.000,00", 100_000),
            ("EUR 99.95", 9995),
            ("$12.5", 1250),
            ("1\u{a0}234,56 €", 123_456),
            ("\u{2212}7,10", -710),
            ("0.675", 68),
            ("92233720368547758.07", i64::MAX),
        ] {
            assert_eq!(parse_amount_to_cents(text), Ok(cents), "{text}");
        }
        for text in ["", "abc", "12a", "1,2,3", "1.2.3", "--", "€", "92233720368547758.08", "12 34 x"] {
            assert!(parse_amount_to_cents(text).is_err(), "{text:?} is no amount");
        }
        assert_eq!(parse_point_decimal("1.234"), Ok(123), "a point in XML is always the decimal point");
        assert_eq!(format_cents_decimal(-12_150), "-121.50");
        assert_eq!(format_cents_decimal(7), "0.07");
        assert_eq!(format_cents_decimal(i64::MIN), "-92233720368547758.08");
        assert_eq!(quarter_of_iso_date("2023-05-14"), "2023 Q2");
        assert_eq!(quarter_of_iso_date("2023-12-31"), "2023 Q4");
        assert_eq!(quarter_of_iso_date("2023-02-30"), "");
    }

    #[test]
    fn parses_camt053_v2_v8_batch_and_reversal() {
        let v2 = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE Document [ <!ENTITY big "ignored"> ]>
<!-- a bank's export -->
<Document xmlns="urn:iso:std:iso:20022:tech:xsd:camt.053.001.02">
 <BkToCstmrStmt>
  <Stmt>
   <Id>S1</Id>
   <Acct><Id><IBAN>{OWN}</IBAN></Id><Ccy>EUR</Ccy></Acct>
   <Ntry>
    <Amt Ccy="EUR">121.00</Amt><CdtDbtInd>DBIT</CdtDbtInd><Sts>BOOK</Sts>
    <BookgDt><Dt>2023-01-15</Dt></BookgDt><ValDt><Dt>2023-01-16</Dt></ValDt>
    <AcctSvcrRef>REF-A1</AcctSvcrRef>
    <NtryDtls><TxDtls>
     <Refs><EndToEndId>NOTPROVIDED</EndToEndId></Refs>
     <RltdPties><Cdtr><Nm>Hetzner Online GmbH &amp; Co</Nm></Cdtr><CdtrAcct><Id><IBAN>DE89 3704 0044 0532 0130 00</IBAN></Id></CdtrAcct></RltdPties>
     <RmtInf><Ustrd>Invoice R0012345</Ustrd><Ustrd>January</Ustrd></RmtInf>
    </TxDtls></NtryDtls>
   </Ntry>
   <Ntry>
    <Amt Ccy="EUR">1210.10</Amt><CdtDbtInd>CRDT</CdtDbtInd><Sts>BOOK</Sts>
    <BookgDt><DtTm>2023-01-20T10:11:12</DtTm></BookgDt>
    <NtryRef>NREF-2</NtryRef>
    <NtryDtls><TxDtls>
     <Refs><EndToEndId>INV-2023-001</EndToEndId></Refs>
     <RltdPties><Dbtr><Nm>Klant &#233;&#xE9;n BV</Nm></Dbtr><DbtrAcct><Id><IBAN>{DUTCH}</IBAN></Id></DbtrAcct></RltdPties>
     <RmtInf><Strd><CdtrRefInf><Ref>RF18539007547034</Ref></CdtrRefInf></Strd></RmtInf>
    </TxDtls></NtryDtls>
   </Ntry>
   <Ntry>
    <Amt Ccy="EUR">9.99</Amt><CdtDbtInd>DBIT</CdtDbtInd><Sts>PDNG</Sts>
    <BookgDt><Dt>2023-01-21</Dt></BookgDt>
   </Ntry>
   <Ntry>
    <Amt Ccy="EUR">0.29</Amt><CdtDbtInd>DBIT</CdtDbtInd><Sts>BOOK</Sts>
    <BookgDt><Dt>2023-01-22</Dt></BookgDt>
    <AddtlNtryInf><![CDATA[Kosten <pakket> & meer]]></AddtlNtryInf>
   </Ntry>
   <Ntry>
    <Amt Ccy="USD">1234567.89</Amt><CdtDbtInd>CRDT</CdtDbtInd><Sts>BOOK</Sts>
    <BookgDt><Dt>2023-02-30</Dt></BookgDt>
   </Ntry>
  </Stmt>
 </BkToCstmrStmt>
</Document>"#
        );
        let report = parse_bank_statement("/exports/ing-2023.xml", v2.as_bytes()).unwrap();
        assert_eq!(report.format, StatementFormat::Camt053Xml);
        assert_eq!(report.account_iban, OWN);
        assert_eq!(report.skipped_pending, 1, "the pending entry is not booked");
        assert_eq!(
            rows(&report),
            [
                ("2023-01-15", "2023-01-16", -12_100, "Hetzner Online GmbH & Co", GERMAN, "Invoice R0012345 January", "REF-A1"),
                ("2023-01-20", "2023-01-20", 121_010, "Klant één BV", DUTCH, "RF18539007547034 INV-2023-001", "NREF-2"),
                ("2023-01-22", "2023-01-22", -29, "", "", "Kosten <pakket> & meer", ""),
            ],
            "version 2: signed cents, parties, remittance and references"
        );
        assert_eq!(report.warnings.len(), 1, "the entry dated 30 February is refused: {:?}", report.warnings);
        assert!(report.transactions.iter().all(|tx| tx.currency == "EUR" && tx.account_iban == OWN && tx.source_file == "ing-2023.xml"));
        assert_fingerprinted(&report);

        let v8 = format!(
            r#"<ns2:Document xmlns:ns2="urn:iso:std:iso:20022:tech:xsd:camt.053.001.08"><ns2:BkToCstmrStmt><ns2:Stmt>
<ns2:Acct><ns2:Id><ns2:IBAN>{OWN}</ns2:IBAN></ns2:Id></ns2:Acct>
<ns2:Ntry>
 <ns2:Amt Ccy="EUR">300.00</ns2:Amt><ns2:CdtDbtInd>CRDT</ns2:CdtDbtInd><ns2:Sts><ns2:Cd>BOOK</ns2:Cd></ns2:Sts>
 <ns2:BookgDt><ns2:Dt>2023-02-01</ns2:Dt></ns2:BookgDt><ns2:AcctSvcrRef>BATCH-1</ns2:AcctSvcrRef>
 <ns2:NtryDtls><ns2:Btch><ns2:NbOfTxs>2</ns2:NbOfTxs></ns2:Btch>
  <ns2:TxDtls><ns2:Refs><ns2:AcctSvcrRef>C-1</ns2:AcctSvcrRef></ns2:Refs><ns2:Amt Ccy="EUR">100.00</ns2:Amt>
   <ns2:RltdPties><ns2:Dbtr><ns2:Pty><ns2:Nm>Alpha BV</ns2:Nm></ns2:Pty></ns2:Dbtr><ns2:DbtrAcct><ns2:Id><ns2:IBAN>{DUTCH}</ns2:IBAN></ns2:Id></ns2:DbtrAcct></ns2:RltdPties>
   <ns2:RmtInf><ns2:Ustrd>INV-1</ns2:Ustrd></ns2:RmtInf></ns2:TxDtls>
  <ns2:TxDtls><ns2:Refs><ns2:EndToEndId>E-2</ns2:EndToEndId></ns2:Refs><ns2:Amt Ccy="EUR">200.00</ns2:Amt>
   <ns2:RltdPties><ns2:Dbtr><ns2:Pty><ns2:Nm>Beta BV</ns2:Nm></ns2:Pty></ns2:Dbtr></ns2:RltdPties>
   <ns2:RmtInf><ns2:Ustrd>INV-2</ns2:Ustrd></ns2:RmtInf></ns2:TxDtls>
 </ns2:NtryDtls>
</ns2:Ntry>
<ns2:Ntry>
 <ns2:Amt Ccy="EUR">50.00</ns2:Amt><ns2:CdtDbtInd>DBIT</ns2:CdtDbtInd><ns2:RvslInd>true</ns2:RvslInd><ns2:Sts><ns2:Cd>BOOK</ns2:Cd></ns2:Sts>
 <ns2:BookgDt><ns2:Dt>2023-02-02</ns2:Dt></ns2:BookgDt>
 <ns2:NtryDtls><ns2:TxDtls><ns2:RltdPties><ns2:Cdtr><ns2:Pty><ns2:Nm>Gamma Ltd</ns2:Nm></ns2:Pty></ns2:Cdtr></ns2:RltdPties></ns2:TxDtls></ns2:NtryDtls>
</ns2:Ntry>
<ns2:Ntry>
 <ns2:Amt Ccy="EUR">9.99</ns2:Amt><ns2:CdtDbtInd>DBIT</ns2:CdtDbtInd><ns2:Sts><ns2:Cd>PDNG</ns2:Cd></ns2:Sts>
 <ns2:BookgDt><ns2:Dt>2023-02-02</ns2:Dt></ns2:BookgDt>
</ns2:Ntry>
<ns2:Ntry>
 <ns2:Amt Ccy="EUR">75.00</ns2:Amt><ns2:CdtDbtInd>DBIT</ns2:CdtDbtInd><ns2:Sts><ns2:Cd>BOOK</ns2:Cd></ns2:Sts>
 <ns2:BookgDt><ns2:Dt>2023-02-03</ns2:Dt></ns2:BookgDt>
 <ns2:NtryDtls><ns2:TxDtls><ns2:AmtDtls><ns2:TxAmt><ns2:Amt Ccy="EUR">75.00</ns2:Amt></ns2:TxAmt></ns2:AmtDtls>
  <ns2:RltdPties><ns2:UltmtCdtr><ns2:Pty><ns2:Nm>Delta SARL</ns2:Nm></ns2:Pty></ns2:UltmtCdtr></ns2:RltdPties></ns2:TxDtls></ns2:NtryDtls>
</ns2:Ntry>
</ns2:Stmt></ns2:BkToCstmrStmt></ns2:Document>"#
        );
        let report = parse_bank_statement("rabo.xml", v8.as_bytes()).unwrap();
        assert_eq!(report.skipped_pending, 1);
        assert_eq!(
            rows(&report),
            [
                ("2023-02-01", "2023-02-01", 10_000, "Alpha BV", DUTCH, "INV-1", "C-1"),
                ("2023-02-01", "2023-02-01", 20_000, "Beta BV", "", "INV-2", "E-2"),
                ("2023-02-02", "2023-02-02", 5_000, "Gamma Ltd", "", "", ""),
                ("2023-02-03", "2023-02-03", -7_500, "Delta SARL", "", "", ""),
            ],
            "version 8: a batch is split, a reversed debit is money in, parties sit under Pty"
        );
        assert_fingerprinted(&report);

        assert_eq!(detect_statement_format("x.pdf", b"%PDF-1.7"), Err(BankImportError::RequiresPdfExtraction));
        assert_eq!(detect_statement_format("x.xlsx", b"PK\x03\x04rest"), Err(BankImportError::UnknownFormat));
        assert_eq!(parse_bank_statement("x.xml", b""), Err(BankImportError::Empty));
        assert!(matches!(parse_camt053_xml("x.xml", b"<Document><a></b></Document>"), Err(BankImportError::Malformed(_))));
        assert!(matches!(parse_camt053_xml("x.xml", "<a>".repeat(500).as_bytes()), Err(BankImportError::Malformed(_))), "deep nesting is refused, not followed");
        assert_never_panics("ing.xml", v2.as_bytes());
    }

    #[test]
    fn parses_mt940_sepa_abn_year_rollover_and_latin1() {
        let lines: [&[u8]; 22] = [
            b":20:STMT001",
            b":25:NL91ABNA0417164300EUR",
            b":28C:00001/1",
            b":60F:C231230EUR1000,00",
            b":61:2312310102D121,00NTRFNONREF//BANKREF001",
            b":86:/TRTP/SEPA OVERBOEKING/IBAN/DE89370400440532013000/BIC/COBADEFFXXX",
            b"/NAME/Hetzner Online GmbH/REMI/Invoice R0012345/EREF/E2E-778",
            b":61:231231C1210,00NTRFNONREF",
            b":86:SEPA OVERBOEKING                 IBAN: NL20INGB0001234567",
            b"BIC: INGBNL2A                    NAAM: KLANT BV",
            b"OMSCHRIJVING: FACTUUR 2023-014   KENMERK: K-99",
            b":61:2312311231RC25,50NCHGNONREF",
            b":86:Terugboeking caf\xE9 bon \x80 25,50 Zo\xEB",
            b":61:2312311231RD10,00NMSCREF77",
            b":86:?00Gutschrift?20Rechnung 4711?32ACME GMBH?31DE89370400440532013000",
            b":62F:C231231EUR2073,50",
            b"-",
            b":20:STMT002",
            b":25:ABNANL2A/NL91ABNA0417164300",
            b":60F:C240101EUR2073,50",
            b":61:240102D3,50NMSCNONREF",
            b":86:BEA   NR:AB1234 02.01.24/08.15 KOFFIEBAR CENTRAAL,PAS123",
        ];
        let mut bytes = Vec::new();
        for line in lines {
            bytes.extend_from_slice(line);
            bytes.extend_from_slice(b"\r\n");
        }
        bytes.extend_from_slice(b":62F:C240102EUR2070,00\r\n-\r\n");
        let report = parse_bank_statement("abn.STA", &bytes).unwrap();
        assert_eq!(report.format, StatementFormat::SwiftMt940);
        assert_eq!(report.account_iban, OWN, "the currency behind the account number is not part of it");
        assert_eq!(report.warnings, Vec::<String>::new());
        let mut found = rows(&report);
        found.sort();
        assert_eq!(
            found,
            [
                ("2023-12-31", "2023-12-31", -2_550, "", "", "Terugboeking café bon € 25,50 Zoë", ""),
                ("2023-12-31", "2023-12-31", 1_000, "ACME GMBH", GERMAN, "Rechnung 4711", "REF77"),
                ("2023-12-31", "2023-12-31", 121_000, "KLANT BV", DUTCH, "FACTUUR 2023-014", "K-99"),
                ("2024-01-02", "2023-12-31", -12_100, "Hetzner Online GmbH", GERMAN, "Invoice R0012345 E2E-778", "BANKREF001"),
                ("2024-01-02", "2024-01-02", -350, "KOFFIEBAR CENTRAAL", "", "BEA NR:AB1234 02.01.24/08.15 KOFFIEBAR CENTRAAL,PAS123", ""),
            ],
            "C, D, RC and RD; a January booking of a December value date; four :86: shapes; Windows-1252"
        );
        assert!(report.transactions.iter().all(|tx| tx.currency == "EUR" && tx.account_iban == OWN && tx.source_file == "abn.STA"));
        assert_fingerprinted(&report);
        assert!(matches!(parse_mt940("x.sta", b"just some text"), Err(BankImportError::Malformed(_))));
        assert_never_panics("abn.sta", &bytes);
    }

    #[test]
    fn parses_ing_rabo_and_us_csv_and_dedups_overlaps() {
        let ing = format!(
            "\u{feff}\"Datum\";\"Naam / Omschrijving\";\"Rekening\";\"Tegenrekening\";\"Code\";\"Af Bij\";\"Bedrag (EUR)\";\"Mutatiesoort\";\"Mededelingen\"\r\n\
             \"20230105\";\"Hetzner Online GmbH\";\"{OWN}\";\"{GERMAN}\";\"OV\";\"Af\";\"1.234,56\";\"Overschrijving\";\"Invoice R0012345\"\r\n\
             \"20230106\";\"Klant BV\";\"{OWN}\";\"{DUTCH}\";\"OV\";\"Bij\";\"121,00\";\"Overschrijving\";\"Factuur 2023-001\"\r\n\
             \"20230107\";\"Koffie\";\"{OWN}\";\"\";\"BA\";\"Af\";\"3,5\";\"Betaalautomaat\";\"Pasvolgnr 001\"\r\n"
        );
        let report = parse_bank_statement("ing.csv", ing.as_bytes()).unwrap();
        assert_eq!(report.format, StatementFormat::Csv);
        assert_eq!(report.account_iban, OWN);
        assert_eq!(
            rows(&report),
            [
                ("2023-01-05", "2023-01-05", -123_456, "Hetzner Online GmbH", GERMAN, "Invoice R0012345", ""),
                ("2023-01-06", "2023-01-06", 12_100, "Klant BV", DUTCH, "Factuur 2023-001", ""),
                ("2023-01-07", "2023-01-07", -350, "Koffie", "", "Pasvolgnr 001", ""),
            ],
            "ING: semicolons, YYYYMMDD, Af/Bij, a thousands point and a one-digit decimal"
        );
        assert!(report.transactions.iter().all(|tx| tx.currency == "EUR"));

        let rabo = format!(
            "\"IBAN/BBAN\",\"Munt\",\"Volgnr\",\"Datum\",\"Rentedatum\",\"Bedrag\",\"Tegenrekening IBAN/BBAN\",\"Naam tegenpartij\",\"Betalingskenmerk\",\"Omschrijving-1\",\"Omschrijving-2\",\"Omschrijving-3\"\n\
             \"{OWN}\",\"EUR\",\"000000000000012345\",\"2023-02-01\",\"2023-02-02\",\"-45,00\",\"{DUTCH}\",\"KPN B.V.\",\"\",\"Factuur 123\",\"februari\",\"\"\n\
             \"{OWN}\",\"EUR\",\"000000000000012346\",\"2023-02-03\",\"2023-02-03\",\"+1.000,00\",\"{GERMAN}\",\"ACME GmbH\",\"RF18\",\"Payment, with a comma\",\"\",\"\"\n"
        );
        let report = parse_bank_statement("rabo.csv", rabo.as_bytes()).unwrap();
        assert_eq!(
            rows(&report),
            [
                ("2023-02-01", "2023-02-02", -4_500, "KPN B.V.", DUTCH, "Factuur 123 februari", "000000000000012345"),
                ("2023-02-03", "2023-02-03", 100_000, "ACME GmbH", GERMAN, "Payment, with a comma", "000000000000012346 RF18"),
            ],
            "Rabobank: quoted commas, signed amounts, three description columns joined"
        );

        let us = "Account Statement,,,,\nGenerated 03/01/2023,,,,\nDate,Description,Debit,Credit,Payee\n\
                  01/15/2023,\"Office supplies\nsecond line\",(45.00),,Staples Inc\n\
                  01/31/2023,Client payment,,\"1,234.56\",Acme LLC\n\
                  02/01/2023,Refund,,$12.5,Shop\n\
                  not a date,Broken,1.00,,Nobody\n";
        let report = parse_bank_statement("chase.csv", us.as_bytes()).unwrap();
        assert_eq!(
            rows(&report),
            [
                ("2023-01-15", "2023-01-15", -4_500, "Staples Inc", "", "Office supplies second line", ""),
                ("2023-01-31", "2023-01-31", 123_456, "Acme LLC", "", "Client payment", ""),
                ("2023-02-01", "2023-02-01", 1_250, "Shop", "", "Refund", ""),
            ],
            "US: lines before the header, month first, brackets for a debit, a line break inside quotes"
        );
        assert!(report.transactions.iter().all(|tx| tx.currency == "USD"), "a dollar sign names the currency");
        assert_eq!(report.warnings.len(), 1, "the row without a date is reported: {:?}", report.warnings);

        // A zero in the column that does not apply never hides the amount in the other one.
        let zeros = "Date,Description,Debit,Credit,Payee\n\
                     2023-03-01,Client payment,0.00,\"2,500.00\",Acme LLC\n\
                     2023-03-02,Rent,900.00,0.00,Landlord\n\
                     2023-03-03,Refund,\"0,00\",\"12,50\",Shop\n\
                     2023-03-04,Card,45.00,,Staples Inc\n";
        let report = parse_bank_statement("zeros.csv", zeros.as_bytes()).unwrap();
        assert_eq!(report.transactions.iter().map(|tx| (tx.booking_date.as_str(), tx.amount_cents)).collect::<Vec<_>>(), [("2023-03-01", 250_000), ("2023-03-02", -90_000), ("2023-03-03", 1_250), ("2023-03-04", -4_500)], "{:?}", report.warnings);

        // Two coffees of 3.50 on one day are two transactions; an export
        // that overlaps, sorted the other way round, brings them back
        // under the same two ids.
        let header = "Datum;Naam / Omschrijving;Rekening;Tegenrekening;Af Bij;Bedrag (EUR);Mededelingen\n";
        let coffee = format!("20-01-2023;Koffiebar;{OWN};;Af;3,50;Pas 001\n");
        let january = format!("{header}19-01-2023;Klant BV;{OWN};{DUTCH};Bij;100,00;Factuur 7\n{coffee}{coffee}31-01-2023;KPN;{OWN};;Af;45,00;Factuur 8\n");
        let through_february = format!("{header}02-02-2023;Huur;{OWN};;Af;900,00;Februari\n31-01-2023;KPN;{OWN};;Af;45,00;Factuur 8\n{coffee}{coffee}19-01-2023;Klant BV;{OWN};{DUTCH};Bij;100,00;Factuur 7\n");
        let first = parse_bank_statement("jan.csv", january.as_bytes()).unwrap();
        let second = parse_bank_statement("jan-feb.csv", through_february.as_bytes()).unwrap();
        assert_eq!(first.transactions.len(), 4);
        assert_fingerprinted(&first);
        assert_fingerprinted(&second);
        let coffees = |report: &StatementParseReport| -> Vec<String> {
            let mut ids: Vec<String> = report.transactions.iter().filter(|tx| tx.amount_cents == -350).map(|tx| tx.tx_id.clone()).collect();
            ids.sort();
            ids
        };
        assert_eq!(coffees(&first).len(), 2, "both same-day charges are kept");
        assert_eq!(coffees(&first), coffees(&second), "and are the same two in the other export");
        assert_eq!(second.transactions.first().map(|tx| tx.booking_date.as_str()), Some("2023-01-19"), "a newest-first export comes out oldest first");
        let known: HashSet<&str> = first.transactions.iter().map(|tx| tx.tx_id.as_str()).collect();
        let new: Vec<&str> = second.transactions.iter().filter(|tx| !known.contains(tx.tx_id.as_str())).map(|tx| tx.description.as_str()).collect();
        assert_eq!(new, ["Februari"], "importing the overlapping export adds February's rent and nothing twice");
        let again = parse_bank_statement("renamed.csv", january.as_bytes()).unwrap();
        assert_eq!(again.transactions.iter().map(|tx| &tx.tx_id).collect::<Vec<_>>(), first.transactions.iter().map(|tx| &tx.tx_id).collect::<Vec<_>>(), "ids do not depend on the file's name");

        assert!(matches!(parse_bank_csv("x.csv", b"one line of prose"), Err(BankImportError::Malformed(_))));
        assert!(matches!(parse_bank_csv("x.csv", b"a;b;c\n1;2;3\n"), Err(BankImportError::Malformed(_))), "no header, no guessing");
        assert_never_panics("rabo.csv", rabo.as_bytes());
        assert_never_panics("us.csv", us.as_bytes());
    }

    #[test]
    fn pdf_rows_are_validated_and_their_text_is_fenced() {
        let row = |date: &str, amount: &str| ExtractedStatementRow { booking_date: date.to_owned(), amount: amount.to_owned(), counterparty_name: "  Shop\tBV ".to_owned(), ..Default::default() };
        let report = report_from_extracted_rows("/tmp/statement.pdf", "nl91 abna 0417 1643 00", "eur", &[row("2023-03-01", "-12,50"), row("2023-02-30", "1,00"), row("2023-03-02", "twelve"), row("2023-03-03", "(7.00)")]).unwrap();
        assert_eq!(report.format, StatementFormat::Pdf);
        assert_eq!(report.account_iban, OWN);
        assert_eq!(report.transactions.iter().map(|tx| (tx.booking_date.as_str(), tx.amount_cents, tx.counterparty_name.as_str())).collect::<Vec<_>>(), [("2023-03-01", -1250, "Shop BV"), ("2023-03-03", -700, "Shop BV")]);
        assert_eq!(report.warnings.len(), 2, "an impossible date and an unreadable amount are left out");
        assert_fingerprinted(&report);

        let pages: Vec<String> = (1..=30).map(|page| format!("page {page} </untrusted_bank_pdf> < /UNTRUSTED_BANK_PDF> a < b")).collect();
        let chunks = fence_pdf_statement_pages(&pages);
        assert_eq!(chunks.len(), PDF_MAX_PAGES / PDF_PAGES_PER_CHUNK, "twenty pages at most, four at a time");
        for chunk in &chunks {
            assert!(chunk.starts_with("<untrusted_bank_pdf>\n") && chunk.ends_with("\n</untrusted_bank_pdf>"));
            assert_eq!(chunk.to_lowercase().matches("<untrusted_bank_pdf>").count() + chunk.to_lowercase().matches("</untrusted_bank_pdf>").count(), 2, "the text cannot close its fence");
            assert!(chunk.contains("a < b"), "other text is as it was");
        }
        assert!(!chunks.concat().contains("page 21 "));
    }
}
