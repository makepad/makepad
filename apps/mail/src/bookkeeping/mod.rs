//! Bookkeeping and quarterly Dutch/EU VAT: bank statements in
//! ([`bank_import`]), a five-sheet workbook whose VAT summary is all live
//! formulas ([`workbook`]), and the matcher that links bank rows to
//! invoices without a model ([`matcher`]).
//!
//! On top of that sits the assistant: a local model that works on the
//! books with eleven bounded tools ([`tools`]), a worker that reads mail,
//! PDFs and the disk off the UI thread ([`io_worker`]), and the loop that
//! runs the model's tool calls turn by turn ([`agent`]).
//!
//! Nothing here opens a window. The network and the model are reached
//! through seams that tests fill with scripted ones, so the whole engine
//! is driven and asserted offline. Money is integer cents everywhere
//! outside a spreadsheet cell.

pub mod agent;
pub mod bank_import;
pub mod io_worker;
pub mod matcher;
pub mod tools;
pub mod workbook;

pub use bank_import::BankTransaction;

/// What the bookkeeping view asks its window to do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BookkeepingAction {
    #[default]
    None,
    /// Show this message in the main mail window.
    OpenEmailInMainWindow { msg_key: String },
}

/// The reconciliation state of one bank row (`Match Status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MatchStatus {
    Matched,
    AutoMatched,
    NeedsReview,
    MissingInvoice,
    NonVatTransfer,
    Verified,
}

impl MatchStatus {
    pub const ALL: [MatchStatus; 6] = [Self::Matched, Self::AutoMatched, Self::NeedsReview, Self::MissingInvoice, Self::NonVatTransfer, Self::Verified];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Matched => "Matched",
            Self::AutoMatched => "Auto-Matched",
            Self::NeedsReview => "Needs Review",
            Self::MissingInvoice => "Missing Invoice",
            Self::NonVatTransfer => "Non-VAT / Transfer",
            Self::Verified => "Verified",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        let s = s.trim();
        Self::ALL.into_iter().find(|status| status.as_str().eq_ignore_ascii_case(s))
    }
}

/// Which invoice sheet a row lives on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvoiceKind {
    /// `Money In (Sales)`
    Sales,
    /// `Money Out (Expenses)`
    Expenses,
}

/// One quarter of a fiscal year, as the `Quarter` columns spell it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct QuarterPeriod {
    pub year: i32,
    /// 1..=4
    pub quarter: u8,
}

impl QuarterPeriod {
    pub fn of_iso_date(iso: &str) -> Option<Self> {
        let day = makepad_civil_time::parse_iso(iso.get(..10)?)?;
        let (year, month, _) = makepad_civil_time::to_ymd(day);
        Some(Self { year, quarter: ((month - 1) / 3 + 1) as u8 })
    }

    /// `"2023 Q2"`
    pub fn label(self) -> String {
        format!("{} Q{}", self.year, self.quarter)
    }

    pub fn parse(label: &str) -> Option<Self> {
        let (year, quarter) = label.trim().split_once(" Q")?;
        let quarter: u8 = quarter.parse().ok()?;
        (1..=4).contains(&quarter).then_some(Self { year: year.parse().ok()?, quarter })
    }
}

/// The Dutch VAT treatment of one row. The strings are those of the
/// `Invoices` template's `VAT Treatment` column, one to one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VatCategory {
    /// "NL 21%"
    Nl21,
    /// "NL 9%"
    Nl9,
    /// "0% VAT": a domestic or general 0%-rated invoice (1e sales, OUT-0 purchases).
    ZeroVat,
    /// "Exempt (0%)": a VAT-exempt invoice (insurance, bank, medical).
    Exempt,
    /// "EU Reverse Charge (4b)": an intra-EU purchase, 0% on the invoice.
    EuReverseCharge4b,
    /// "Non-EU/US (4a)": a purchase from outside the EU; never intra-EU.
    NonEuReverseCharge4a,
    /// "EU Sales ICP (3b)": intra-EU B2B sales at 0%; needs the buyer's EU VAT ID.
    EuSalesIcp3b,
    /// "Export Non-EU (3a)": sales outside the EU at 0%; not ICP.
    ExportNonEu3a,
    /// "Private / Non-VAT": transfers, tax payments, private draws. Never an invoice.
    PrivateNonVat,
}

impl VatCategory {
    pub const ALL: [VatCategory; 9] = [
        Self::Nl21,
        Self::Nl9,
        Self::ZeroVat,
        Self::Exempt,
        Self::EuReverseCharge4b,
        Self::NonEuReverseCharge4a,
        Self::EuSalesIcp3b,
        Self::ExportNonEu3a,
        Self::PrivateNonVat,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nl21 => "NL 21%",
            Self::Nl9 => "NL 9%",
            Self::ZeroVat => "0% VAT",
            Self::Exempt => "Exempt (0%)",
            Self::EuReverseCharge4b => "EU Reverse Charge (4b)",
            Self::NonEuReverseCharge4a => "Non-EU/US (4a)",
            Self::EuSalesIcp3b => "EU Sales ICP (3b)",
            Self::ExportNonEu3a => "Export Non-EU (3a)",
            Self::PrivateNonVat => "Private / Non-VAT",
        }
    }

    /// The canonical strings and their common spellings, in any letter
    /// case. The older `"0% / Exempt"` reads as `ZeroVat`, never as private.
    pub fn from_str(s: &str) -> Option<Self> {
        let folded = s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        if let Some(category) = Self::ALL.into_iter().find(|category| category.as_str().eq_ignore_ascii_case(&folded)) {
            return Some(category);
        }
        Some(match folded.as_str() {
            "21%" | "nl21" | "nl 21" | "1a" => Self::Nl21,
            "9%" | "nl9" | "nl 9" | "1b" => Self::Nl9,
            "0%" | "zero vat" | "zero-rated" | "zero rated" | "1e" | "0% / exempt" => Self::ZeroVat,
            "exempt" | "vrijgesteld" => Self::Exempt,
            "4b" | "btw verlegd eu" | "intra-eu (4b)" => Self::EuReverseCharge4b,
            "4a" | "non-eu reverse charge (4a)" | "us (4a)" => Self::NonEuReverseCharge4a,
            "3b" | "icp (3b)" => Self::EuSalesIcp3b,
            "3a" | "export (3a)" => Self::ExportNonEu3a,
            "non-vat" | "private" => Self::PrivateNonVat,
            _ => return None,
        })
    }

    /// The nominal Dutch rate in basis points. 4a and 4b are self-assessed
    /// at the standard 21%.
    pub fn default_rate_bps(self) -> i64 {
        match self {
            Self::Nl21 | Self::EuReverseCharge4b | Self::NonEuReverseCharge4a => 2100,
            Self::Nl9 => 900,
            Self::ZeroVat | Self::Exempt | Self::EuSalesIcp3b | Self::ExportNonEu3a | Self::PrivateNonVat => 0,
        }
    }

    pub fn is_intra_eu(self) -> bool {
        matches!(self, Self::EuSalesIcp3b | Self::EuReverseCharge4b)
    }

    pub fn is_non_eu(self) -> bool {
        matches!(self, Self::ExportNonEu3a | Self::NonEuReverseCharge4a)
    }

    /// A business invoice billed at 0% VAT: never dropped, never private.
    pub fn is_zero_vat_on_invoice(self) -> bool {
        matches!(self, Self::ZeroVat | Self::Exempt | Self::EuReverseCharge4b | Self::NonEuReverseCharge4a | Self::EuSalesIcp3b | Self::ExportNonEu3a)
    }

    /// Whether the Netherlands self-assesses VAT on this purchase.
    pub fn is_reverse_charge(self) -> bool {
        matches!(self, Self::EuReverseCharge4b | Self::NonEuReverseCharge4a)
    }

    /// Whether a row of this direction can carry the category. The VAT
    /// summary sums 3a and 3b over money in and 4a and 4b over money out
    /// only: a row booked the other way round is in no rubriek at all.
    pub fn matches_direction(self, money_in: bool) -> bool {
        match self {
            Self::EuSalesIcp3b | Self::ExportNonEu3a => money_in,
            Self::EuReverseCharge4b | Self::NonEuReverseCharge4a => !money_in,
            _ => true,
        }
    }

    /// Why a row of the other direction cannot carry the category, in words to act on.
    pub fn direction_mismatch(self, money_in: bool) -> Option<String> {
        if self.matches_direction(money_in) {
            return None;
        }
        Some(if money_in {
            format!("{} is a purchase category and this is money in (a sale): the VAT summary counts 4a/4b only for money out. A sale is NL 21%, NL 9%, 0% VAT, Exempt (0%), EU Sales ICP (3b) or Export Non-EU (3a)", self.as_str())
        } else {
            format!("{} is a sales category and this is money out (a purchase): the VAT summary counts 3a/3b only for money in. A purchase is NL 21%, NL 9%, 0% VAT, Exempt (0%), EU Reverse Charge (4b) or Non-EU/US (4a)", self.as_str())
        })
    }
}

/// The 26 EU member states other than the Netherlands (ISO 3166-1 alpha-2).
pub const EU_MEMBER_COUNTRIES_EXCL_NL: &[&str] =
    &["AT", "BE", "BG", "CY", "CZ", "DE", "DK", "EE", "ES", "FI", "FR", "GR", "HR", "HU", "IE", "IT", "LT", "LU", "LV", "MT", "PL", "PT", "RO", "SE", "SI", "SK"];

/// The VAT ID prefixes of those states (Greece writes "EL").
pub const EU_VAT_ID_PREFIXES_EXCL_NL: &[&str] =
    &["AT", "BE", "BG", "CY", "CZ", "DE", "DK", "EE", "EL", "ES", "FI", "FR", "HR", "HU", "IE", "IT", "LT", "LU", "LV", "MT", "PL", "PT", "RO", "SE", "SI", "SK"];

/// Trimmed and upper case, with `EL` as `GR`, `UK` as `GB` and `USA` as `US`.
pub fn normalize_country_code(raw: &str) -> String {
    let code = raw.trim().to_uppercase();
    match code.as_str() {
        "EL" => "GR".to_owned(),
        "UK" => "GB".to_owned(),
        "USA" => "US".to_owned(),
        _ => code,
    }
}

pub fn is_eu_country_excluding_nl(country_iso2: &str) -> bool {
    EU_MEMBER_COUNTRIES_EXCL_NL.contains(&normalize_country_code(country_iso2).as_str())
}

/// Upper case without spaces, dots or hyphens: `"DE 123 456 789"` is `"DE123456789"`.
pub fn normalize_vat_id(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_whitespace() && !matches!(c, '.' | '-')).flat_map(char::to_uppercase).collect()
}

/// Whether `vat_id` has the shape of a VAT ID of an EU state other than
/// the Netherlands: its prefix, then 2 to 13 letters and digits with at
/// least one digit.
pub fn is_valid_eu_vat_id_format(vat_id: &str) -> bool {
    let id = normalize_vat_id(vat_id);
    let Some(prefix) = id.get(..2) else {
        return false;
    };
    let rest = &id[2..];
    EU_VAT_ID_PREFIXES_EXCL_NL.contains(&prefix) && (2..=13).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric()) && rest.bytes().any(|b| b.is_ascii_digit())
}

/// The VAT category of an invoice, from what it says and where its
/// counterparty is, with a warning when the two disagree. An invoice is
/// never `PrivateNonVat`.
pub fn infer_vat_category_from_invoice(kind: InvoiceKind, explicit_treatment: &str, country_iso2: &str, net_cents: i64, vat_cents: i64) -> (VatCategory, Option<String>) {
    let country = normalize_country_code(country_iso2);
    let eu = is_eu_country_excluding_nl(&country);
    let mut private_given = false;
    match VatCategory::from_str(explicit_treatment) {
        Some(VatCategory::PrivateNonVat) => private_given = true,
        Some(category) => {
            let place = if category.is_intra_eu() && !country.is_empty() && !eu {
                Some(format!("Country {country} is Non-EU; expected 3a/4a instead of Intra-EU"))
            } else if category.is_non_eu() && eu {
                Some(format!("Country {country} is Intra-EU; expected 3b/4b instead of Non-EU"))
            } else {
                None
            };
            // A sales invoice with a purchase category (or the reverse) would be in no rubriek.
            let direction = category.direction_mismatch(kind == InvoiceKind::Sales);
            let warnings: Vec<String> = place.into_iter().chain(direction).collect();
            return (category, (!warnings.is_empty()).then(|| warnings.join("; ")));
        }
        None => {}
    }
    let (category, warning) = if vat_cents != 0 {
        // The rate as the invoice applies it, in tenths of a percent of the net amount.
        let (net, vat) = (net_cents.unsigned_abs() as u128, vat_cents.unsigned_abs() as u128);
        if net > 0 && (195 * net..=225 * net).contains(&(1000 * vat)) {
            (VatCategory::Nl21, None)
        } else if net > 0 && (75 * net..=105 * net).contains(&(1000 * vat)) {
            (VatCategory::Nl9, None)
        } else {
            (VatCategory::Nl21, Some("VAT is neither 21% nor 9% of the net amount; review the VAT category".to_owned()))
        }
    } else {
        let foreign = !country.is_empty() && country != "NL";
        let category = match (kind, eu, foreign) {
            (InvoiceKind::Sales, true, _) => VatCategory::EuSalesIcp3b,
            (InvoiceKind::Sales, false, true) => VatCategory::ExportNonEu3a,
            (InvoiceKind::Expenses, true, _) => VatCategory::EuReverseCharge4b,
            (InvoiceKind::Expenses, false, true) => VatCategory::NonEuReverseCharge4a,
            _ => VatCategory::ZeroVat,
        };
        (category, None)
    };
    if private_given {
        let note = format!("An invoice cannot be Private / Non-VAT; classified as {}", category.as_str());
        return (category, Some(warning.map_or(note.clone(), |warning| format!("{note}; {warning}"))));
    }
    (category, warning)
}

/// How far the bank rows of a period are reconciled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuditReadiness {
    pub total_tx: usize,
    pub verified: usize,
    /// Matched, Auto-Matched and Non-VAT / Transfer.
    pub matched: usize,
    pub needs_review: usize,
    pub missing_invoice: usize,
    /// Bank rows that carry a 0%-on-invoice business category.
    pub zero_vat_invoices: usize,
    /// 3b rows whose VAT ID is blank or not an EU VAT ID.
    pub icp_3b_missing_or_invalid_vat_id: usize,
    /// A non-EU country in 3b/4b, or an EU country in 3a/4a.
    pub eu_non_eu_mismatches: usize,
    /// 4a/4b on money in or a sales invoice, 3a/3b on money out or a
    /// purchase invoice: such a row is in no rubriek of the summary.
    pub direction_category_mismatches: usize,
}

impl AuditReadiness {
    /// `"Matched 142/156 · 8 Needs Review · 6 Missing Invoices"`, with the
    /// VAT warnings appended when there are any.
    pub fn pill_text(&self) -> String {
        let mut text = format!("Matched {}/{} · {} Needs Review · {} Missing Invoices", self.matched + self.verified, self.total_tx, self.needs_review, self.missing_invoice);
        if self.icp_3b_missing_or_invalid_vat_id > 0 {
            text.push_str(&format!(" · ⚠ {} ICP VAT ID", self.icp_3b_missing_or_invalid_vat_id));
        }
        if self.eu_non_eu_mismatches > 0 {
            text.push_str(&format!(" · ⚠ {} EU/US mismatch", self.eu_non_eu_mismatches));
        }
        if self.direction_category_mismatches > 0 {
            text.push_str(&format!(" · ⚠ {} In/Out VAT mismatch", self.direction_category_mismatches));
        }
        text
    }
}

/// One record of the hidden `_MailLinks` sheet: where a row came from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BookkeepingLink {
    pub sheet_name: String,
    pub row_1based: usize,
    pub tx_id: String,
    pub msg_key: String,
    pub thread_id: String,
    pub attachment_id: String,
    pub attachment_name: String,
    pub local_pdf_path: String,
    pub email_subject: String,
    pub source_file: String,
    pub provenance: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportSummary {
    pub added: usize,
    pub skipped_duplicates: usize,
    pub warnings: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vat_categories_countries_and_vat_ids_keep_eu_and_non_eu_apart() {
        for category in VatCategory::ALL {
            assert_eq!(VatCategory::from_str(category.as_str()), Some(category), "canonical string round trip");
        }
        for (text, category) in [
            ("0%", VatCategory::ZeroVat),
            ("0% / Exempt", VatCategory::ZeroVat),
            ("Zero-Rated", VatCategory::ZeroVat),
            ("vrijgesteld", VatCategory::Exempt),
            ("BTW verlegd EU", VatCategory::EuReverseCharge4b),
            ("Non-EU Reverse Charge (4a)", VatCategory::NonEuReverseCharge4a),
            ("US (4a)", VatCategory::NonEuReverseCharge4a),
            ("ICP (3b)", VatCategory::EuSalesIcp3b),
            ("export (3a)", VatCategory::ExportNonEu3a),
            ("private", VatCategory::PrivateNonVat),
        ] {
            assert_eq!(VatCategory::from_str(text), Some(category), "alias {text}");
        }
        assert_eq!(VatCategory::from_str("something else"), None);
        assert_eq!(VatCategory::EuReverseCharge4b.default_rate_bps(), 2100, "4b is self-assessed at 21%");
        assert_eq!(VatCategory::ZeroVat.default_rate_bps(), 0);
        assert!(VatCategory::Exempt.is_zero_vat_on_invoice() && !VatCategory::PrivateNonVat.is_zero_vat_on_invoice() && !VatCategory::Nl9.is_zero_vat_on_invoice());
        for status in MatchStatus::ALL {
            assert_eq!(MatchStatus::from_str(status.as_str()), Some(status));
        }

        assert_eq!(EU_MEMBER_COUNTRIES_EXCL_NL.len(), 26);
        assert_eq!(EU_VAT_ID_PREFIXES_EXCL_NL.len(), 26);
        assert_eq!(normalize_country_code(" el "), "GR");
        assert_eq!(normalize_country_code("uk"), "GB");
        assert_eq!(normalize_country_code("USA"), "US");
        for eu in ["DE", "IE", "el", "FR", "SE"] {
            assert!(is_eu_country_excluding_nl(eu), "{eu} is an EU state");
        }
        for other in ["NL", "US", "GB", "UK", "CH", "NO", "IS", "CA", "AU", "JP", ""] {
            assert!(!is_eu_country_excluding_nl(other), "{other} is not intra-EU");
        }

        assert_eq!(normalize_vat_id("de 123.456-789"), "DE123456789");
        for valid in ["DE123456789", "IE6388047V", "FR12 345678901", "RO12", "SE123456789012", "EL123456789", "ATU12345678"] {
            assert!(is_valid_eu_vat_id_format(valid), "{valid} is an EU VAT ID");
        }
        for invalid in ["", "DE", "NL123456789B01", "US123456789", "GB123456789", "CHE123456789", "NO123456789", "DEABCDEFG", "DE1", "DE12345678901234"] {
            assert!(!is_valid_eu_vat_id_format(invalid), "{invalid} is not an EU VAT ID");
        }

        use InvoiceKind::{Expenses, Sales};
        let infer = |kind, treatment, country, net, vat| infer_vat_category_from_invoice(kind, treatment, country, net, vat);
        assert_eq!(infer(Expenses, "", "NL", 10000, 2100), (VatCategory::Nl21, None));
        assert_eq!(infer(Expenses, "", "", 10000, 900), (VatCategory::Nl9, None));
        assert_eq!(infer(Expenses, "", "NL", 10000, 1500).0, VatCategory::Nl21);
        assert!(infer(Expenses, "", "NL", 10000, 1500).1.is_some(), "an odd rate is flagged");
        assert_eq!(infer(Sales, "", "DE", 80000, 0), (VatCategory::EuSalesIcp3b, None));
        assert_eq!(infer(Sales, "", "US", 50000, 0), (VatCategory::ExportNonEu3a, None));
        assert_eq!(infer(Sales, "", "uk", 50000, 0), (VatCategory::ExportNonEu3a, None), "post-Brexit UK is not intra-EU");
        assert_eq!(infer(Sales, "", "NL", 30000, 0), (VatCategory::ZeroVat, None));
        assert_eq!(infer(Expenses, "", "IE", 10000, 0), (VatCategory::EuReverseCharge4b, None));
        assert_eq!(infer(Expenses, "", "CH", 5000, 0), (VatCategory::NonEuReverseCharge4a, None));
        assert_eq!(infer(Expenses, "", "", 15000, 0), (VatCategory::ZeroVat, None), "a 0% invoice is never private");
        assert_eq!(infer(Expenses, "Exempt (0%)", "NL", 7500, 0), (VatCategory::Exempt, None));
        let (category, warning) = infer(Expenses, "EU Reverse Charge (4b)", "US", 5000, 0);
        assert_eq!(category, VatCategory::EuReverseCharge4b, "an explicit treatment is kept");
        assert_eq!(warning.as_deref(), Some("Country US is Non-EU; expected 3a/4a instead of Intra-EU"));
        let (category, warning) = infer(Sales, "Export Non-EU (3a)", "DE", 5000, 0);
        assert_eq!(category, VatCategory::ExportNonEu3a);
        assert_eq!(warning.as_deref(), Some("Country DE is Intra-EU; expected 3b/4b instead of Non-EU"));
        let (category, warning) = infer(Expenses, "Private / Non-VAT", "DE", 5000, 0);
        assert_eq!(category, VatCategory::EuReverseCharge4b, "an invoice is never private");
        assert!(warning.is_some());

        assert_eq!(QuarterPeriod::of_iso_date("2023-05-14").map(QuarterPeriod::label).as_deref(), Some("2023 Q2"));
        assert_eq!(QuarterPeriod::parse("2023 Q4"), Some(QuarterPeriod { year: 2023, quarter: 4 }));
        assert_eq!(QuarterPeriod::parse("2023 Q5"), None);
        let ready = AuditReadiness { total_tx: 156, verified: 2, matched: 140, needs_review: 8, missing_invoice: 6, zero_vat_invoices: 3, icp_3b_missing_or_invalid_vat_id: 1, eu_non_eu_mismatches: 2, direction_category_mismatches: 0 };
        assert_eq!(ready.pill_text(), "Matched 142/156 · 8 Needs Review · 6 Missing Invoices · ⚠ 1 ICP VAT ID · ⚠ 2 EU/US mismatch");
        assert!(AuditReadiness { direction_category_mismatches: 3, ..ready }.pill_text().ends_with(" · ⚠ 2 EU/US mismatch · ⚠ 3 In/Out VAT mismatch"));

        // 3a/3b are sales and 4a/4b purchases: the other way round a row is in no rubriek.
        for category in VatCategory::ALL {
            let (sale, purchase) = (category.matches_direction(true), category.matches_direction(false));
            let expected = match category {
                VatCategory::EuSalesIcp3b | VatCategory::ExportNonEu3a => (true, false),
                VatCategory::EuReverseCharge4b | VatCategory::NonEuReverseCharge4a => (false, true),
                _ => (true, true),
            };
            assert_eq!((sale, purchase), expected, "{}", category.as_str());
            assert_eq!((category.direction_mismatch(true).is_none(), category.direction_mismatch(false).is_none()), expected);
        }
        let (category, warning) = infer(Sales, "EU Reverse Charge (4b)", "DE", 5000, 0);
        assert!(category == VatCategory::EuReverseCharge4b && warning.as_deref().is_some_and(|warning| warning.starts_with("EU Reverse Charge (4b) is a purchase category and this is money in")), "{warning:?}");
        let (_, warning) = infer(Expenses, "Export Non-EU (3a)", "DE", 5000, 0);
        assert!(warning.as_deref().is_some_and(|warning| warning.starts_with("Country DE is Intra-EU; expected 3b/4b instead of Non-EU; Export Non-EU (3a) is a sales category and this is money out")), "{warning:?}");
        assert_eq!(infer(Expenses, "Non-EU/US (4a)", "US", 5000, 0).1, None);
    }
}
