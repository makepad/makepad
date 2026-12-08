//! The bookkeeping workbook: bank transactions, sales and expense
//! invoices, a quarterly VAT summary and a hidden record of where every
//! row came from.
//!
//! Every total on the summary sheet is a formula over the three data
//! sheets, so the file computes the same in any spreadsheet program and a
//! person can follow each figure back to its rows. The data sheets are
//! append-only here: a row keeps its number, which is what the hidden
//! `_MailLinks` sheet and the invoice sheets' `Bank Tx ID` refer to.
//!
//! Each import and each classification is one `transact_multi` step: one
//! undo takes all of it back, on every sheet, summary included.
//!
//! The summary works on the payment-date basis (the Dutch *kasstelsel*):
//! a sale or a purchase counts in the quarter its bank row is dated, not
//! the quarter its invoice is. The reconciliation rows follow it: an
//! invoice of March paid in April settles April's bank money.

use super::{
    bank_import::{format_cents_decimal, parse_point_decimal, quarter_of_iso_date, BankTransaction},
    infer_vat_category_from_invoice, is_eu_country_excluding_nl, is_valid_eu_vat_id_format, normalize_country_code, normalize_vat_id, AuditReadiness, BookkeepingLink, ImportSummary, InvoiceKind, MatchStatus,
    VatCategory,
};
use crate::ai_scanner::workbook_bridge::{gmail_url, text_input, TOTAL_LABEL};
use makepad_app_sheets::{
    formula::{col_letters, Value},
    sheet::{CellFormat, CellHyperlink, NumFormat, Pos, Sheet, Workbook},
    xlsx::{self, WorkbookMeta},
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

pub const SHEET_BANK: &str = "Bank Transactions";
pub const SHEET_SALES: &str = "Money In (Sales)";
pub const SHEET_EXPENSES: &str = "Money Out (Expenses)";
pub const SHEET_VAT: &str = "Quarterly VAT Summary";
pub const SHEET_LINKS: &str = "_MailLinks";

/// The values of an invoice row's `Paid Status`.
pub const PAID_UNPAID: &str = "Unpaid";
pub const PAID_AUTO_MATCHED: &str = "Auto-Matched";
pub const PAID_PAID: &str = "Paid";
pub const PAID_PARTIAL: &str = "Partial";
pub const PAID_CREDIT_NOTE: &str = "Credit Note";

/// The summary's formulas reach this many rows at first, and this many more each time the data nears their end.
const FORMULA_ROWS_STEP: usize = 500;
const FORMULA_ROWS_MARGIN: usize = 50;
const MAX_CELL_CHARS: usize = 2_000;
/// Spreadsheet programs refuse a text literal in a formula past 255 characters.
const MAX_LITERAL_CHARS: usize = 200;
const MAX_LITERAL_WRITTEN: usize = 250;
const MAX_ROW_WARNINGS: usize = 50;

pub const BANK_HEADERS: [&str; 18] =
    ["Date", "Quarter", "Direction", "Counterparty", "IBAN", "Description", "Amount", "Currency", "Match Status", "Invoice #", "VAT Category", "Net Amount", "VAT Amount", "Country", "VAT ID", "Email", "Attachment", "Notes"];
pub const SALES_HEADERS: [&str; 17] =
    ["Date", "Quarter", "Customer", "Country", "VAT ID", "Invoice #", "VAT Category", "Net", "VAT Rate", "VAT", "Total", "Currency", "Paid Status", "Bank Tx ID", "Email", "Attachment", "Notes"];
pub const EXPENSES_HEADERS: [&str; 17] =
    ["Date", "Quarter", "Vendor", "Country", "VAT ID", "Invoice #", "VAT Category", "Net", "VAT Rate", "VAT", "Total", "Currency", "Paid Status", "Bank Tx ID", "Email", "Attachment", "Notes"];
const LINK_HEADERS: [&str; 11] = ["sheet_name", "row_num", "tx_id", "msg_key", "thread_id", "attachment_id", "attachment_name", "local_pdf_path", "email_subject", "source_file", "provenance"];

/// The columns of `Bank Transactions`, A to R.
pub mod bank_col {
    pub const DATE: usize = 0;
    pub const QUARTER: usize = 1;
    pub const DIRECTION: usize = 2;
    pub const COUNTERPARTY: usize = 3;
    pub const IBAN: usize = 4;
    pub const DESCRIPTION: usize = 5;
    pub const AMOUNT: usize = 6;
    pub const CURRENCY: usize = 7;
    pub const STATUS: usize = 8;
    pub const INVOICE_NO: usize = 9;
    pub const VAT_CATEGORY: usize = 10;
    pub const NET: usize = 11;
    pub const VAT: usize = 12;
    pub const COUNTRY: usize = 13;
    pub const VAT_ID: usize = 14;
    pub const EMAIL: usize = 15;
    pub const ATTACHMENT: usize = 16;
    pub const NOTES: usize = 17;
}

/// The columns of `Money In (Sales)` and `Money Out (Expenses)`, A to Q.
pub mod invoice_col {
    pub const DATE: usize = 0;
    pub const QUARTER: usize = 1;
    pub const PARTY: usize = 2;
    pub const COUNTRY: usize = 3;
    pub const VAT_ID: usize = 4;
    pub const INVOICE_NO: usize = 5;
    pub const VAT_CATEGORY: usize = 6;
    pub const NET: usize = 7;
    pub const VAT_RATE: usize = 8;
    pub const VAT: usize = 9;
    pub const TOTAL: usize = 10;
    pub const CURRENCY: usize = 11;
    pub const PAID_STATUS: usize = 12;
    pub const BANK_TX_ID: usize = 13;
    pub const EMAIL: usize = 14;
    pub const ATTACHMENT: usize = 15;
    pub const NOTES: usize = 16;
}

impl InvoiceKind {
    pub fn sheet_name(self) -> &'static str {
        match self {
            Self::Sales => SHEET_SALES,
            Self::Expenses => SHEET_EXPENSES,
        }
    }
}

// ---------------------------------------------------------------------------
// cells
// ---------------------------------------------------------------------------

/// The input that shows untrusted text as text: one line, no control
/// characters, bounded, and never read as a formula, a number or a boolean.
pub(crate) fn cell_text(text: &str) -> String {
    let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let clean: String = clean.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_CELL_CHARS).collect();
    shown_as_text(&clean)
}

/// A path or a file name as text: its spaces are part of it, two in a row
/// included, so only control characters are taken out.
pub(crate) fn exact_cell_text(text: &str) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control()).take(MAX_CELL_CHARS).collect();
    shown_as_text(&clean)
}

/// [`text_input`], with a long text that has to be a string formula
/// written as several short literals joined by `&`.
fn shown_as_text(clean: &str) -> String {
    let input = text_input(clean);
    if input == clean || clean.chars().count() <= MAX_LITERAL_CHARS {
        return input;
    }
    // A quote is written twice, so a literal is closed by its written length too.
    let mut literals = vec![String::new()];
    let (mut chars, mut written) = (0, 0);
    for c in clean.chars() {
        let cost = if c == '"' { 2 } else { 1 };
        if chars == MAX_LITERAL_CHARS || written + cost > MAX_LITERAL_WRITTEN {
            literals.push(String::new());
            (chars, written) = (0, 0);
        }
        let literal = literals.last_mut().unwrap();
        literal.push(c);
        if c == '"' {
            literal.push(c);
        }
        chars += 1;
        written += cost;
    }
    format!("=\"{}\"", literals.join("\"&\""))
}

pub(crate) enum LinkEdit {
    Keep,
    Set(Option<CellHyperlink>),
}

/// One cell of a transaction: its new input, and its number format and
/// hyperlink when those change too.
pub(crate) struct CellEdit {
    pub sheet: usize,
    pub pos: Pos,
    pub input: String,
    pub num: Option<NumFormat>,
    pub link: LinkEdit,
}

impl CellEdit {
    /// Untrusted text.
    pub(crate) fn text(sheet: usize, pos: Pos, text: &str) -> Self {
        Self { sheet, pos, input: cell_text(text), num: None, link: LinkEdit::Keep }
    }
    /// An untrusted path or file name, every space kept.
    pub(crate) fn exact(sheet: usize, pos: Pos, text: &str) -> Self {
        Self { sheet, pos, input: exact_cell_text(text), num: None, link: LinkEdit::Keep }
    }
    /// An input written here: a number, a date, a formula.
    pub(crate) fn raw(sheet: usize, pos: Pos, input: impl Into<String>, num: NumFormat) -> Self {
        Self { sheet, pos, input: input.into(), num: Some(num), link: LinkEdit::Keep }
    }
    pub(crate) fn linked(sheet: usize, pos: Pos, label: &str, link: Option<CellHyperlink>) -> Self {
        Self { sheet, pos, input: cell_text(label), num: None, link: LinkEdit::Set(link) }
    }
}

/// Apply `edits` as one undoable step that recalculates every sheet they reach.
pub(crate) fn apply_edits(wb: &mut Workbook, edits: Vec<CellEdit>) {
    if edits.is_empty() {
        return;
    }
    let mut targets: BTreeMap<usize, Vec<Pos>> = BTreeMap::new();
    for edit in &edits {
        targets.entry(edit.sheet).or_default().push(edit.pos);
    }
    let targets: Vec<(usize, Vec<Pos>)> = targets.into_iter().collect();
    wb.transact_multi(&targets, |sheets| {
        for edit in &edits {
            let sheet = &mut sheets[edit.sheet];
            let mut format = sheet.format(edit.pos);
            if let Some(num) = edit.num {
                format.num = num;
            }
            let link = match &edit.link {
                LinkEdit::Keep => sheet.hyperlink(edit.pos).cloned(),
                LinkEdit::Set(link) => link.clone(),
            };
            sheet.set_cell_raw(edit.pos, &edit.input, format, link);
        }
    });
}

pub(crate) fn text_of(sheet: &Sheet, row: usize, col: usize) -> String {
    sheet.display((row, col)).trim().to_owned()
}

/// A money cell in cents. A typed decimal is read from its own digits; a
/// formula's result is rounded to the cent.
pub(crate) fn cents_of(sheet: &Sheet, row: usize, col: usize) -> Option<i64> {
    match sheet.value((row, col)) {
        Value::Num(n) if n.is_finite() && n.abs() < 9.0e15 => Some(parse_point_decimal(sheet.input((row, col))).unwrap_or_else(|_| (n * 100.0).round() as i64)),
        _ => None,
    }
}

/// The 0-based row of the last cell with content; 0 for a sheet with only its headers.
pub(crate) fn last_row(sheet: &Sheet) -> usize {
    sheet.used_range().map_or(0, |(_, (row, _))| row)
}

pub(crate) fn money_format(currency: &str) -> NumFormat {
    match currency {
        "EUR" => NumFormat::CurrencyEur,
        "USD" => NumFormat::CurrencyUsd,
        "GBP" => NumFormat::CurrencyGbp,
        _ => NumFormat::Fixed2,
    }
}

pub(crate) fn file_url(path: &str) -> String {
    let path = path.replace('\\', "/");
    let joined = path.split('/').map(crate::gmail::encoding::percent_encode).collect::<Vec<_>>().join("/");
    if joined.starts_with('/') {
        format!("file://{joined}")
    } else {
        format!("file:///{joined}")
    }
}

// ---------------------------------------------------------------------------
// rows as the engine reads them
// ---------------------------------------------------------------------------

pub(crate) struct BankRow {
    pub row_1based: usize,
    pub date: String,
    pub quarter: String,
    pub amount_cents: i64,
    pub currency: String,
    pub counterparty: String,
    pub iban: String,
    pub description: String,
    pub status: String,
    pub category: String,
    pub country: String,
    pub vat_id: String,
    pub notes: String,
}

pub(crate) fn bank_rows(wb: &Workbook) -> Vec<BankRow> {
    use bank_col::*;
    let Some(sheet) = wb.sheet_by_name(SHEET_BANK) else {
        return Vec::new();
    };
    (1..=last_row(sheet))
        .filter_map(|row| {
            let text = |col| text_of(sheet, row, col);
            let (date, amount) = (text(DATE), cents_of(sheet, row, AMOUNT));
            if date.is_empty() && amount.is_none() {
                return None;
            }
            Some(BankRow {
                row_1based: row + 1,
                date,
                quarter: text(QUARTER),
                amount_cents: amount.unwrap_or(0),
                currency: text(CURRENCY),
                counterparty: text(COUNTERPARTY),
                iban: text(IBAN),
                description: text(DESCRIPTION),
                status: text(STATUS),
                category: text(VAT_CATEGORY),
                country: text(COUNTRY),
                vat_id: text(VAT_ID),
                notes: text(NOTES),
            })
        })
        .collect()
}

pub(crate) struct InvoiceRow {
    pub kind: InvoiceKind,
    pub row_1based: usize,
    pub date: String,
    pub quarter: String,
    pub party: String,
    pub country: String,
    pub vat_id: String,
    pub invoice_no: String,
    pub category: String,
    pub net_cents: i64,
    pub vat_cents: i64,
    pub total_cents: i64,
    pub currency: String,
    pub paid_status: String,
}

pub(crate) fn invoice_rows(wb: &Workbook, kind: InvoiceKind) -> Vec<InvoiceRow> {
    use invoice_col::*;
    let Some(sheet) = wb.sheet_by_name(kind.sheet_name()) else {
        return Vec::new();
    };
    (1..=last_row(sheet))
        .filter_map(|row| {
            let text = |col| text_of(sheet, row, col);
            let cents = |col| cents_of(sheet, row, col);
            let (date, total) = (text(DATE), cents(TOTAL));
            if date.is_empty() && total.is_none() {
                return None;
            }
            let (net, vat) = (cents(NET).unwrap_or(0), cents(VAT).unwrap_or(0));
            Some(InvoiceRow {
                kind,
                row_1based: row + 1,
                date,
                quarter: text(QUARTER),
                party: text(PARTY),
                country: text(COUNTRY),
                vat_id: text(VAT_ID),
                invoice_no: text(INVOICE_NO),
                category: text(VAT_CATEGORY),
                net_cents: net,
                vat_cents: vat,
                total_cents: total.unwrap_or(net + vat),
                currency: text(CURRENCY),
                paid_status: text(PAID_STATUS),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// the hidden sheet: what the workbook is, and where its rows came from
// ---------------------------------------------------------------------------

fn meta(wb: &Workbook, key: &str) -> Option<String> {
    let sheet = wb.sheet_by_name(SHEET_LINKS)?;
    let last = sheet.used_range()?.1 .1;
    (1..=last).find_map(|col| {
        let cell = sheet.display((0, col));
        let (name, value) = cell.split_once('=')?;
        (name == key).then(|| value.to_owned())
    })
}

/// The edit that sets `key` in the first row of the hidden sheet.
fn meta_edit(wb: &Workbook, key: &str, value: &str) -> Option<CellEdit> {
    let index = wb.sheet_index(SHEET_LINKS)?;
    let sheet = &wb.sheets[index];
    let used = sheet.cells_iter().filter(|((row, _), cell)| *row == 0 && !cell.input.is_empty()).map(|((_, col), _)| col).max().unwrap_or(0);
    let col = (1..=used).find(|col| sheet.display((0, *col)).split_once('=').is_some_and(|(name, _)| name == key)).unwrap_or(used + 1);
    Some(CellEdit::text(index, (0, col), &format!("{key}={value}")))
}

pub fn workbook_currency(wb: &Workbook) -> String {
    meta(wb, "currency").filter(|code| code.len() == 3).unwrap_or_else(|| "EUR".to_owned())
}

/// The year the summary shows: its cell `C1`, or what the workbook was made for.
pub fn fiscal_year(wb: &Workbook) -> Option<i32> {
    let plausible = |year: &i32| (1900..=2200).contains(year);
    let shown = wb.sheet_by_name(SHEET_VAT).and_then(|sheet| match sheet.value((0, 2)) {
        Value::Num(n) if n.fract() == 0.0 => Some(n as i32),
        _ => None,
    });
    shown.filter(plausible).or_else(|| meta(wb, "fiscal_year")?.parse().ok().filter(plausible))
}

/// The accounts whose statements were imported: a transfer between them is no sale and no expense.
pub fn own_ibans(wb: &Workbook) -> Vec<String> {
    meta(wb, "own_ibans").map_or(Vec::new(), |list| list.split(',').filter(|iban| !iban.is_empty()).map(str::to_owned).collect())
}

pub(crate) fn link_records(wb: &Workbook) -> Vec<(usize, BookkeepingLink)> {
    let Some(sheet) = wb.sheet_by_name(SHEET_LINKS) else {
        return Vec::new();
    };
    (2..=last_row(sheet))
        .filter_map(|row| {
            let cell = |col| sheet.display((row, col));
            let sheet_name = cell(0);
            if sheet_name.is_empty() {
                return None;
            }
            let link = BookkeepingLink {
                sheet_name,
                row_1based: cell(1).trim().parse().ok()?,
                tx_id: cell(2),
                msg_key: cell(3),
                thread_id: cell(4),
                attachment_id: cell(5),
                attachment_name: cell(6),
                local_pdf_path: cell(7),
                email_subject: cell(8),
                source_file: cell(9),
                provenance: cell(10),
            };
            Some((row, link))
        })
        .collect()
}

/// The edits that write `link` as the record in 0-based row `row` of the hidden sheet.
pub(crate) fn link_edits(links_sheet: usize, row: usize, link: &BookkeepingLink) -> Vec<CellEdit> {
    let texts = [&link.tx_id, &link.msg_key, &link.thread_id, &link.attachment_id, &link.attachment_name, &link.local_pdf_path, &link.email_subject, &link.source_file, &link.provenance];
    let mut edits = vec![CellEdit::text(links_sheet, (row, 0), &link.sheet_name), CellEdit::raw(links_sheet, (row, 1), link.row_1based.to_string(), NumFormat::General)];
    // The attachment's name and its path on disk open the file: they are kept to the character.
    edits.extend(texts.iter().enumerate().map(|(i, text)| if matches!(i, 4 | 5) { CellEdit::exact(links_sheet, (row, 2 + i), text) } else { CellEdit::text(links_sheet, (row, 2 + i), text) }));
    edits
}

/// The 0-based row of the hidden sheet where the next record goes.
pub(crate) fn next_link_row(wb: &Workbook) -> usize {
    wb.sheet_by_name(SHEET_LINKS).map_or(2, |sheet| (last_row(sheet) + 1).max(2))
}

/// The fingerprints of the bank transactions already in the workbook.
pub fn existing_tx_ids(wb: &Workbook) -> HashSet<String> {
    link_records(wb).into_iter().filter(|(_, link)| link.sheet_name == SHEET_BANK && !link.tx_id.is_empty()).map(|(_, link)| link.tx_id).collect()
}

/// Where row `row_1based` of a visible sheet came from: its bank
/// transaction, its email and its attachment.
pub fn resolve_row_link(wb: &Workbook, sheet_name: &str, row_1based: usize) -> Option<BookkeepingLink> {
    link_records(wb).into_iter().map(|(_, link)| link).rfind(|link| link.row_1based == row_1based && link.sheet_name.eq_ignore_ascii_case(sheet_name))
}

// ---------------------------------------------------------------------------
// the summary sheet
// ---------------------------------------------------------------------------

/// The last row each data sheet's formulas reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounds {
    bank: usize,
    sales: usize,
    expenses: usize,
}

impl Default for Bounds {
    fn default() -> Self {
        Self { bank: FORMULA_ROWS_STEP, sales: FORMULA_ROWS_STEP, expenses: FORMULA_ROWS_STEP }
    }
}

struct SummaryCell {
    pos: Pos,
    input: String,
    format: CellFormat,
}

/// (row, code, description); a row without a code heads a section.
const SUMMARY_LABELS: [(usize, &str, &str); 44] = [
    (3, "Rubriek", "BTW-Aangifte (Belastingdienst Rubrieken 1–5) — kasstelsel: each row counts in the quarter of its bank payment date"),
    (4, "1a", "High rate sales (NL 21%)"),
    (5, "1b", "Low rate sales (NL 9%)"),
    (6, "1e", "Domestic 0% / Zero-rated sales (0% VAT)"),
    (7, "3a", "Non-EU / US Exports (0% — NOT Intra-EU)"),
    (8, "3b", "Intra-EU Sales (0% — Opgaaf ICP Required)"),
    (9, "4a", "Non-EU / US Reverse-Charge Purchases (0% on inv — NOT Intra-EU)"),
    (10, "4b", "Intra-EU Reverse-Charge Purchases (BTW verlegd 0% on inv)"),
    (12, "5a", "Total Output VAT Due"),
    (13, "5b", "Deductible Input VAT (Voorbelasting: NL 21% + NL 9% + 4a + 4b)"),
    (14, "5e/5g", "Net VAT Payable (+) / Refundable (-)"),
    (16, "Entry", "Purchases & 0% VAT / Exempt Breakdown (Dedicated Entries — Excl. Private / Non-VAT)"),
    (17, "OUT-21", "Purchases — NL 21% (Deductible in 5b)"),
    (18, "OUT-9", "Purchases — NL 9% (Deductible in 5b)"),
    (19, "OUT-0", "Purchases — 0% VAT Invoices (Dedicated 0% Entry, excl. 4a/4b)"),
    (20, "OUT-EX", "Purchases — Exempt 0% Invoices (Insurance/Bank/Medical)"),
    (21, "OUT-0-ALL", "Total 0%-on-Invoice Purchases (OUT-0 + OUT-EX + 4a + 4b)"),
    (22, "OUT-ALL", "Total Business Purchase Invoices (All VAT Categories)"),
    (23, "IN-EX", "Sales — VAT-Exempt 0% (Separate from 1e)"),
    (24, "0%-CNT", "Count of 0%-VAT Business Invoices (1e+3a+3b+4a+4b+OUT-0+Exempt)"),
    (26, "ICP/EU", "Intra-EU (ICP 3b / 4b) vs. Non-EU / US (3a / 4a) & EU VAT ID Checks"),
    (27, "EU-3b", "Intra-EU Sales (3b — Opgaaf ICP Total & Count)"),
    (28, "EU-3b-ID", "3b ICP Missing EU VAT ID Check (MUST BE 0)"),
    (29, "EU-4b", "Intra-EU Reverse-Charge Purchases (4b — Total & Count)"),
    (30, "EU-4b-ID", "4b Intra-EU Purchases Missing EU VAT ID Check"),
    (31, "EU-TOT", "Total Intra-EU Volume (3b + 4b — Excl. US/Non-EU)"),
    (32, "NONEU-3a", "Non-EU / US Exports (3a — Excluded from ICP)"),
    (33, "NONEU-4a", "Non-EU / US Purchases (4a — Excluded from Intra-EU 4b)"),
    (34, "EU-US-CHK", "US Misclassified in Intra-EU (3b/4b with Country=\"US\" — MUST BE 0)"),
    (36, "Check", "Bank-vs-Invoice Reconciliation & Audit Readiness (kasstelsel: by bank payment date)"),
    (37, "IN-BANK", "Total Bank Money In"),
    (38, "IN-INV", "Bank Money In Settled by a Sales Invoice (Matched / Auto-Matched / Verified)"),
    (39, "IN-NONVAT", "Non-VAT Bank In (Transfers/Private)"),
    (40, "IN-VAR", "Money In Unreconciled Variance"),
    (41, "OUT-BANK", "Total Bank Money Out"),
    (42, "OUT-INV", "Bank Money Out Settled by an Expense Invoice (Matched / Auto-Matched / Verified)"),
    (43, "OUT-NONVAT", "Non-VAT Bank Out (Transfers/Tax/Private)"),
    (44, "OUT-VAR", "Money Out Unreconciled Variance"),
    (45, "TX", "Total Bank Transactions"),
    (46, "REVIEW", "Needs Review Count"),
    (47, "MISSING", "Missing Invoice Count"),
    (48, "READY", "Reconciled / Audit Ready %"),
    (1, "Quarterly BTW / VAT Summary", "Fiscal year"),
    (2, "Rubriek", "Description"),
];

/// Each quarter's base column, its VAT (or count, or status) column, and the cell that holds its key.
const QUARTERS: [(usize, usize, &str); 4] = [(2, 3, "$C$2"), (4, 5, "$E$2"), (6, 7, "$G$2"), (8, 9, "$I$2")];
const FULL_YEAR_BASE: usize = 10;
const FULL_YEAR_VAT: usize = 11;

/// Every cell of the summary sheet but the fiscal year in `C1`. All of
/// its figures are formulas over the data sheets' rows 2 to `bounds`.
fn vat_summary_cells(bounds: Bounds, money: NumFormat) -> Vec<SummaryCell> {
    use VatCategory::*;
    let plain = CellFormat::default();
    let bold = CellFormat { bold: true, ..Default::default() };
    let amount = CellFormat { num: money, ..Default::default() };
    let amount_bold = CellFormat { num: money, bold: true, ..Default::default() };
    let percent = CellFormat { num: NumFormat::Percent, ..Default::default() };
    let mut cells = Vec::new();
    let mut put = |row_1based: usize, col: usize, input: String, format: &CellFormat| cells.push(SummaryCell { pos: (row_1based - 1, col), input, format: format.clone() });

    for (row, code, description) in SUMMARY_LABELS {
        let heading = matches!(row, 1 | 2 | 3 | 16 | 26 | 36);
        put(row, 0, text_input(code), if heading { &bold } else { &plain });
        put(row, 1, text_input(description), if heading && row != 1 { &bold } else { &plain });
    }
    for (quarter, (base, vat, _)) in QUARTERS.iter().enumerate() {
        put(2, *base, format!("=C1&\" Q{}\"", quarter + 1), &bold);
        put(2, *vat, format!("Q{} VAT", quarter + 1), &bold);
    }
    put(2, FULL_YEAR_BASE, "Full Year Base".to_owned(), &bold);
    put(2, FULL_YEAR_VAT, "Full Year VAT / Status".to_owned(), &bold);

    let range = |sheet: &str, column: &str, bound: usize| format!("'{sheet}'!${column}$2:${column}${bound}");
    let b = |column: &str| range(SHEET_BANK, column, bounds.bank);
    let s = |column: &str| range(SHEET_SALES, column, bounds.sales);
    let e = |column: &str| range(SHEET_EXPENSES, column, bounds.expenses);
    let missing_id = |cell: &str, what: &str| format!("=IF({cell}>0,\"WARNING: \"&{cell}&\" {what} missing EU VAT ID\",\"OK\")");
    let us_in_eu = |cell: &str| format!("=IF({cell}>0,\"ERROR: US row in Intra-EU 3b/4b!\",\"OK\")");
    let (icp, rc_eu, rc_non_eu, export) = (EuSalesIcp3b.as_str(), EuReverseCharge4b.as_str(), NonEuReverseCharge4a.as_str(), ExportNonEu3a.as_str());
    let transfer = MatchStatus::NonVatTransfer.as_str();

    for (base, vat, q) in QUARTERS {
        let (c, d) = (col_letters(base), col_letters(vat));
        let sum = |column: &str, direction: &str, category: &str| format!("SUMIFS({},{},{q},{},\"{direction}\",{},\"{category}\")", b(column), b("B"), b("C"), b("K"));
        let count = |direction: &str, category: &str| format!("COUNTIFS({},{q},{},\"{direction}\",{},\"{category}\")", b("B"), b("C"), b("K"));
        // The bank money an invoice settled, by the bank row's own quarter and amount: an invoice
        // of another quarter, in another currency or paid less a fee leaves no variance behind.
        let settled = |direction: &str| {
            [MatchStatus::Matched, MatchStatus::AutoMatched, MatchStatus::Verified].map(|status| format!("SUMIFS({},{},{q},{},\"{direction}\",{},\"{}\")", b("G"), b("B"), b("C"), b("I"), status.as_str())).join("+")
        };
        let open_without_id = |sheet: &dyn Fn(&str) -> String, category: &str| {
            format!("COUNTIFS({},{q},{},\"{category}\",{},\"<>{PAID_PAID}\",{},\"<>{PAID_AUTO_MATCHED}\",{},\"\")", sheet("B"), sheet("G"), sheet("M"), sheet("M"), sheet("E"))
        };

        // Rubrieken 1 to 4 and the purchase entries: the tax base, and the VAT where the row carries any.
        for (row, direction, category, carries_vat) in [
            (4, "IN", Nl21, true),
            (5, "IN", Nl9, true),
            (6, "IN", ZeroVat, false),
            (7, "IN", ExportNonEu3a, false),
            (8, "IN", EuSalesIcp3b, false),
            (9, "OUT", NonEuReverseCharge4a, true),
            (10, "OUT", EuReverseCharge4b, true),
            (17, "OUT", Nl21, true),
            (18, "OUT", Nl9, true),
            (19, "OUT", ZeroVat, false),
            (20, "OUT", Exempt, false),
            (23, "IN", Exempt, false),
        ] {
            put(row, base, format!("={}", sum("L", direction, category.as_str())), &amount);
            put(row, vat, if carries_vat { format!("={}", sum("M", direction, category.as_str())) } else { "=0".to_owned() }, &amount);
        }
        put(12, base, format!("=ROUND(SUM({c}4:{c}10),2)"), &amount);
        put(12, vat, format!("=ROUND({d}4+{d}5+{d}9+{d}10,2)"), &amount);
        put(13, base, format!("=ROUND({c}17+{c}18+{c}9+{c}10,2)"), &amount);
        put(13, vat, format!("=ROUND({d}17+{d}18+{d}9+{d}10,2)"), &amount);
        put(14, vat, format!("=ROUND({d}12-{d}13,2)"), &amount_bold);
        put(21, base, format!("=ROUND({c}19+{c}20+{c}9+{c}10,2)"), &amount);
        put(21, vat, format!("=ROUND({d}9+{d}10,2)"), &amount);
        put(22, base, format!("=ROUND({c}17+{c}18+{c}19+{c}20+{c}9+{c}10,2)"), &amount);
        put(22, vat, format!("=ROUND({d}17+{d}18+{d}9+{d}10,2)"), &amount);
        let zero_rated = [ZeroVat, Exempt, ExportNonEu3a, EuSalesIcp3b, NonEuReverseCharge4a, EuReverseCharge4b].map(|category| format!("COUNTIFS({},{q},{},\"{}\")", b("B"), b("K"), category.as_str()));
        put(24, base, format!("={}", zero_rated.join("+")), &plain);

        // Intra-EU against the rest of the world, and the VAT IDs intra-EU trade needs.
        put(27, base, format!("={c}8"), &amount);
        put(27, vat, format!("={}", count("IN", icp)), &plain);
        put(28, base, format!("=COUNTIFS({},{q},{},\"IN\",{},\"{icp}\",{},\"\")+{}", b("B"), b("C"), b("K"), b("O"), open_without_id(&s, icp)), &plain);
        put(28, vat, missing_id(&format!("{c}28"), "ICP 3b"), &plain);
        put(29, base, format!("={c}10"), &amount);
        put(29, vat, format!("={}", count("OUT", rc_eu)), &plain);
        put(30, base, format!("=COUNTIFS({},{q},{},\"OUT\",{},\"{rc_eu}\",{},\"\")+{}", b("B"), b("C"), b("K"), b("O"), open_without_id(&e, rc_eu)), &plain);
        put(30, vat, missing_id(&format!("{c}30"), "4b"), &plain);
        put(31, base, format!("=ROUND({c}8+{c}10,2)"), &amount);
        put(31, vat, format!("={d}27+{d}29"), &plain);
        put(32, base, format!("={c}7"), &amount);
        put(32, vat, format!("={}", count("IN", export)), &plain);
        put(33, base, format!("={c}9"), &amount);
        put(33, vat, format!("={}", count("OUT", rc_non_eu)), &plain);
        let us_rows = |category: &str| format!("COUNTIFS({},{q},{},\"{category}\",{},\"US\")", b("B"), b("K"), b("N"));
        put(34, base, format!("={}+{}", us_rows(icp), us_rows(rc_eu)), &plain);
        put(34, vat, us_in_eu(&format!("{c}34")), &plain);

        // The bank against the invoices.
        put(37, base, format!("=SUMIFS({},{},{q},{},\"IN\")", b("G"), b("B"), b("C")), &amount);
        put(38, base, format!("={}", settled("IN")), &amount);
        put(39, base, format!("=SUMIFS({},{},{q},{},\"IN\",{},\"{transfer}\")", b("G"), b("B"), b("C"), b("I")), &amount);
        put(40, base, format!("=ROUND({c}37-{c}38-{c}39,2)"), &amount);
        put(41, base, format!("=ABS(SUMIFS({},{},{q},{},\"OUT\"))", b("G"), b("B"), b("C")), &amount);
        put(42, base, format!("=ABS({})", settled("OUT")), &amount);
        put(43, base, format!("=ABS(SUMIFS({},{},{q},{},\"OUT\",{},\"{transfer}\"))", b("G"), b("B"), b("C"), b("I")), &amount);
        put(44, base, format!("=ROUND({c}41-{c}42-{c}43,2)"), &amount);
        put(45, base, format!("=COUNTIF({},{q})", b("B")), &plain);
        put(46, base, format!("=COUNTIFS({},{q},{},\"{}\")", b("B"), b("I"), MatchStatus::NeedsReview.as_str()), &plain);
        put(47, base, format!("=COUNTIFS({},{q},{},\"{}\")", b("B"), b("I"), MatchStatus::MissingInvoice.as_str()), &plain);
        put(48, base, format!("=IFERROR(({c}45-{c}46-{c}47)/{c}45,1)"), &percent);
    }

    // The full year: the four quarters added up.
    let across = |row: usize, vat: bool| QUARTERS.map(|(base, vat_col, _)| format!("{}{row}", col_letters(if vat { vat_col } else { base }))).join("+");
    for row in (4..=10).chain([12, 13]).chain(17..=23) {
        put(row, FULL_YEAR_BASE, format!("=ROUND({},2)", across(row, false)), &amount);
        put(row, FULL_YEAR_VAT, format!("=ROUND({},2)", across(row, true)), &amount);
    }
    put(14, FULL_YEAR_VAT, "=ROUND(L12-L13,2)".to_owned(), &amount_bold);
    put(24, FULL_YEAR_BASE, format!("={}", across(24, false)), &plain);
    for row in [27, 29, 31, 32, 33] {
        put(row, FULL_YEAR_BASE, format!("=ROUND({},2)", across(row, false)), &amount);
        put(row, FULL_YEAR_VAT, format!("={}", across(row, true)), &plain);
    }
    for row in [28, 30, 34] {
        put(row, FULL_YEAR_BASE, format!("={}", across(row, false)), &plain);
    }
    put(28, FULL_YEAR_VAT, missing_id("K28", "ICP 3b"), &plain);
    put(30, FULL_YEAR_VAT, missing_id("K30", "4b"), &plain);
    put(34, FULL_YEAR_VAT, us_in_eu("K34"), &plain);
    for row in 37..=44 {
        put(row, FULL_YEAR_BASE, format!("=ROUND({},2)", across(row, false)), &amount);
    }
    for row in 45..=47 {
        put(row, FULL_YEAR_BASE, format!("={}", across(row, false)), &plain);
    }
    // Of the whole year's transactions, never the sum of four percentages.
    put(48, FULL_YEAR_BASE, "=IFERROR((K45-K46-K47)/K45,1)".to_owned(), &percent);
    cells
}

fn summary_sheet(bounds: Bounds, money: NumFormat, fiscal_year: i32) -> Sheet {
    let mut sheet = Sheet::new(SHEET_VAT);
    for cell in vat_summary_cells(bounds, money) {
        sheet.set_cell_raw(cell.pos, &cell.input, cell.format, None);
    }
    sheet.set_cell_raw((0, 2), &fiscal_year.to_string(), CellFormat { bold: true, ..Default::default() }, None);
    sheet.col_widths.insert(0, 90.0);
    sheet.col_widths.insert(1, 420.0);
    for col in 2..=FULL_YEAR_VAT {
        sheet.col_widths.insert(col, 120.0);
    }
    sheet
}

/// The bounds the summary's formulas have now, read off three of them:
/// the bank's from 1a, the invoice sheets' from the two VAT ID checks.
fn summary_bounds(wb: &Workbook) -> Bounds {
    let sheet = wb.sheet_by_name(SHEET_VAT);
    let read = |row_1based: usize, marker: &str| {
        let input = sheet.map_or("", |sheet| sheet.input((row_1based - 1, 2)));
        let digits = input.find(marker).map_or("", |at| &input[at + marker.len()..]);
        digits[..digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len())].parse().unwrap_or(FORMULA_ROWS_STEP)
    };
    Bounds { bank: read(4, "$L$2:$L$"), sales: read(28, &format!("'{SHEET_SALES}'!$B$2:$B$")), expenses: read(30, &format!("'{SHEET_EXPENSES}'!$B$2:$B$")) }
}

/// The bound that leaves room below a sheet whose last row is `last_row_1based`.
fn required_bound(last_row_1based: usize) -> usize {
    let mut bound = FORMULA_ROWS_STEP;
    while last_row_1based + FORMULA_ROWS_MARGIN > bound {
        bound += FORMULA_ROWS_STEP;
    }
    bound
}

/// The last row (1-based) of the bank, sales and expenses sheets.
pub(crate) fn data_last_rows(wb: &Workbook) -> (usize, usize, usize) {
    let last = |name: &str| wb.sheet_by_name(name).map_or(1, |sheet| last_row(sheet) + 1);
    (last(SHEET_BANK), last(SHEET_SALES), last(SHEET_EXPENSES))
}

/// The edits that make the summary's formulas reach sheets whose last rows are `last_rows`. Bounds only grow.
pub(crate) fn bounds_edits(wb: &Workbook, last_rows: (usize, usize, usize)) -> Vec<CellEdit> {
    let Some(index) = wb.sheet_index(SHEET_VAT) else {
        return Vec::new();
    };
    let current = summary_bounds(wb);
    let wanted = Bounds { bank: current.bank.max(required_bound(last_rows.0)), sales: current.sales.max(required_bound(last_rows.1)), expenses: current.expenses.max(required_bound(last_rows.2)) };
    if wanted == current {
        return Vec::new();
    }
    let sheet = &wb.sheets[index];
    vat_summary_cells(wanted, money_format(&workbook_currency(wb)))
        .into_iter()
        .filter(|cell| sheet.input(cell.pos) != cell.input)
        .map(|cell| CellEdit { sheet: index, pos: cell.pos, input: cell.input, num: Some(cell.format.num), link: LinkEdit::Keep })
        .collect()
}

/// Make the summary's formulas reach every data row, should a sheet have
/// grown past them (rows typed or pasted in by hand).
pub fn ensure_formula_row_bounds(wb: &mut Workbook) {
    let edits = bounds_edits(wb, data_last_rows(wb));
    apply_edits(wb, edits);
}

/// Show another year: the quarter keys, and with them every figure, follow `C1`.
pub fn set_fiscal_year(wb: &mut Workbook, year: i32) {
    let mut edits = Vec::new();
    if let Some(index) = wb.sheet_index(SHEET_VAT) {
        edits.push(CellEdit::raw(index, (0, 2), year.to_string(), NumFormat::General));
    }
    edits.extend(meta_edit(wb, "fiscal_year", &year.to_string()));
    apply_edits(wb, edits);
}

// ---------------------------------------------------------------------------
// creating, opening and saving
// ---------------------------------------------------------------------------

fn data_sheet(name: &str, headers: &[&str]) -> Sheet {
    let mut sheet = Sheet::new(name);
    for (col, header) in headers.iter().enumerate() {
        sheet.set_cell_raw((0, col), &text_input(header), CellFormat { bold: true, ..Default::default() }, None);
        let width = match *header {
            "Description" | "Notes" => 260.0,
            "Counterparty" | "Customer" | "Vendor" | "IBAN" | "Attachment" | "VAT Category" => 180.0,
            _ => 110.0,
        };
        sheet.col_widths.insert(col, width);
    }
    sheet
}

fn links_sheet(fiscal_year: i32, currency: &str, account_email: &str) -> Sheet {
    let mut sheet = Sheet::new(SHEET_LINKS);
    sheet.hidden = true;
    let meta = ["__meta__".to_owned(), "version=1".to_owned(), "kind=bookkeeping".to_owned(), format!("fiscal_year={fiscal_year}"), format!("currency={currency}"), format!("account={account_email}")];
    for (col, cell) in meta.iter().enumerate() {
        sheet.set_cell_raw((0, col), &cell_text(cell), CellFormat::default(), None);
    }
    for (col, header) in LINK_HEADERS.iter().enumerate() {
        sheet.set_cell_raw((1, col), header, CellFormat::default(), None);
    }
    sheet
}

fn currency_code(currency: &str) -> String {
    Some(currency.trim().to_ascii_uppercase()).filter(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase())).unwrap_or_else(|| "EUR".to_owned())
}

/// A new, empty bookkeeping workbook for one fiscal year.
pub fn new_bookkeeping_workbook(fiscal_year: i32, currency: &str, account_email: &str) -> Workbook {
    let currency = currency_code(currency);
    let mut wb = Workbook::default();
    wb.sheets = vec![
        data_sheet(SHEET_BANK, &BANK_HEADERS),
        data_sheet(SHEET_SALES, &SALES_HEADERS),
        data_sheet(SHEET_EXPENSES, &EXPENSES_HEADERS),
        summary_sheet(Bounds::default(), money_format(&currency), fiscal_year),
        links_sheet(fiscal_year, &currency, account_email),
    ];
    wb.active = 0;
    wb.recalc_all();
    wb
}

/// Open a bookkeeping workbook and bring it to this layout: every sheet
/// present, and every figure of the summary the live formula it should
/// be, also where someone typed a number over one. Returns its fiscal year.
pub fn open_or_upgrade_bookkeeping_workbook(path: &Path) -> Result<(Workbook, i32), String> {
    let (mut wb, _) = xlsx::load_workbook(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let year = upgrade_bookkeeping_workbook(&mut wb).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok((wb, year))
}

fn upgrade_bookkeeping_workbook(wb: &mut Workbook) -> Result<i32, String> {
    if wb.sheet_index(SHEET_BANK).is_none() && meta(wb, "kind").as_deref() != Some("bookkeeping") {
        return Err(format!("not a bookkeeping workbook: it has no {SHEET_BANK:?} sheet"));
    }
    for (name, headers) in [(SHEET_BANK, &BANK_HEADERS[..]), (SHEET_SALES, &SALES_HEADERS[..]), (SHEET_EXPENSES, &EXPENSES_HEADERS[..])] {
        let Some(index) = wb.sheet_index(name) else {
            wb.sheets.push(data_sheet(name, headers));
            continue;
        };
        let sheet = &mut wb.sheets[index];
        for (col, header) in headers.iter().enumerate() {
            let found = text_of(sheet, 0, col);
            if found.is_empty() {
                sheet.set_cell_raw((0, col), &text_input(header), CellFormat { bold: true, ..Default::default() }, None);
            } else if !found.eq_ignore_ascii_case(header) {
                return Err(format!("sheet {name:?} has {found:?} in column {}, where {header:?} belongs", col_letters(col)));
            }
        }
    }
    let first_row_year = || bank_rows(wb).first().and_then(|row| row.date.get(..4)?.parse::<i32>().ok());
    let year = fiscal_year(wb).or_else(first_row_year).ok_or("the workbook names no fiscal year")?;
    let currency = workbook_currency(wb);
    match wb.sheet_index(SHEET_LINKS) {
        Some(index) => {
            let sheet = &mut wb.sheets[index];
            sheet.hidden = true;
            if sheet.input((0, 0)).is_empty() {
                sheet.set_cell_raw((0, 0), "__meta__", CellFormat::default(), None);
            }
            for (col, header) in LINK_HEADERS.iter().enumerate() {
                sheet.set_cell_raw((1, col), header, CellFormat::default(), None);
            }
        }
        None => wb.sheets.push(links_sheet(year, &currency, "")),
    }
    let (bank, sales, expenses) = data_last_rows(wb);
    let current = summary_bounds(wb);
    let bounds = Bounds { bank: current.bank.max(required_bound(bank)), sales: current.sales.max(required_bound(sales)), expenses: current.expenses.max(required_bound(expenses)) };
    let money = money_format(&currency);
    match wb.sheet_index(SHEET_VAT) {
        Some(index) => {
            let sheet = &mut wb.sheets[index];
            for cell in vat_summary_cells(bounds, money) {
                if sheet.input(cell.pos) != cell.input {
                    sheet.set_cell_raw(cell.pos, &cell.input, cell.format, None);
                }
            }
            if !matches!(sheet.value((0, 2)), Value::Num(_)) {
                sheet.set_cell_raw((0, 2), &year.to_string(), CellFormat { bold: true, ..Default::default() }, None);
            }
        }
        None => wb.sheets.push(summary_sheet(bounds, money, year)),
    }
    wb.active = wb.sheet_index(SHEET_BANK).unwrap_or(0);
    wb.recalc_all();
    Ok(year)
}

/// Write the workbook whole or not at all, readable by this user only.
pub fn save_bookkeeping_workbook(path: &Path, wb: &Workbook) -> Result<(), String> {
    if let Some(folder) = path.parent().filter(|folder| !folder.as_os_str().is_empty() && !folder.exists()) {
        crate::credentials::private_dir(folder)?;
    }
    let year = fiscal_year(wb).map_or(String::new(), |year| format!(" {year}"));
    let meta = WorkbookMeta {
        title: format!("Bookkeeping{year}"),
        subject: "Bank transactions, invoices and quarterly VAT".to_owned(),
        creator: "Makepad Mail".to_owned(),
        description: "Every figure on the Quarterly VAT Summary sheet is a formula over the other sheets.".to_owned(),
    };
    let bytes = xlsx::write_workbook_bytes(wb, &meta).map_err(|error| format!("{}: {error}", path.display()))?;
    crate::credentials::write_private_atomic(path, &bytes).map_err(|error| format!("{}: {error}", path.display()))
}

// ---------------------------------------------------------------------------
// imports
// ---------------------------------------------------------------------------

/// How a statement file's transactions are recorded as having arrived.
fn statement_provenance(source_file: &str) -> String {
    let kind = match source_file.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()).as_deref() {
        Some("xml") => "camt053",
        Some("sta" | "940" | "mt940" | "swi") => "mt940",
        Some("csv" | "txt" | "tsv") => "csv",
        Some("pdf") => "pdf",
        _ => "bank",
    };
    format!("{kind}:{source_file}")
}

/// Add bank transactions to `Bank Transactions`, each with its record in
/// the hidden sheet, as one undoable step. A transaction whose
/// fingerprint the workbook already holds is counted and left out, so an
/// export that overlaps an earlier one adds only what is new.
pub fn import_bank_transactions(wb: &mut Workbook, txs: &[BankTransaction]) -> ImportSummary {
    use bank_col::*;
    let mut summary = ImportSummary::default();
    let (Some(bank), Some(links)) = (wb.sheet_index(SHEET_BANK), wb.sheet_index(SHEET_LINKS)) else {
        summary.warnings.push("This is not a bookkeeping workbook; nothing was imported.".to_owned());
        return summary;
    };
    let currency = workbook_currency(wb);
    let money = money_format(&currency);
    let year = fiscal_year(wb);
    let mut known = existing_tx_ids(wb);
    let mut accounts: BTreeSet<String> = own_ibans(wb).into_iter().collect();
    let accounts_before = accounts.len();
    let (mut row, mut link_row) = (last_row(&wb.sheets[bank]) + 1, next_link_row(wb));
    let (mut without_id, mut other_years, mut other_currencies) = (0, 0, BTreeSet::new());
    let mut edits = Vec::new();
    for tx in txs {
        if tx.tx_id.is_empty() {
            without_id += 1;
            continue;
        }
        if !known.insert(tx.tx_id.clone()) {
            summary.skipped_duplicates += 1;
            continue;
        }
        if year.is_some_and(|year| !tx.booking_date.starts_with(&format!("{year:04}-"))) {
            other_years += 1;
        }
        if tx.currency != currency {
            other_currencies.insert(tx.currency.clone());
        }
        if !tx.account_iban.is_empty() {
            accounts.insert(tx.account_iban.clone());
        }
        // The bank's reference is searched for invoice numbers along with the description.
        let mut description = tx.description.clone();
        if !tx.reference.is_empty() && !description.to_lowercase().contains(&tx.reference.to_lowercase()) {
            description = if description.is_empty() { format!("Ref {}", tx.reference) } else { format!("{description} · Ref {}", tx.reference) };
        }
        let dated = makepad_civil_time::parse_iso(&tx.booking_date).is_some();
        edits.push(if dated { CellEdit::raw(bank, (row, DATE), tx.booking_date.clone(), NumFormat::IsoDate) } else { CellEdit::text(bank, (row, DATE), &tx.booking_date) });
        edits.push(CellEdit::text(bank, (row, QUARTER), &quarter_of_iso_date(&tx.booking_date)));
        edits.push(CellEdit::text(bank, (row, DIRECTION), if tx.amount_cents < 0 { "OUT" } else { "IN" }));
        edits.push(CellEdit::text(bank, (row, COUNTERPARTY), &tx.counterparty_name));
        edits.push(CellEdit::text(bank, (row, IBAN), &tx.counterparty_iban));
        edits.push(CellEdit::text(bank, (row, DESCRIPTION), &description));
        edits.push(CellEdit::raw(bank, (row, AMOUNT), format_cents_decimal(tx.amount_cents), money));
        edits.push(CellEdit::text(bank, (row, CURRENCY), &tx.currency));
        let link = BookkeepingLink { sheet_name: SHEET_BANK.to_owned(), row_1based: row + 1, tx_id: tx.tx_id.clone(), source_file: tx.source_file.clone(), provenance: statement_provenance(&tx.source_file), ..Default::default() };
        edits.extend(link_edits(links, link_row, &link));
        row += 1;
        link_row += 1;
        summary.added += 1;
    }
    if accounts.len() != accounts_before {
        edits.extend(meta_edit(wb, "own_ibans", &accounts.into_iter().collect::<Vec<_>>().join(",")));
    }
    let (_, sales, expenses) = data_last_rows(wb);
    edits.extend(bounds_edits(wb, (row, sales, expenses)));
    apply_edits(wb, edits);
    if without_id > 0 {
        summary.warnings.push(format!("{without_id} transactions have no fingerprint and were left out."));
    }
    if let (Some(year), true) = (year, other_years > 0) {
        summary.warnings.push(format!("{other_years} transactions are dated outside {year}; the summary shows {year} only."));
    }
    if !other_currencies.is_empty() {
        summary.warnings.push(format!("Transactions in {} are listed as they are; the workbook's totals are in {currency}.", other_currencies.into_iter().collect::<Vec<_>>().join(", ")));
    }
    summary
}

/// See [`import_virtual_mailbox_workbook`].
pub fn import_virtual_mailbox_xlsx(wb: &mut Workbook, vmb_xlsx_path: &Path, kind: InvoiceKind) -> Result<ImportSummary, String> {
    let (source, _) = xlsx::load_workbook(vmb_xlsx_path).map_err(|error| format!("{}: {error}", vmb_xlsx_path.display()))?;
    let name = vmb_xlsx_path.file_name().map_or(String::new(), |name| name.to_string_lossy().into_owned());
    import_virtual_mailbox_workbook(wb, &source, &name, kind)
}

/// Add the invoices of a virtual mailbox's spreadsheet to the sales or
/// the expenses sheet, with their email and attachment links, as one
/// undoable step. An invoice already here (the same email and attachment,
/// or the same date, party, number and total) is counted and left out.
///
/// A 0% invoice keeps a VAT category of its own: intra-EU and non-EU are
/// told apart by the counterparty's country, and none becomes private.
pub fn import_virtual_mailbox_workbook(wb: &mut Workbook, source: &Workbook, source_file: &str, kind: InvoiceKind) -> Result<ImportSummary, String> {
    use invoice_col::*;
    let (Some(target), Some(links)) = (wb.sheet_index(kind.sheet_name()), wb.sheet_index(SHEET_LINKS)) else {
        return Err("This is not a bookkeeping workbook.".to_owned());
    };
    let main = source.sheets.iter().find(|sheet| !sheet.name.eq_ignore_ascii_case(SHEET_LINKS)).ok_or("The spreadsheet has no data sheet.")?;
    let width = main.used_range().map_or(0, |(_, (_, col))| col + 1);
    let headers: Vec<String> = (0..width).map(|col| main.display((0, col)).trim().to_lowercase()).collect();
    let column = |names: &[&str]| headers.iter().position(|header| names.contains(&header.as_str()));
    let date_col = column(&["date", "invoice date", "datum"]);
    let party_col = column(&["vendor", "customer", "client", "supplier", "merchant", "provider", "company"]);
    let (country_col, vat_id_col) = (column(&["country"]), column(&["vat id", "vat number", "vat no"]));
    let invoice_col = column(&["invoice #", "invoice", "invoice number", "invoice no", "invoice no."]);
    let (description_col, treatment_col) = (column(&["description"]), column(&["vat treatment", "vat category"]));
    let (net_col, vat_col, total_col) = (column(&["subtotal", "net", "net amount", "amount"]), column(&["vat / tax", "vat", "tax"]), column(&["total"]));
    let (currency_col, email_col, attachment_col) = (column(&["currency"]), column(&["email"]), column(&["attachment"]));
    if date_col.is_none() || (total_col.is_none() && net_col.is_none()) {
        return Err(format!("{source_file}: no Date and Total columns; this is not a spreadsheet of invoices."));
    }
    // The mailbox's own record of which email each of its rows came from.
    let source_links: HashMap<usize, [String; 6]> = source.sheet_by_name(SHEET_LINKS).map_or_else(HashMap::new, |sheet| {
        (2..=last_row(sheet)).filter_map(|row| Some((text_of(sheet, row, 0).parse().ok()?, [1, 2, 3, 4, 5, 6].map(|col| text_of(sheet, row, col))))).collect()
    });
    // Rows end where the mailbox's own totals begin.
    let end = (1..=last_row(main)).find(|row| main.input((*row, 0)).trim().eq_ignore_ascii_case(TOTAL_LABEL)).unwrap_or(last_row(main) + 1);

    let target_name = kind.sheet_name();
    let mut mail_keys: HashSet<(String, String)> = link_records(wb).into_iter().filter(|(_, link)| link.sheet_name == target_name && !link.msg_key.is_empty()).map(|(_, link)| (link.msg_key, link.attachment_id)).collect();
    let row_key = |date: &str, party: &str, invoice_no: &str, total: i64| (date.to_owned(), party.to_lowercase(), invoice_no.to_lowercase(), total);
    let mut row_keys: HashSet<(String, String, String, i64)> = invoice_rows(wb, kind).iter().map(|row| row_key(&row.date, &row.party, &row.invoice_no, row.total_cents)).collect();

    let currency = workbook_currency(wb);
    let money = money_format(&currency);
    let mut summary = ImportSummary::default();
    let warn = |summary: &mut ImportSummary, warning: String| {
        if summary.warnings.len() < MAX_ROW_WARNINGS {
            summary.warnings.push(warning);
        }
    };
    let (mut row, mut link_row) = (last_row(&wb.sheets[target]) + 1, next_link_row(wb));
    let mut edits = Vec::new();
    for source_row in 1..end {
        let text = |col: Option<usize>| col.map_or(String::new(), |col| text_of(main, source_row, col));
        let cents = |col: Option<usize>| col.and_then(|col| cents_of(main, source_row, col));
        let (date, party, invoice_no) = (text(date_col), text(party_col), text(invoice_col));
        let (net, vat, total) = (cents(net_col), cents(vat_col).unwrap_or(0), cents(total_col));
        if date.is_empty() && party.is_empty() && invoice_no.is_empty() && net.is_none() && total.is_none() {
            continue;
        }
        let (net, total) = match (net, total) {
            (Some(net), Some(total)) => (net, total),
            (Some(net), None) => (net, net + vat),
            (None, Some(total)) => (total - vat, total),
            (None, None) => {
                warn(&mut summary, format!("Row {}: no amount; left out.", source_row + 1));
                continue;
            }
        };
        let mail = source_links.get(&(source_row + 1));
        let (msg_key, attachment_id) = mail.map_or(("", ""), |mail| (mail[0].as_str(), mail[2].as_str()));
        let key = row_key(&date, &party, &invoice_no, total);
        let seen_mail = !msg_key.is_empty() && mail_keys.contains(&(msg_key.to_owned(), attachment_id.to_owned()));
        // Two receipts without a number may share a day, a shop and a total; two emails tell them apart.
        let seen_row = (msg_key.is_empty() || !invoice_no.is_empty()) && row_keys.contains(&key);
        if seen_mail || seen_row {
            summary.skipped_duplicates += 1;
            continue;
        }
        row_keys.insert(key);
        if !msg_key.is_empty() {
            mail_keys.insert((msg_key.to_owned(), attachment_id.to_owned()));
        }

        let country = normalize_country_code(&text(country_col));
        let (category, warning) = infer_vat_category_from_invoice(kind, &text(treatment_col), &country, net, vat);
        let mut notes: Vec<String> = Some(text(description_col)).into_iter().filter(|description| !description.is_empty()).collect();
        let mut flag = |summary: &mut ImportSummary, warning: String| {
            warn(summary, format!("Row {} ({}): {warning}", source_row + 1, if invoice_no.is_empty() { &party } else { &invoice_no }));
            notes.push(format!("⚠ {warning}"));
        };
        if let Some(warning) = warning {
            flag(&mut summary, warning);
        }
        if category.is_zero_vat_on_invoice() && vat != 0 {
            flag(&mut summary, format!("{} carries no VAT on the invoice, yet the invoice states {}", category.as_str(), format_cents_decimal(vat)));
        }
        let dated = makepad_civil_time::parse_iso(&date).is_some();
        if !dated {
            flag(&mut summary, "the date is not YYYY-MM-DD, so the row falls in no quarter".to_owned());
        }
        let line = row + 1;
        let rate = match category {
            VatCategory::Nl21 => "21%",
            VatCategory::Nl9 => "9%",
            _ => "0%",
        };
        edits.push(if dated { CellEdit::raw(target, (row, DATE), date.clone(), NumFormat::IsoDate) } else { CellEdit::text(target, (row, DATE), &date) });
        edits.push(CellEdit::text(target, (row, QUARTER), &quarter_of_iso_date(&date)));
        edits.push(CellEdit::text(target, (row, PARTY), &party));
        edits.push(CellEdit::text(target, (row, COUNTRY), &country));
        edits.push(CellEdit::text(target, (row, VAT_ID), &normalize_vat_id(&text(vat_id_col))));
        edits.push(CellEdit::text(target, (row, INVOICE_NO), &invoice_no));
        edits.push(CellEdit::text(target, (row, VAT_CATEGORY), category.as_str()));
        edits.push(CellEdit::raw(target, (row, NET), format_cents_decimal(net), money));
        edits.push(CellEdit::text(target, (row, VAT_RATE), rate));
        edits.push(CellEdit::raw(target, (row, VAT), format_cents_decimal(vat), money));
        // The invoice's own total where it differs from net plus VAT; a formula otherwise.
        edits.push(CellEdit::raw(target, (row, TOTAL), if total == net + vat { format!("=ROUND(H{line}+J{line},2)") } else { format_cents_decimal(total) }, money));
        edits.push(CellEdit::text(target, (row, CURRENCY), &Some(text(currency_col).to_ascii_uppercase()).filter(|code| code.len() == 3).unwrap_or_else(|| currency.clone())));
        edits.push(CellEdit::text(target, (row, PAID_STATUS), if total < 0 { PAID_CREDIT_NOTE } else { PAID_UNPAID }));

        let source_link = |col: Option<usize>| col.and_then(|col| main.hyperlink((source_row, col)).cloned());
        let mut link = BookkeepingLink { sheet_name: target_name.to_owned(), row_1based: line, source_file: source_file.to_owned(), provenance: format!("vmb:{source_file}"), ..Default::default() };
        if let Some([msg_key, thread_id, attachment_id, attachment_name, local_pdf_path, email_subject]) = mail {
            link = BookkeepingLink {
                msg_key: msg_key.clone(),
                thread_id: thread_id.clone(),
                attachment_id: attachment_id.clone(),
                attachment_name: attachment_name.clone(),
                local_pdf_path: local_pdf_path.clone(),
                email_subject: email_subject.clone(),
                ..link
            };
        }
        let email = if link.msg_key.is_empty() { source_link(email_col) } else { Some(CellHyperlink { target: gmail_url(&link.msg_key), tooltip: Some(link.email_subject.clone()).filter(|subject| !subject.is_empty()) }) };
        if email.is_some() {
            edits.push(CellEdit::linked(target, (row, EMAIL), "Open Email", email));
        }
        let attachment = source_link(attachment_col).or_else(|| (!link.local_pdf_path.is_empty()).then(|| CellHyperlink { target: file_url(&link.local_pdf_path), tooltip: None }));
        if attachment.is_some() {
            let label = [link.attachment_name.clone(), text(attachment_col), "Open attachment".to_owned()].into_iter().find(|label| !label.is_empty()).unwrap_or_default();
            edits.push(CellEdit::linked(target, (row, ATTACHMENT), &label, attachment));
        }
        edits.push(CellEdit::text(target, (row, NOTES), &notes.join(" · ")));
        edits.extend(link_edits(links, link_row, &link));
        row += 1;
        link_row += 1;
        summary.added += 1;
    }
    let (bank, mut sales, mut expenses) = data_last_rows(wb);
    match kind {
        InvoiceKind::Sales => sales = row,
        InvoiceKind::Expenses => expenses = row,
    }
    edits.extend(bounds_edits(wb, (bank, sales, expenses)));
    apply_edits(wb, edits);
    Ok(summary)
}

// ---------------------------------------------------------------------------
// booking a bank row
// ---------------------------------------------------------------------------

/// What a bank row is booked as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BankClassification {
    pub status: MatchStatus,
    pub invoice_no: String,
    /// `None` leaves the row without a VAT category (a missing invoice).
    pub category: Option<VatCategory>,
    /// The tax base: positive, negative only for a credit note's refund.
    pub net_cents: i64,
    /// The VAT on the invoice. Not used for the 0% categories. For 4a and
    /// 4b it is the VAT the person assessed themselves; 0 leaves it to the
    /// sheet, which takes 21% of the base.
    pub vat_cents: i64,
    pub country: String,
    pub vat_id: String,
    /// Replaces the row's note when not empty.
    pub note: String,
}

/// The edits that book 0-based row `row` of the bank sheet as `booked`.
pub(crate) fn classification_edits(bank: usize, row: usize, booked: &BankClassification, money: NumFormat) -> Vec<CellEdit> {
    use bank_col::*;
    let line = row + 1;
    let (net, vat) = match booked.category {
        None | Some(VatCategory::PrivateNonVat) => (String::new(), String::new()),
        // Reverse charge: the Netherlands assesses its own 21%, due in 5a and deducted again in 5b.
        Some(category) if category.is_reverse_charge() && booked.vat_cents == 0 => (format_cents_decimal(booked.net_cents), format!("=ROUND(L{line}*0.21,2)")),
        Some(category) if category.is_reverse_charge() => (format_cents_decimal(booked.net_cents), format_cents_decimal(booked.vat_cents)),
        Some(category) if category.default_rate_bps() == 0 => (format_cents_decimal(booked.net_cents), "0.00".to_owned()),
        Some(_) => (format_cents_decimal(booked.net_cents), format_cents_decimal(booked.vat_cents)),
    };
    let mut edits = vec![
        CellEdit::text(bank, (row, STATUS), booked.status.as_str()),
        CellEdit::text(bank, (row, INVOICE_NO), &booked.invoice_no),
        CellEdit::text(bank, (row, VAT_CATEGORY), booked.category.map_or("", VatCategory::as_str)),
        CellEdit::raw(bank, (row, NET), net, money),
        CellEdit::raw(bank, (row, VAT), vat, money),
        CellEdit::text(bank, (row, COUNTRY), &normalize_country_code(&booked.country)),
        CellEdit::text(bank, (row, VAT_ID), &normalize_vat_id(&booked.vat_id)),
    ];
    if !booked.note.is_empty() {
        edits.push(CellEdit::text(bank, (row, NOTES), &booked.note));
    }
    edits
}

/// Book one bank row, as one undoable step. A row with an invoice is
/// never private: a 0% invoice has a category of its own.
pub fn classify_bank_row(wb: &mut Workbook, row_1based: usize, booked: &BankClassification) -> Result<(), String> {
    let bank = wb.sheet_index(SHEET_BANK).ok_or("This is not a bookkeeping workbook.")?;
    if row_1based < 2 || row_1based > last_row(&wb.sheets[bank]) + 1 {
        return Err(format!("{SHEET_BANK} has no row {row_1based}."));
    }
    if booked.category == Some(VatCategory::PrivateNonVat) && !booked.invoice_no.trim().is_empty() {
        return Err(format!("Row {row_1based} has invoice {}; an invoice is never Private / Non-VAT. A 0% invoice is 0% VAT, Exempt (0%), 3a, 3b, 4a or 4b.", booked.invoice_no.trim()));
    }
    let edits = classification_edits(bank, row_1based - 1, booked, money_format(&workbook_currency(wb)));
    apply_edits(wb, edits);
    Ok(())
}

// ---------------------------------------------------------------------------
// audit readiness
// ---------------------------------------------------------------------------

fn vat_checks(category: VatCategory, money_in: bool, country: &str, vat_id: &str, out: &mut AuditReadiness) {
    // A sales category on money out, or a purchase category on money in: no rubriek counts it.
    if !category.matches_direction(money_in) {
        out.direction_category_mismatches += 1;
    }
    if category == VatCategory::EuSalesIcp3b && !is_valid_eu_vat_id_format(vat_id) {
        out.icp_3b_missing_or_invalid_vat_id += 1;
    }
    let country = normalize_country_code(country);
    let eu = is_eu_country_excluding_nl(&country);
    if (category.is_intra_eu() && !country.is_empty() && !eu) || (category.is_non_eu() && eu) {
        out.eu_non_eu_mismatches += 1;
    }
}

/// How far the bank rows of one quarter (`"2023 Q2"`) or of the whole
/// workbook are reconciled, and what stands in the way of a VAT return:
/// 3b sales without a valid EU VAT ID, rows whose country contradicts
/// their intra-EU or non-EU category, and rows whose category belongs to
/// the other direction (3a/3b on money out, 4a/4b on money in). Invoices
/// not yet paid count for those too.
pub fn compute_audit_readiness(wb: &Workbook, quarter_filter: Option<&str>) -> AuditReadiness {
    let in_period = |quarter: &str| quarter_filter.is_none_or(|wanted| wanted.trim().eq_ignore_ascii_case(quarter));
    let mut out = AuditReadiness::default();
    for row in bank_rows(wb).iter().filter(|row| in_period(&row.quarter)) {
        out.total_tx += 1;
        match MatchStatus::from_str(&row.status) {
            Some(MatchStatus::Verified) => out.verified += 1,
            Some(MatchStatus::Matched | MatchStatus::AutoMatched | MatchStatus::NonVatTransfer) => out.matched += 1,
            Some(MatchStatus::NeedsReview) => out.needs_review += 1,
            Some(MatchStatus::MissingInvoice) => out.missing_invoice += 1,
            None => {}
        }
        if let Some(category) = VatCategory::from_str(&row.category) {
            if category.is_zero_vat_on_invoice() {
                out.zero_vat_invoices += 1;
            }
            vat_checks(category, row.amount_cents >= 0, &row.country, &row.vat_id, &mut out);
        }
    }
    for kind in [InvoiceKind::Sales, InvoiceKind::Expenses] {
        for row in invoice_rows(wb, kind).iter().filter(|row| in_period(&row.quarter) && row.paid_status != PAID_PAID && row.paid_status != PAID_AUTO_MATCHED) {
            if let Some(category) = VatCategory::from_str(&row.category) {
                vat_checks(category, kind == InvoiceKind::Sales, &row.country, &row.vat_id, &mut out);
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ai_scanner::{
        templates::QueryTemplateId,
        workbook_bridge::{tests::config, MailboxBook, RowSource},
    };
    use crate::bookkeeping::bank_import::assign_deterministic_tx_ids;
    use crate::gmail::testutil::TempDir;
    use makepad_app_sheets::formula::parse_a1;

    pub(crate) fn tx(date: &str, cents: i64, name: &str, description: &str) -> BankTransaction {
        BankTransaction {
            booking_date: date.to_owned(),
            value_date: date.to_owned(),
            amount_cents: cents,
            currency: "EUR".to_owned(),
            account_iban: "NL91ABNA0417164300".to_owned(),
            counterparty_name: name.to_owned(),
            description: description.to_owned(),
            source_file: "bank-2023.xml".to_owned(),
            ..Default::default()
        }
    }

    pub(crate) fn import(wb: &mut Workbook, mut txs: Vec<BankTransaction>) -> ImportSummary {
        assign_deterministic_tx_ids(&mut txs);
        import_bank_transactions(wb, &txs)
    }

    fn at(cell: &str) -> Pos {
        let at = parse_a1(cell).unwrap();
        (at.row, at.col)
    }

    /// A figure of the summary sheet, in cents.
    fn summary(wb: &Workbook, cell: &str) -> i64 {
        let sheet = wb.sheet_by_name(SHEET_VAT).unwrap();
        match sheet.value(at(cell)) {
            Value::Num(n) => (n * 100.0).round() as i64,
            other => panic!("{cell} is {other:?}, from {:?}", sheet.input(at(cell))),
        }
    }

    fn summary_text(wb: &Workbook, cell: &str) -> String {
        wb.sheet_by_name(SHEET_VAT).unwrap().display(at(cell))
    }

    /// (date, bank cents, category, net cents, VAT cents on the invoice, country, VAT ID)
    type Booked<'a> = (&'a str, i64, VatCategory, i64, i64, &'a str, &'a str);

    /// Import one bank row per entry and book each as matched.
    fn book(wb: &mut Workbook, rows: &[Booked]) {
        let first = wb.sheet_by_name(SHEET_BANK).map_or(2, |sheet| last_row(sheet) + 2);
        let txs = rows.iter().enumerate().map(|(i, row)| tx(row.0, row.1, &format!("Party {}", first + i), "payment")).collect();
        assert_eq!(import(wb, txs).added, rows.len());
        for (i, (_, _, category, net, vat, country, vat_id)) in rows.iter().enumerate() {
            let booked = BankClassification {
                status: if *category == VatCategory::PrivateNonVat { MatchStatus::NonVatTransfer } else { MatchStatus::Matched },
                invoice_no: if *category == VatCategory::PrivateNonVat { String::new() } else { format!("INV-{}", first + i) },
                category: Some(*category),
                net_cents: *net,
                vat_cents: *vat,
                country: (*country).to_owned(),
                vat_id: (*vat_id).to_owned(),
                note: String::new(),
            };
            classify_bank_row(wb, first + i, &booked).unwrap();
        }
    }

    #[test]
    fn round_trips_xlsx_and_computes_live_dutch_vat_rubrieken() {
        use VatCategory::*;
        let mut wb = new_bookkeeping_workbook(2023, "eur", "books@example.test");
        assert_eq!(wb.sheets.iter().map(|sheet| (sheet.name.as_str(), sheet.hidden)).collect::<Vec<_>>(), [(SHEET_BANK, false), (SHEET_SALES, false), (SHEET_EXPENSES, false), (SHEET_VAT, false), (SHEET_LINKS, true)]);
        assert_eq!((fiscal_year(&wb), workbook_currency(&wb).as_str(), wb.can_undo()), (Some(2023), "EUR", false));
        assert_eq!(summary_text(&wb, "C2"), "2023 Q1");
        assert_eq!(summary_text(&wb, "I2"), "2023 Q4");
        assert_eq!((summary(&wb, "D14"), summary_text(&wb, "C48")), (0, "100.0%".to_owned()), "an empty year owes nothing and has nothing open");

        // An import is one step: one undo takes every row back, on both sheets.
        let hostile = tx("2023-01-05", -500, "=HYPERLINK(\"http://evil.test\")", "=1+1\u{7}\nsecond line");
        // A long text that has to be a string formula is written as short literals: no program refuses it.
        let long = format!("=cmd {}", "\"quoted\" words ".repeat(40));
        assert_eq!(import(&mut wb, vec![hostile.clone(), tx("2023-01-06", -600, "Shop", &long)]).added, 2);
        let bank = wb.sheet_by_name(SHEET_BANK).unwrap();
        assert_eq!((bank.display(at("D2")), bank.display(at("F2")), bank.value(at("G2"))), ("=HYPERLINK(\"http://evil.test\")".to_owned(), "=1+1 second line".to_owned(), Value::Num(-5.0)), "statement text is shown, never evaluated");
        assert_eq!(bank.display(at("F3")), long.trim(), "the long text reads as it was written");
        let literals: Vec<&str> = bank.input(at("F3")).split("\"&\"").collect();
        assert!(literals.len() == 4 && literals.iter().all(|literal| literal.chars().count() <= 255), "{literals:?}");
        assert_eq!(existing_tx_ids(&wb).len(), 2);
        assert!(wb.undo() && !wb.can_undo());
        assert_eq!((last_row(wb.sheet_by_name(SHEET_BANK).unwrap()), existing_tx_ids(&wb).len(), own_ibans(&wb).len()), (0, 0, 0), "undo removes the row, its record and its account");

        book(
            &mut wb,
            &[
                ("2023-01-10", 121_000, Nl21, 100_000, 21_000, "NL", ""),
                ("2023-02-10", 10_900, Nl9, 10_000, 900, "NL", ""),
                ("2023-03-05", -24_200, Nl21, 20_000, 4_200, "NL", ""),
                ("2023-04-12", 50_000, ExportNonEu3a, 50_000, 0, "US", ""),
                ("2023-05-15", 80_000, EuSalesIcp3b, 80_000, 0, "DE", "DE123456789"),
                ("2023-06-01", -5_450, Nl9, 5_000, 450, "NL", ""),
                ("2023-07-07", -5_000, NonEuReverseCharge4a, 5_000, 0, "US", ""),
                ("2023-08-08", -10_000, EuReverseCharge4b, 10_000, 0, "DE", "DE812871812"),
                ("2023-10-10", 242_000, Nl21, 200_000, 42_000, "NL", ""),
                ("2023-11-11", -100_000, PrivateNonVat, 0, 0, "", ""),
                ("2023-12-12", -12_100, Nl21, 10_000, 2_100, "NL", ""),
            ],
        );
        assert_eq!(import(&mut wb, vec![tx("2023-12-20", -999, "Unknown shop", "card payment")]).added, 1);
        let unknown = BankClassification { status: MatchStatus::MissingInvoice, invoice_no: String::new(), category: None, net_cents: 0, vat_cents: 0, country: String::new(), vat_id: String::new(), note: "no invoice found".to_owned() };
        classify_bank_row(&mut wb, 13, &unknown).unwrap();
        assert!(classify_bank_row(&mut wb, 14, &unknown).is_err(), "there is no row 14");
        let private_invoice = BankClassification { category: Some(PrivateNonVat), invoice_no: "INV-9".to_owned(), ..unknown.clone() };
        assert!(classify_bank_row(&mut wb, 13, &private_invoice).is_err(), "a row with an invoice is never private");

        let dir = TempDir::new("bookkeeping-roundtrip");
        let path = dir.path().join("private").join("bookkeeping-2023.xlsx");
        save_bookkeeping_workbook(&path, &wb).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600, "the workbook is the owner's alone");
        }
        let (plain, _) = xlsx::load_workbook(&path).unwrap();
        let (mut loaded, year) = open_or_upgrade_bookkeeping_workbook(&path).unwrap();
        assert_eq!(year, 2023);
        assert!(loaded.sheet_by_name(SHEET_LINKS).unwrap().hidden, "the hidden sheet stays hidden");
        assert_eq!(existing_tx_ids(&loaded), existing_tx_ids(&wb));
        assert_eq!(resolve_row_link(&loaded, SHEET_BANK, 2).map(|link| link.provenance).as_deref(), Some("camt053:bank-2023.xml"));

        // Every figure is a formula, in the saved file itself and after the upgrade pass.
        for book in [&plain, &loaded] {
            let sheet = book.sheet_by_name(SHEET_VAT).unwrap();
            let mut formulas = 0;
            for (pos, cell) in sheet.cells_iter().filter(|((row, col), cell)| *row >= 3 && *col >= 2 && !cell.input.is_empty()) {
                assert!(cell.input.starts_with('='), "{} holds {:?}, not a formula", makepad_app_sheets::sheet::pos_name(pos), cell.input);
                assert!(sheet.value(pos).err().is_none(), "{} evaluates to {:?}", makepad_app_sheets::sheet::pos_name(pos), sheet.value(pos));
                formulas += 1;
            }
            assert_eq!(formulas, 310, "62 formulas for each quarter and for the full year");
            assert_eq!(sheet.value(at("C1")), Value::Num(2023.0));
        }
        for (cell, cents, what) in [
            ("C4", 100_000, "1a Q1 base"),
            ("D4", 21_000, "1a Q1 VAT"),
            ("C5", 10_000, "1b Q1 base"),
            ("D5", 900, "1b Q1 VAT"),
            ("D12", 21_900, "5a Q1"),
            ("C13", 20_000, "5b Q1 base"),
            ("D13", 4_200, "5b Q1"),
            ("D14", 17_700, "5e/5g Q1: payable"),
            ("E7", 50_000, "3a Q2"),
            ("E8", 80_000, "3b Q2"),
            ("F12", 0, "5a Q2: 3a and 3b carry no VAT"),
            ("E18", 5_000, "OUT-9 Q2"),
            ("F13", 450, "5b Q2"),
            ("F14", -450, "5e/5g Q2: refundable"),
            ("G9", 5_000, "4a Q3 base"),
            ("H9", 1_050, "4a Q3: 21% self-assessed"),
            ("G10", 10_000, "4b Q3 base"),
            ("H10", 2_100, "4b Q3: 21% self-assessed"),
            ("H12", 3_150, "5a Q3 holds the reverse charge"),
            ("H13", 3_150, "5b Q3 deducts it again"),
            ("H14", 0, "5e/5g Q3: reverse charge nets to nothing"),
            ("I4", 200_000, "1a Q4 base"),
            ("J12", 42_000, "5a Q4"),
            ("J13", 2_100, "5b Q4"),
            ("J14", 39_900, "5e/5g Q4"),
            ("K4", 300_000, "1a full year"),
            ("L12", 67_050, "5a full year"),
            ("L13", 9_900, "5b full year"),
            ("L14", 57_150, "5e/5g full year"),
            ("C37", 131_900, "bank in Q1"),
            ("C38", 131_900, "bank in Q1 settled by invoices"),
            ("C40", 0, "no variance in Q1"),
            ("C41", 24_200, "bank out Q1"),
            ("I42", 12_100, "bank out Q4 settled by an invoice"),
            ("I43", 100_000, "non-VAT out Q4"),
            ("I44", 999, "Q4 variance: the payment without an invoice"),
            ("I45", 400, "4 transactions in Q4"),
            ("I47", 100, "1 missing invoice in Q4"),
            ("I48", 75, "75% ready in Q4"),
            ("K45", 1_200, "12 transactions in the year"),
            ("K24", 400, "four 0% business invoices in the year"),
        ] {
            assert_eq!(summary(&loaded, cell), cents, "{what} ({cell}) after the round trip");
            assert_eq!(summary(&wb, cell), cents, "{what} ({cell}) before it");
        }
        assert_eq!(summary_text(&loaded, "K48"), "91.7%", "11 of 12, not the sum of four percentages");
        assert!(summary_text(&loaded, "B3").contains("kasstelsel") && summary_text(&loaded, "B36").contains("kasstelsel"), "the sheet says which basis it works on");
        let ready = compute_audit_readiness(&loaded, None);
        assert_eq!((ready.total_tx, ready.matched, ready.verified, ready.needs_review, ready.missing_invoice, ready.zero_vat_invoices), (12, 11, 0, 0, 1, 4));
        assert_eq!(compute_audit_readiness(&loaded, Some("2023 Q4")).total_tx, 4);
        assert_eq!(ready.pill_text(), "Matched 11/12 · 0 Needs Review · 1 Missing Invoices");

        // The same statement again adds nothing; another year moves every quarter key.
        let mut again: Vec<BankTransaction> = vec![tx("2023-12-20", -999, "Unknown shop", "card payment")];
        assert_eq!(import(&mut loaded, again.clone()), ImportSummary { added: 0, skipped_duplicates: 1, warnings: Vec::new() });
        again.push(tx("2024-01-02", -100, "Late", "next year"));
        let late = import(&mut loaded, again);
        assert_eq!((late.added, late.skipped_duplicates, late.warnings.len()), (1, 1, 1), "a transaction of another year is imported with a warning: {:?}", late.warnings);
        set_fiscal_year(&mut loaded, 2024);
        assert_eq!((fiscal_year(&loaded), summary_text(&loaded, "E2"), summary(&loaded, "C45"), summary(&loaded, "L12")), (Some(2024), "2024 Q2".to_owned(), 100, 0));
        assert!(loaded.undo());
        assert_eq!((fiscal_year(&loaded), summary(&loaded, "L12")), (Some(2023), 67_050));

        // A figure someone typed over is a formula again once the workbook is opened.
        loaded.select_sheet_by_name(SHEET_VAT);
        loaded.set_input(at("D14"), "123");
        save_bookkeeping_workbook(&path, &loaded).unwrap();
        let (repaired, _) = open_or_upgrade_bookkeeping_workbook(&path).unwrap();
        assert_eq!(summary(&repaired, "D14"), 17_700);
        std::fs::write(&path, b"not a spreadsheet").unwrap();
        assert!(open_or_upgrade_bookkeeping_workbook(&path).is_err());
        let other = dir.path().join("other.xlsx");
        save_bookkeeping_workbook(&other, &Workbook::default()).unwrap();
        assert!(open_or_upgrade_bookkeeping_workbook(&other).err().is_some_and(|error| error.contains("not a bookkeeping workbook")));
    }

    #[test]
    fn separates_zero_vat_intra_eu_and_non_eu_us_with_icp_vat_id_warnings() {
        use VatCategory::*;
        let mut wb = new_bookkeeping_workbook(2023, "EUR", "books@example.test");
        book(
            &mut wb,
            &[
                ("2023-01-05", 121_000, Nl21, 100_000, 21_000, "NL", ""),
                ("2023-01-06", 30_000, ZeroVat, 30_000, 0, "NL", ""),
                ("2023-01-09", 50_000, ExportNonEu3a, 50_000, 0, "usa", ""),
                ("2023-01-12", 80_000, EuSalesIcp3b, 80_000, 0, "DE", "de 123 456 789"),
                ("2023-01-13", 40_000, EuSalesIcp3b, 40_000, 0, "FR", ""),
                ("2023-02-01", -24_200, Nl21, 20_000, 4_200, "NL", ""),
                ("2023-02-02", -15_000, ZeroVat, 15_000, 0, "NL", ""),
                ("2023-02-03", -7_500, Exempt, 7_500, 0, "NL", ""),
                ("2023-02-06", -10_000, EuReverseCharge4b, 10_000, 0, "DE", "DE812871812"),
                ("2023-02-07", -5_000, NonEuReverseCharge4a, 5_000, 0, "US", ""),
            ],
        );
        let bank = wb.sheet_by_name(SHEET_BANK).unwrap();
        assert_eq!((bank.display(at("N4")), bank.display(at("O5")), bank.input(at("M10")), bank.input(at("M11")), bank.input(at("M3"))), ("US".to_owned(), "DE123456789".to_owned(), "=ROUND(L10*0.21,2)", "=ROUND(L11*0.21,2)", "0.00"));
        assert_eq!(compute_audit_readiness(&wb, None).direction_category_mismatches, 0);
        for (cell, cents, what) in [
            ("C6", 30_000, "1e: a domestic 0% sale has its own rubriek"),
            ("C7", 50_000, "3a: the US export"),
            ("C8", 120_000, "3b: both intra-EU sales"),
            ("D27", 200, "EU-3b counts 2 sales"),
            ("C28", 100, "EU-3b-ID: one 3b sale has no VAT ID"),
            ("C9", 5_000, "4a base"),
            ("D9", 1_050, "4a self-assessed VAT"),
            ("C10", 10_000, "4b base"),
            ("D10", 2_100, "4b self-assessed VAT"),
            ("C19", 15_000, "OUT-0: the 0% purchase invoice"),
            ("D19", 0, "OUT-0 carries no VAT"),
            ("C20", 7_500, "OUT-EX: the exempt purchase"),
            ("D20", 0, "OUT-EX carries no VAT"),
            ("C21", 37_500, "OUT-0-ALL = OUT-0 + OUT-EX + 4a + 4b"),
            ("C22", 57_500, "OUT-ALL"),
            ("C23", 0, "IN-EX"),
            ("C24", 800, "0%-CNT counts 8 invoices"),
            ("C13", 35_000, "5b base: NL 21% + NL 9% + 4a + 4b, not OUT-0 or OUT-EX"),
            ("D13", 7_350, "5b VAT"),
            ("D12", 24_150, "5a VAT"),
            ("D14", 16_800, "5e/5g: the reverse charge nets to nothing"),
            ("C31", 130_000, "EU-TOT = 3b + 4b, without 3a and 4a"),
            ("D31", 300, "three intra-EU rows"),
            ("C32", 50_000, "NONEU-3a"),
            ("C33", 5_000, "NONEU-4a"),
            ("C30", 0, "EU-4b-ID"),
            ("C34", 0, "EU-US-CHK"),
            ("K28", 100, "EU-3b-ID over the year"),
        ] {
            assert_eq!(summary(&wb, cell), cents, "{what} ({cell})");
        }
        assert_eq!((summary_text(&wb, "D28"), summary_text(&wb, "L28")), ("WARNING: 1 ICP 3b missing EU VAT ID".to_owned(), "WARNING: 1 ICP 3b missing EU VAT ID".to_owned()));
        assert_eq!((summary_text(&wb, "D30"), summary_text(&wb, "D34"), summary_text(&wb, "L34")), ("OK".to_owned(), "OK".to_owned(), "OK".to_owned()));
        let ready = compute_audit_readiness(&wb, Some("2023 Q1"));
        assert_eq!((ready.zero_vat_invoices, ready.icp_3b_missing_or_invalid_vat_id, ready.eu_non_eu_mismatches), (8, 1, 0));

        // A US supplier booked as intra-EU: it counts where it was put, and both checks say so.
        book(&mut wb, &[("2023-03-01", -2_000, EuReverseCharge4b, 2_000, 0, "US", "")]);
        for (cell, cents, what) in [
            ("C10", 12_000, "4b holds the misbooked row"),
            ("D10", 2_520, "with its self-assessed VAT"),
            ("C21", 39_500, "OUT-0-ALL"),
            ("C34", 100, "EU-US-CHK finds 1 US row in intra-EU"),
            ("C30", 100, "and it has no EU VAT ID"),
            ("D14", 16_800, "5e/5g is unchanged: the reverse charge still nets out"),
            ("C31", 132_000, "EU-TOT"),
        ] {
            assert_eq!(summary(&wb, cell), cents, "{what} ({cell})");
        }
        assert_eq!((summary_text(&wb, "D34"), summary_text(&wb, "L34")), ("ERROR: US row in Intra-EU 3b/4b!".to_owned(), "ERROR: US row in Intra-EU 3b/4b!".to_owned()));
        assert_eq!(summary_text(&wb, "D30"), "WARNING: 1 4b missing EU VAT ID");
        let ready = compute_audit_readiness(&wb, None);
        assert_eq!((ready.icp_3b_missing_or_invalid_vat_id, ready.eu_non_eu_mismatches), (1, 1));
        assert_eq!(ready.pill_text(), "Matched 11/11 · 0 Needs Review · 0 Missing Invoices · ⚠ 1 ICP VAT ID · ⚠ 1 EU/US mismatch");

        // A VAT ID that is not an EU one is as good as none; a British "EU" sale is a mismatch.
        book(&mut wb, &[("2023-03-02", 10_000, EuSalesIcp3b, 10_000, 0, "GB", "GB123456789")]);
        let ready = compute_audit_readiness(&wb, None);
        assert_eq!((ready.icp_3b_missing_or_invalid_vat_id, ready.eu_non_eu_mismatches, ready.direction_category_mismatches), (2, 2, 0));

        // A purchase category on money in, a sales category on money out: no rubriek counts them, and the pill says so.
        // A reverse charge the person assessed themselves is kept as they wrote it.
        book(&mut wb, &[("2023-03-03", 3_000, EuReverseCharge4b, 3_000, 700, "DE", "DE812871812"), ("2023-03-04", -4_000, ExportNonEu3a, 4_000, 0, "US", "")]);
        assert_eq!(wb.sheet_by_name(SHEET_BANK).unwrap().input(at("M14")), "7.00", "a stated reverse-charge VAT is no formula");
        let ready = compute_audit_readiness(&wb, None);
        assert_eq!(ready.direction_category_mismatches, 2);
        assert!(ready.pill_text().ends_with(" · ⚠ 2 In/Out VAT mismatch"), "{}", ready.pill_text());
    }

    #[test]
    fn imports_virtual_mailbox_xlsx_preserving_mail_links_idempotently() {
        let dir = TempDir::new("bookkeeping-vmb");
        let path = dir.path().join("2023-invoices.xlsx");
        let mut mailbox = MailboxBook::create(&config(QueryTemplateId::Invoices, path.clone()));
        let cells = |values: [&str; 12]| values.iter().map(|value| (*value).to_owned()).collect::<Vec<_>>();
        // Date, Vendor, Country, VAT ID, Invoice #, Description, VAT Treatment, Subtotal, VAT / Tax, Total, Currency, Status
        let rows = [
            ("m1", "a1", "hetzner.pdf", cells(["2023-01-15", "Hetzner Online GmbH", "de", "DE 812 871 812", "R0012345", "Cloud servers", "EU Reverse Charge (4b)", "100.00", "0.00", "100.00", "EUR", "Paid"])),
            ("m2", "a2", "kpn  2023.pdf", cells(["2023-02-01", "KPN B.V.", "NL", "", "KPN-77", "=cmd|' /C calc'!A0", "", "€ 37,19", "7,81", "45.00", "EUR", ""])),
            ("m3", "a3", "openai.pdf", cells(["2023-02-10", "OpenAI LLC", "US", "", "OAI-1", "API usage", "", "50.00", "0.00", "50.00", "EUR", ""])),
            ("m4", "a4", "scaleway.pdf", cells(["2023-03-03", "Scaleway SAS", "FR", "", "SCW-9", "Storage", "", "20.00", "0.00", "20.00", "EUR", ""])),
            ("m5", "a5", "verzekering.pdf", cells(["2023-03-10", "Verzekeraar NV", "NL", "", "POL-5", "Insurance", "Exempt (0%)", "75.00", "0.00", "75.00", "EUR", ""])),
            ("m6", "a6", "odd.pdf", cells(["2023-03-20", "Wrong Corp", "US", "", "W-1", "Misfiled", "EU Reverse Charge (4b)", "10.00", "0.00", "10.00", "EUR", ""])),
        ];
        for (msg_key, attachment_id, attachment_name, row) in &rows {
            let source = RowSource { msg_key, thread_id: "thread", subject: "Your invoice" };
            assert!(mailbox.append_row(source, row, attachment_id, attachment_name, &format!("/cache/{attachment_name}"), "an invoice").unwrap().appended);
        }
        assert!(mailbox.save(&path).unwrap());

        let mut wb = new_bookkeeping_workbook(2023, "EUR", "books@example.test");
        let summary_of_import = import_virtual_mailbox_xlsx(&mut wb, &path, InvoiceKind::Expenses).unwrap();
        assert_eq!((summary_of_import.added, summary_of_import.skipped_duplicates), (6, 0));
        assert_eq!(summary_of_import.warnings.len(), 1, "the US supplier filed as intra-EU is reported: {:?}", summary_of_import.warnings);
        let found = invoice_rows(&wb, InvoiceKind::Expenses);
        assert_eq!(
            found.iter().map(|row| (row.date.as_str(), row.party.as_str(), row.country.as_str(), row.vat_id.as_str(), row.category.as_str(), row.net_cents, row.vat_cents, row.total_cents, row.paid_status.as_str())).collect::<Vec<_>>(),
            [
                ("2023-01-15", "Hetzner Online GmbH", "DE", "DE812871812", "EU Reverse Charge (4b)", 10_000, 0, 10_000, "Unpaid"),
                ("2023-02-01", "KPN B.V.", "NL", "", "NL 21%", 3_719, 781, 4_500, "Unpaid"),
                ("2023-02-10", "OpenAI LLC", "US", "", "Non-EU/US (4a)", 5_000, 0, 5_000, "Unpaid"),
                ("2023-03-03", "Scaleway SAS", "FR", "", "EU Reverse Charge (4b)", 2_000, 0, 2_000, "Unpaid"),
                ("2023-03-10", "Verzekeraar NV", "NL", "", "Exempt (0%)", 7_500, 0, 7_500, "Unpaid"),
                ("2023-03-20", "Wrong Corp", "US", "", "EU Reverse Charge (4b)", 1_000, 0, 1_000, "Unpaid"),
            ],
            "countries, VAT IDs and categories: a 0% invoice is 4b in the EU, 4a outside it, exempt when it says so, never private"
        );
        let sheet = wb.sheet_by_name(SHEET_EXPENSES).unwrap();
        assert_eq!((sheet.display(at("B2")), sheet.display(at("I3")), sheet.input(at("K3")), sheet.display(at("Q3"))), ("2023 Q1".to_owned(), "21%".to_owned(), "=ROUND(H3+J3,2)", "=cmd|' /C calc'!A0".to_owned()), "invoice text is shown, never evaluated");
        assert!(sheet.display(at("Q7")).contains("Country US is Non-EU"), "the mismatch is in the row's notes: {}", sheet.display(at("Q7")));
        assert_eq!(sheet.hyperlink(at("O2")).map(|link| link.target.as_str()), Some("https://mail.google.com/mail/u/0/#all/m1"));
        assert_eq!((sheet.display(at("O2")), sheet.display(at("P2"))), ("Open Email".to_owned(), "hetzner.pdf".to_owned()));
        assert_eq!(sheet.hyperlink(at("P2")).map(|link| link.target.as_str()), Some("file:///cache/hetzner.pdf"));
        let link = resolve_row_link(&wb, SHEET_EXPENSES, 2).unwrap();
        assert_eq!(
            (link.msg_key.as_str(), link.thread_id.as_str(), link.attachment_id.as_str(), link.attachment_name.as_str(), link.local_pdf_path.as_str(), link.email_subject.as_str(), link.source_file.as_str(), link.provenance.as_str()),
            ("m1", "thread", "a1", "hetzner.pdf", "/cache/hetzner.pdf", "Your invoice", "2023-invoices.xlsx", "vmb:2023-invoices.xlsx")
        );
        assert_eq!(resolve_row_link(&wb, SHEET_SALES, 2), None);
        // A file name with two spaces in a row still names its file.
        let spaced = resolve_row_link(&wb, SHEET_EXPENSES, 3).unwrap();
        assert_eq!((spaced.attachment_name.as_str(), spaced.local_pdf_path.as_str()), ("kpn  2023.pdf", "/cache/kpn  2023.pdf"));
        // Open intra-EU purchases without a VAT ID show on the summary before any bank row exists.
        assert_eq!((summary(&wb, "C30"), summary_text(&wb, "D30")), (200, "WARNING: 2 4b missing EU VAT ID".to_owned()));
        assert_eq!(compute_audit_readiness(&wb, None).eu_non_eu_mismatches, 1);

        let again = import_virtual_mailbox_xlsx(&mut wb, &path, InvoiceKind::Expenses).unwrap();
        assert_eq!((again.added, again.skipped_duplicates), (0, 6), "the same spreadsheet again adds nothing");
        assert!(wb.undo() && !wb.can_undo(), "the import was one step, the repeat none");
        assert!(invoice_rows(&wb, InvoiceKind::Expenses).is_empty() && link_records(&wb).is_empty());
        assert!(wb.redo());
        assert_eq!(invoice_rows(&wb, InvoiceKind::Expenses).len(), 6);

        // The same invoices as sales: the country alone tells 3b from 3a.
        let sales = import_virtual_mailbox_xlsx(&mut wb, &path, InvoiceKind::Sales).unwrap();
        assert_eq!(sales.added, 6);
        assert_eq!(invoice_rows(&wb, InvoiceKind::Sales).iter().map(|row| row.category.clone()).collect::<Vec<_>>(), ["EU Reverse Charge (4b)", "NL 21%", "Export Non-EU (3a)", "EU Sales ICP (3b)", "Exempt (0%)", "EU Reverse Charge (4b)"]);
        assert!(import_virtual_mailbox_xlsx(&mut wb, &dir.path().join("missing.xlsx"), InvoiceKind::Sales).is_err());
    }

    #[test]
    fn summary_formulas_reach_every_row_as_the_data_grows() {
        let mut wb = new_bookkeeping_workbook(2023, "EUR", "");
        let many: Vec<BankTransaction> = (0..460).map(|i| tx("2023-05-01", 100 + i, "Customer", &format!("payment {i}"))).collect();
        assert_eq!(import(&mut wb, many).added, 460);
        let c4 = |wb: &Workbook| wb.sheet_by_name(SHEET_VAT).unwrap().input(at("C4")).to_owned();
        assert!(c4(&wb).contains("'Bank Transactions'!$L$2:$L$1000,") && c4(&wb).contains("$K$2:$K$1000,"), "row 461 is within 50 of 500: {}", c4(&wb));
        assert!(wb.sheet_by_name(SHEET_VAT).unwrap().input(at("C28")).contains("'Money In (Sales)'!$B$2:$B$500,"), "the invoice sheets keep their bound");
        assert!(wb.sheet_by_name(SHEET_VAT).unwrap().input(at("C38")).contains("'Bank Transactions'!$G$2:$G$1000,"), "settled bank money is read off the bank sheet");
        assert_eq!(summary(&wb, "E45"), 46_000, "all 460 rows are counted");
        assert_eq!(summary(&wb, "E37"), (0..460).map(|i| 100 + i).sum::<i64>() * 100 / 100);
        assert!(wb.undo());
        assert!(c4(&wb).contains("$L$2:$L$500,"), "the bound goes back with the rows");
        assert_eq!(summary(&wb, "E45"), 0);
        // Rows pasted in by hand are reached once the bounds are checked.
        let sales = wb.sheet_index(SHEET_SALES).unwrap();
        wb.sheets[sales].set_cell_raw((470, 0), "2023-01-01", CellFormat::default(), None);
        ensure_formula_row_bounds(&mut wb);
        assert!(wb.sheet_by_name(SHEET_VAT).unwrap().input(at("C28")).contains("'Money In (Sales)'!$B$2:$B$1000,"));
        assert_eq!(required_bound(450), 500);
        assert_eq!(required_bound(451), 1000);
        assert_eq!(required_bound(1200), 1500);
    }
}
