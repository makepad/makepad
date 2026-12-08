//! The first pass over the bank rows nobody has booked yet: rules only,
//! no model, the same answer every time.
//!
//! A payment is booked by itself only where nothing argues against it:
//! the exact amount in the same currency, a date near the invoice's, the
//! invoice number or the name confirming it, no second invoice or payment
//! that fits as well, and nothing wrong with its VAT category. Everything
//! else gets a note that says what was found and why it was not booked,
//! and waits for a person (or the model pass that follows).
//!
//! The pass is one `transact_multi` step, so one undo takes it back. A
//! row that is verified, matched or booked as non-VAT is never touched,
//! and neither is a note a person wrote.
//!
//! Cost: every open bank row is compared with every unpaid invoice of its
//! direction whose date is within reach, a few string searches per pair
//! over text prepared once per row. A year of a small business (a few
//! thousand rows and invoices) is some millions of pairs; callers run the
//! pass on a worker, never on the UI thread.

use super::{
    bank_import::format_cents_decimal,
    infer_vat_category_from_invoice, is_valid_eu_vat_id_format,
    workbook::{
        apply_edits, bank_col, bank_rows, classification_edits, invoice_col, invoice_rows, link_edits, link_records, money_format, next_link_row, own_ibans, workbook_currency, BankClassification, BankRow, CellEdit, InvoiceRow, PAID_AUTO_MATCHED,
        PAID_UNPAID, SHEET_BANK, SHEET_LINKS,
    },
    BookkeepingLink, InvoiceKind, MatchStatus, VatCategory,
};
use makepad_app_sheets::sheet::Workbook;
use makepad_search::fold_words;
use std::collections::{BTreeSet, HashMap};

/// What the pass writes in front of its own notes: a note without it is a person's and is kept.
const AUTO: &str = "[auto]";
/// Payment providers pay out many invoices as one credit, less their fee.
const PAYMENT_PROVIDERS: [&str; 5] = ["stripe", "mollie", "adyen", "paypal", "paddle"];
const TRANSFER_WORDS: [&str; 6] = ["belastingdienst", "omzetbelasting", "loonheffing", "vennootschapsbelasting", "eigen rekening", "spaarrekening"];
const BANK_COST_WORDS: [&str; 2] = ["bankkosten", "zakelijk pakket"];
/// Words that tell no two companies apart.
const LEGAL_FORMS: [&str; 14] = ["gmbh", "ltd", "limited", "llc", "inc", "sas", "sarl", "srl", "aps", "plc", "corp", "company", "vof", "holding"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchConfidence {
    /// Booked by the pass.
    High,
    /// Noted on the row for a person to decide.
    Review,
}

/// One bank row and the invoice it pays, or may pay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchProposal {
    pub tx_row_1based: usize,
    pub tx_id: String,
    pub invoice_kind: InvoiceKind,
    pub invoice_row_1based: usize,
    pub invoice_no: String,
    pub confidence: MatchConfidence,
    pub score: i32,
    pub vat_category: VatCategory,
    pub net_cents: i64,
    pub vat_cents: i64,
    pub country: String,
    pub vat_id: String,
    /// What confirms the match, and for a review what argues against booking it.
    pub reason: String,
}

/// The open bank rows after a pass, by what became of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AutoMatchReport {
    pub auto_matched: usize,
    pub flagged_review: usize,
    pub flagged_missing: usize,
    /// Rows that look like a transfer, a tax payment, private money or bank costs.
    pub transfer_candidates: usize,
    pub batch_payout_hints: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HintKind {
    NonVat,
    BatchPayout,
    Missing,
}

struct Hint {
    row_1based: usize,
    kind: HintKind,
    note: String,
}

struct Planned {
    proposal: MatchProposal,
    /// The invoice number stands in the payment's description.
    numbered: bool,
}

struct Plan {
    proposals: Vec<Planned>,
    hints: Vec<Hint>,
}

/// The words of a name that tell it apart from other names.
fn party_tokens(text: &str) -> BTreeSet<String> {
    fold_words(text).split(' ').filter(|word| word.chars().count() >= 3 && !LEGAL_FORMS.contains(word)).map(str::to_owned).collect()
}

/// The letters and digits of `text` in upper case, to find an invoice
/// number however it is punctuated. With `strip_zeros` every number loses
/// its leading zeros, so `R0012345` is found as `R12345`.
fn reference_key(text: &str, strip_zeros: bool) -> String {
    let mut out = String::new();
    let (mut in_number, mut zeros) = (false, 0);
    for c in text.chars() {
        if c.is_ascii_digit() {
            if strip_zeros && !in_number && c == '0' {
                zeros += 1;
                continue;
            }
            (in_number, zeros) = (true, 0);
            out.push(c);
            continue;
        }
        if zeros > 0 {
            // A number of zeros only.
            out.push('0');
            zeros = 0;
        }
        in_number = false;
        if c.is_alphanumeric() {
            out.extend(c.to_uppercase());
        }
    }
    if zeros > 0 {
        out.push('0');
    }
    out
}

/// An invoice number worth searching for: not so short that it turns up by chance.
fn searchable(key: String) -> Option<String> {
    let digits = key.bytes().filter(u8::is_ascii_digit).count();
    let enough = if digits == key.len() { digits >= 5 } else { key.len() >= 4 && digits > 0 };
    enough.then_some(key)
}

/// Whether `hay` holds `needle` as a number of its own: not as the middle of a longer one.
fn mentions(hay: &str, needle: &str) -> bool {
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    hay.match_indices(needle).any(|(at, _)| {
        let (before, after) = (hay[..at].chars().next_back(), hay[at + needle.len()..].chars().next());
        !(digit(needle.chars().next()) && digit(before)) && !(digit(needle.chars().next_back()) && digit(after))
    })
}

struct Tx<'a> {
    row: &'a BankRow,
    day: Option<i32>,
    /// The amount without its sign.
    abs: i64,
    plain: String,
    stripped: String,
    name: BTreeSet<String>,
    words: BTreeSet<String>,
    /// Name and description folded, with a space at either end.
    folded: String,
}

impl<'a> Tx<'a> {
    fn new(row: &'a BankRow) -> Self {
        let text = format!("{} {}", row.description, row.counterparty);
        Self {
            row,
            day: makepad_civil_time::parse_iso(&row.date),
            abs: row.amount_cents.abs(),
            plain: reference_key(&text, false),
            stripped: reference_key(&text, true),
            name: party_tokens(&row.counterparty),
            words: party_tokens(&text),
            folded: format!(" {} ", fold_words(&text)),
        }
    }
}

struct Inv<'a> {
    row: &'a InvoiceRow,
    day: Option<i32>,
    plain: Option<String>,
    stripped: Option<String>,
    party: BTreeSet<String>,
}

impl<'a> Inv<'a> {
    fn new(row: &'a InvoiceRow) -> Self {
        Self { row, day: makepad_civil_time::parse_iso(&row.date), plain: searchable(reference_key(&row.invoice_no, false)), stripped: searchable(reference_key(&row.invoice_no, true)), party: party_tokens(&row.party) }
    }

    /// How a note names the invoice.
    fn label(&self) -> &str {
        if self.row.invoice_no.is_empty() {
            &self.row.party
        } else {
            &self.row.invoice_no
        }
    }
}

struct Candidate {
    tx: usize,
    inv: usize,
    score: i32,
    /// Days from the invoice's date to the payment's.
    delta: i32,
    exact: bool,
    numbered: bool,
    /// How the amount paid differs from the invoice's, when it does.
    differs: Option<String>,
}

/// How far the payment's name, or else its description, is the invoice's party: 0 to 1.
fn similarity(tx: &Tx, inv: &Inv) -> f32 {
    if inv.party.is_empty() {
        return 0.0;
    }
    let by_name = if tx.name.is_empty() { 0.0 } else { tx.name.intersection(&inv.party).count() as f32 / tx.name.len().min(inv.party.len()) as f32 };
    // A provider's payout names the customer in its description at best.
    let in_text = inv.party.intersection(&tx.words).count() as f32 / inv.party.len() as f32 * 0.8;
    by_name.max(in_text)
}

/// The pair as a candidate, when the payment can be for the invoice at all.
fn candidate(t: usize, tx: &Tx, i: usize, inv: &Inv) -> Option<Candidate> {
    let delta = tx.day? - inv.day?;
    let date_points = match delta {
        0..=35 => 20,
        -7..=-1 | 36..=45 => 12,
        -14..=-8 | 46..=90 => 5,
        _ => return None,
    };
    let total = inv.row.total_cents;
    let same_currency = tx.row.currency.eq_ignore_ascii_case(&inv.row.currency);
    let exact = same_currency && tx.abs == total;
    let numbered = inv.plain.as_deref().is_some_and(|number| mentions(&tx.plain, number)) || inv.stripped.as_deref().is_some_and(|number| mentions(&tx.stripped, number));
    let similarity = similarity(tx, inv);
    let diff = (total - tx.abs).abs();
    // A provider's fee or an exchange rate: a little off, and something says it is this invoice.
    // Any difference up to 5% counts, a cent of rounding included.
    let fee = !exact && (numbered || similarity >= 0.65) && (!same_currency || (diff > 0 && diff as i128 * 100 <= total as i128 * 5));
    let score = if exact { 50 } else { 0 } + date_points + if numbered { 35 } else { 0 } + (similarity * 25.0).round() as i32;
    if !(exact || numbered || fee) || !(fee || score >= 45) {
        return None;
    }
    let differs = (!exact).then(|| {
        if same_currency {
            format!("the amount differs by {} ({:.1}%): a fee, an exchange rate or a part payment?", format_cents_decimal(diff), diff as f64 * 100.0 / total as f64)
        } else {
            format!("paid in {}, invoiced in {}", tx.row.currency, inv.row.currency)
        }
    });
    Some(Candidate { tx: t, inv: i, score, delta, exact, numbered, differs })
}

/// The two best scores per bank row or per invoice, of candidates sorted best first.
fn top_two(candidates: &[Candidate], len: usize, key: impl Fn(&Candidate) -> usize) -> Vec<[i32; 2]> {
    let mut top = vec![[i32::MIN; 2]; len];
    for candidate in candidates {
        let slot = &mut top[key(candidate)];
        if slot[0] == i32::MIN {
            slot[0] = candidate.score;
        } else if slot[1] == i32::MIN {
            slot[1] = candidate.score;
        }
    }
    top
}

/// Whether another candidate of the same row or invoice scores within 10 points of `score`.
fn has_rival(top: [i32; 2], score: i32) -> bool {
    let rival = if score == top[0] { top[1] } else { top[0] };
    rival != i32::MIN && rival + 10 >= score
}

/// The one set of 2 to 5 invoices that adds up to a payout: to the cent,
/// or else less a fee of at most 3%. Returns their indices and the fee.
/// More than one such set is no answer.
fn payout_subset(amount: i64, totals: &[i64]) -> Option<(Vec<usize>, i64)> {
    let (mut exact, mut with_fee) = (Vec::new(), Vec::new());
    for mask in 0u32..1 << totals.len() {
        if !(2..=5).contains(&mask.count_ones()) {
            continue;
        }
        let sum: i64 = totals.iter().enumerate().filter(|(i, _)| mask >> i & 1 == 1).map(|(_, total)| total).sum();
        if sum == amount {
            exact.push(mask);
        } else if sum > amount && (sum - amount) * 100 <= sum * 3 {
            with_fee.push((mask, sum - amount));
        }
    }
    let (mask, fee) = match (exact.as_slice(), with_fee.as_slice()) {
        ([mask], _) => (*mask, 0),
        ([], [(mask, fee)]) => (*mask, *fee),
        _ => return None,
    };
    Some(((0..totals.len()).filter(|i| mask >> i & 1 == 1).collect(), fee))
}

fn transfer_note(reason: &str) -> String {
    format!("Looks like a transfer, a tax payment or private money ({reason}): suggest {}", MatchStatus::NonVatTransfer.as_str())
}

/// A payment between the person's own accounts: no sale and no purchase,
/// whatever an invoice says. Decided before any invoice is looked at.
fn own_account_note(tx: &Tx, accounts: &[String]) -> Option<String> {
    let iban: String = tx.row.iban.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_uppercase();
    (!iban.is_empty() && accounts.contains(&iban)).then(|| transfer_note("your own account"))
}

/// What a payment that no invoice was found for looks like, by its words.
/// Asked only then: an accountant's bill names the tax it is about, and a
/// bank's invoice says "bankkosten".
fn keyword_note(tx: &Tx) -> Option<String> {
    if let Some(word) = TRANSFER_WORDS.iter().find(|word| tx.folded.contains(*word)) {
        return Some(transfer_note(word));
    }
    if tx.folded.contains(" prive ") {
        return Some(transfer_note("prive"));
    }
    // Bank costs are a business expense without VAT, never private.
    BANK_COST_WORDS.iter().any(|word| tx.folded.contains(word)).then(|| format!("Looks like bank costs: suggest {}", VatCategory::Exempt.as_str()))
}

/// Whether the pass may decide about a bank row.
fn is_open(row: &BankRow) -> bool {
    row.amount_cents != 0
        && match MatchStatus::from_str(&row.status) {
            Some(MatchStatus::MissingInvoice) => true,
            Some(MatchStatus::NeedsReview) => row.notes.is_empty() || row.notes.starts_with(AUTO),
            Some(_) => false,
            None => row.status.is_empty(),
        }
}

fn plan(wb: &Workbook, quarter_filter: Option<&str>) -> Plan {
    let rows = bank_rows(wb);
    let invoices: Vec<InvoiceRow> = [InvoiceKind::Sales, InvoiceKind::Expenses].into_iter().flat_map(|kind| invoice_rows(wb, kind)).collect();
    let tx_ids: HashMap<usize, String> = link_records(wb).into_iter().filter(|(_, link)| link.sheet_name == SHEET_BANK).map(|(_, link)| (link.row_1based, link.tx_id)).collect();
    let accounts = own_ibans(wb);
    let in_period = |row: &BankRow| quarter_filter.is_none_or(|wanted| wanted.trim().eq_ignore_ascii_case(&row.quarter));
    let txs: Vec<Tx> = rows.iter().filter(|row| is_open(row) && in_period(row)).map(Tx::new).collect();
    let invs: Vec<Inv> = invoices.iter().filter(|row| row.total_cents > 0 && (row.paid_status.is_empty() || row.paid_status == PAID_UNPAID)).map(Inv::new).collect();

    let mut hints = Vec::new();
    let mut settled = vec![false; txs.len()];
    for (t, tx) in txs.iter().enumerate() {
        if let Some(note) = own_account_note(tx, &accounts) {
            hints.push(Hint { row_1based: tx.row.row_1based, kind: HintKind::NonVat, note });
            settled[t] = true;
        }
    }

    // Money in pays a sales invoice, money out an expense.
    let kind_of = |tx: &Tx| if tx.row.amount_cents > 0 { InvoiceKind::Sales } else { InvoiceKind::Expenses };
    let mut candidates = Vec::new();
    for (t, tx) in txs.iter().enumerate().filter(|(t, _)| !settled[*t]) {
        let kind = kind_of(tx);
        candidates.extend(invs.iter().enumerate().filter(|(_, inv)| inv.row.kind == kind).filter_map(|(i, inv)| candidate(t, tx, i, inv)));
    }
    candidates.sort_by(|a, b| b.score.cmp(&a.score).then(a.delta.abs().cmp(&b.delta.abs())).then(a.tx.cmp(&b.tx)).then(a.inv.cmp(&b.inv)));
    let (by_tx, by_inv) = (top_two(&candidates, txs.len(), |c| c.tx), top_two(&candidates, invs.len(), |c| c.inv));

    let mut used = vec![false; invs.len()];
    let mut proposals = Vec::new();
    for found in &candidates {
        if settled[found.tx] || used[found.inv] {
            continue;
        }
        (settled[found.tx], used[found.inv]) = (true, true);
        let (tx, inv) = (&txs[found.tx], &invs[found.inv]);
        let (category, warning) = infer_vat_category_from_invoice(inv.row.kind, &inv.row.category, &inv.row.country, inv.row.net_cents, inv.row.vat_cents);
        let mut doubts: Vec<String> = found.differs.clone().into_iter().collect();
        match found.delta {
            -7..=45 => {}
            delta if delta < 0 => doubts.push(format!("paid {} days before the invoice's date", -delta)),
            delta => doubts.push(format!("paid {delta} days after the invoice's date")),
        }
        if found.exact && found.score < 85 {
            doubts.push("neither the invoice number nor the name confirms it".to_owned());
        }
        if has_rival(by_tx[found.tx], found.score) || has_rival(by_inv[found.inv], found.score) {
            doubts.push("other invoices or payments fit as well".to_owned());
        }
        doubts.extend(warning);
        if category == VatCategory::EuSalesIcp3b && !is_valid_eu_vat_id_format(&inv.row.vat_id) {
            doubts.push("an intra-EU sale (3b) needs the customer's valid EU VAT ID".to_owned());
        }
        let reason = if doubts.is_empty() {
            let by = if found.numbered { "the invoice number is in the description" } else { "the name matches" };
            format!("Matched {}: the exact amount, and {by}", inv.label())
        } else {
            format!("Possible match {} ({}, {}, {}): {}", inv.label(), inv.row.party, inv.row.date, format_cents_decimal(inv.row.total_cents), doubts.join("; "))
        };
        let proposal = MatchProposal {
            tx_row_1based: tx.row.row_1based,
            tx_id: tx_ids.get(&tx.row.row_1based).cloned().unwrap_or_default(),
            invoice_kind: inv.row.kind,
            invoice_row_1based: inv.row.row_1based,
            invoice_no: inv.row.invoice_no.clone(),
            confidence: if doubts.is_empty() { MatchConfidence::High } else { MatchConfidence::Review },
            score: found.score,
            vat_category: category,
            net_cents: inv.row.net_cents,
            // Reverse charge: the bank sheet assesses the 21% itself.
            vat_cents: if category.is_reverse_charge() { 0 } else { inv.row.vat_cents },
            country: inv.row.country.clone(),
            vat_id: inv.row.vat_id.clone(),
            reason,
        };
        proposals.push(Planned { proposal, numbered: found.numbered });
    }

    for (_, tx) in txs.iter().enumerate().filter(|(t, _)| !settled[*t]) {
        if let Some(note) = keyword_note(tx) {
            hints.push(Hint { row_1based: tx.row.row_1based, kind: HintKind::NonVat, note });
            continue;
        }
        let payout = tx.row.amount_cents > 0 && PAYMENT_PROVIDERS.iter().any(|provider| tx.words.contains(*provider));
        let batch = payout.then(|| {
            // The unpaid sales invoices of the three weeks before the payout, nearest first.
            let mut pool: Vec<(i32, usize)> = invs
                .iter()
                .enumerate()
                .filter(|(i, inv)| !used[*i] && inv.row.kind == InvoiceKind::Sales && inv.row.currency.eq_ignore_ascii_case(&tx.row.currency))
                .filter_map(|(i, inv)| Some((tx.day? - inv.day?, i)))
                .filter(|(delta, _)| (-2..=21).contains(delta))
                .collect();
            pool.sort_by_key(|(delta, i)| (delta.abs(), *i));
            pool.truncate(12);
            pool.sort_by_key(|(_, i)| *i);
            let totals: Vec<i64> = pool.iter().map(|(_, i)| invs[*i].row.total_cents).collect();
            let (picked, fee) = payout_subset(tx.abs, &totals)?;
            let labels: Vec<&str> = picked.iter().map(|at| invs[pool[*at].1].label()).collect();
            for at in picked {
                used[pool[at].1] = true;
            }
            Some(format!("Batch payout candidate: {}{}", labels.join(" + "), if fee > 0 { format!(" (+fee {}?)", format_cents_decimal(fee)) } else { String::new() }))
        });
        hints.push(match batch.flatten() {
            Some(note) => Hint { row_1based: tx.row.row_1based, kind: HintKind::BatchPayout, note },
            None => Hint { row_1based: tx.row.row_1based, kind: HintKind::Missing, note: String::new() },
        });
    }
    proposals.sort_by_key(|planned| planned.proposal.tx_row_1based);
    hints.sort_by_key(|hint| hint.row_1based);
    Plan { proposals, hints }
}

/// What a pass would do, without doing it: the matches it finds, sure or
/// for review, and for every other open row its 1-based number and what
/// the row looks like instead.
pub fn compute_deterministic_matches(wb: &Workbook, quarter_filter: Option<&str>) -> (Vec<MatchProposal>, Vec<(usize, String)>) {
    let plan = plan(wb, quarter_filter);
    let notes = plan.hints.into_iter().map(|hint| (hint.row_1based, if hint.kind == HintKind::Missing { "No invoice found".to_owned() } else { hint.note })).collect();
    (plan.proposals.into_iter().map(|planned| planned.proposal).collect(), notes)
}

/// Book the sure matches and flag the rest, in the bank rows of one
/// quarter (`"2023 Q2"`) or all of them, as one undoable step.
///
/// A sure match gets the invoice's number, VAT category, amounts, country,
/// VAT ID and its email and attachment links, and the invoice becomes
/// `Auto-Matched` with the payment's id. A running pass again changes nothing.
pub fn apply_deterministic_match_pass(wb: &mut Workbook, quarter_filter: Option<&str>) -> AutoMatchReport {
    let mut report = AutoMatchReport::default();
    let Some(bank) = wb.sheet_index(SHEET_BANK) else {
        return report;
    };
    let plan = plan(wb, quarter_filter);
    let money = money_format(&workbook_currency(wb));
    let records = link_records(wb);
    let mut link_row = next_link_row(wb);
    let current: HashMap<usize, BankRow> = bank_rows(wb).into_iter().map(|row| (row.row_1based, row)).collect();
    // A row's status and the pass's own note, where they change; a person's note stays.
    let flag = |edits: &mut Vec<CellEdit>, row_1based: usize, status: MatchStatus, note: &str| {
        let Some(row) = current.get(&row_1based) else {
            return;
        };
        if row.status != status.as_str() {
            edits.push(CellEdit::text(bank, (row_1based - 1, bank_col::STATUS), status.as_str()));
        }
        let note = if note.is_empty() { String::new() } else { format!("{AUTO} {note}") };
        if (row.notes.is_empty() || row.notes.starts_with(AUTO)) && row.notes != note {
            edits.push(CellEdit::text(bank, (row_1based - 1, bank_col::NOTES), &note));
        }
    };
    let mut edits = Vec::new();
    for Planned { proposal, numbered } in &plan.proposals {
        let row = proposal.tx_row_1based - 1;
        if proposal.confidence == MatchConfidence::Review {
            report.flagged_review += 1;
            flag(&mut edits, proposal.tx_row_1based, MatchStatus::NeedsReview, &proposal.reason);
            continue;
        }
        report.auto_matched += 1;
        let own_note = current.get(&proposal.tx_row_1based).is_some_and(|row| !row.notes.is_empty() && !row.notes.starts_with(AUTO));
        let booked = BankClassification {
            status: MatchStatus::AutoMatched,
            invoice_no: proposal.invoice_no.clone(),
            category: Some(proposal.vat_category),
            net_cents: proposal.net_cents,
            vat_cents: proposal.vat_cents,
            country: proposal.country.clone(),
            vat_id: proposal.vat_id.clone(),
            note: if own_note { String::new() } else { format!("{AUTO} {}", proposal.reason) },
        };
        edits.extend(classification_edits(bank, row, &booked, money));
        let sheet_name = proposal.invoice_kind.sheet_name();
        let Some(invoices) = wb.sheet_index(sheet_name) else {
            continue;
        };
        let invoice_row = proposal.invoice_row_1based - 1;
        for (from, to) in [(invoice_col::EMAIL, bank_col::EMAIL), (invoice_col::ATTACHMENT, bank_col::ATTACHMENT)] {
            let source = &wb.sheets[invoices];
            if let Some(link) = source.hyperlink((invoice_row, from)) {
                edits.push(CellEdit::linked(bank, (row, to), &source.display((invoice_row, from)), Some(link.clone())));
            }
        }
        edits.push(CellEdit::text(invoices, (invoice_row, invoice_col::PAID_STATUS), PAID_AUTO_MATCHED));
        edits.push(CellEdit::text(invoices, (invoice_row, invoice_col::BANK_TX_ID), &proposal.tx_id));
        // The bank row's record now also says which email its invoice came in.
        // A row typed in by hand has none yet: it gets one when the invoice has something to link.
        let record = |sheet: &str, row_1based: usize| records.iter().rfind(|(_, link)| link.sheet_name == sheet && link.row_1based == row_1based);
        let of_invoice = record(sheet_name, proposal.invoice_row_1based).map(|(_, link)| link.clone()).unwrap_or_default();
        let payment = record(SHEET_BANK, proposal.tx_row_1based);
        let linked = !of_invoice.msg_key.is_empty() || !of_invoice.local_pdf_path.is_empty();
        if let (Some(links), true) = (wb.sheet_index(SHEET_LINKS), payment.is_some() || linked) {
            let of_payment = payment.map_or_else(|| BookkeepingLink { sheet_name: SHEET_BANK.to_owned(), row_1based: proposal.tx_row_1based, ..Default::default() }, |(_, link)| link.clone());
            let at = payment.map_or_else(
                || {
                    link_row += 1;
                    link_row - 1
                },
                |(at, _)| *at,
            );
            let merged = BookkeepingLink {
                msg_key: of_invoice.msg_key,
                thread_id: of_invoice.thread_id,
                attachment_id: of_invoice.attachment_id,
                attachment_name: of_invoice.attachment_name,
                local_pdf_path: of_invoice.local_pdf_path,
                email_subject: of_invoice.email_subject,
                provenance: format!("auto_match:{}", if *numbered { "exact_inv_no" } else { "exact_party" }),
                ..of_payment
            };
            edits.extend(link_edits(links, at, &merged));
        }
    }
    for hint in &plan.hints {
        let status = match hint.kind {
            HintKind::NonVat => {
                report.transfer_candidates += 1;
                MatchStatus::NeedsReview
            }
            HintKind::BatchPayout => {
                report.batch_payout_hints += 1;
                MatchStatus::NeedsReview
            }
            HintKind::Missing => {
                report.flagged_missing += 1;
                MatchStatus::MissingInvoice
            }
        };
        flag(&mut edits, hint.row_1based, status, &hint.note);
    }
    apply_edits(wb, edits);
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bookkeeping::bank_import::BankTransaction;
    use crate::bookkeeping::workbook::{
        cents_of, classify_bank_row, import_virtual_mailbox_workbook, new_bookkeeping_workbook, resolve_row_link, text_of,
        tests::{import, tx},
        SHEET_EXPENSES, SHEET_SALES, SHEET_VAT,
    };
    use makepad_app_sheets::sheet::{CellFormat, CellHyperlink, Sheet};

    /// Add invoices the way they arrive: as a virtual mailbox's
    /// spreadsheet, each row with the email it came in.
    /// (date, party, country, VAT ID, invoice #, VAT treatment, subtotal, VAT, total)
    fn invoices(wb: &mut Workbook, kind: InvoiceKind, rows: &[[&str; 9]]) {
        let mut sheet = Sheet::new("Invoices");
        let mut links = Sheet::new(SHEET_LINKS);
        for (col, header) in ["Date", "Vendor", "Country", "VAT ID", "Invoice #", "VAT Treatment", "Subtotal", "VAT / Tax", "Total", "Currency", "Email"].iter().enumerate() {
            sheet.set_cell_raw((0, col), header, CellFormat::default(), None);
        }
        for (i, row) in rows.iter().enumerate() {
            for (col, cell) in row.iter().enumerate() {
                sheet.set_cell_raw((i + 1, col), cell, CellFormat::default(), None);
            }
            sheet.set_cell_raw((i + 1, 9), "EUR", CellFormat::default(), None);
            let record = [format!("{}", i + 2), format!("msg-{}", row[4]), "thread".to_owned(), format!("att-{}", row[4]), "invoice.pdf".to_owned(), "/cache/invoice.pdf".to_owned(), "Your invoice".to_owned()];
            for (col, cell) in record.iter().enumerate() {
                links.set_cell_raw((i + 2, col), cell, CellFormat::default(), None);
            }
        }
        let mut source = Workbook::default();
        source.sheets = vec![sheet, links];
        source.recalc_all();
        assert_eq!(import_virtual_mailbox_workbook(wb, &source, "invoices.xlsx", kind).unwrap().added, rows.len());
    }

    #[test]
    fn exact_fuzzy_fee_diff_batch_and_non_vat_classification() {
        let mut wb = new_bookkeeping_workbook(2023, "EUR", "books@example.test");
        invoices(
            &mut wb,
            InvoiceKind::Expenses,
            &[
                ["2023-01-10", "Hetzner Online GmbH", "DE", "DE812871812", "R0012345", "", "100.00", "0.00", "100.00"],
                ["2023-01-12", "KPN B.V.", "NL", "", "KPN-7781", "", "37.19", "7.81", "45.00"],
                ["2023-02-01", "Adobe Systems Software", "IE", "IE6364992H", "ADB-1001", "", "20.00", "0.00", "20.00"],
                ["2023-02-01", "Adobe Systems Software", "IE", "IE6364992H", "ADB-1002", "", "20.00", "0.00", "20.00"],
                ["2023-06-05", "Kantoor Administratie BV", "NL", "", "ADM-2023-06", "", "100.00", "21.00", "121.00"],
                ["2023-06-22", "Groothandel Visser", "NL", "", "GV-88", "", "1652.89", "347.11", "2000.00"],
                ["2023-06-20", "Drukkerij Jansen", "NL", "", "DJ-5521", "", "50.00", "10.50", "60.50"],
            ],
        );
        invoices(
            &mut wb,
            InvoiceKind::Sales,
            &[
                ["2023-03-01", "Acme BV", "NL", "", "INV-2023-010", "", "100.00", "21.00", "121.00"],
                ["2023-04-03", "Client One", "NL", "", "INV-2023-021", "", "50.00", "10.50", "60.50"],
                ["2023-04-04", "Client Two", "NL", "", "INV-2023-022", "", "100.00", "21.00", "121.00"],
                ["2023-04-05", "Client Three", "NL", "", "INV-2023-023", "", "200.00", "42.00", "242.00"],
                ["2023-05-02", "Müller GmbH", "DE", "", "INV-2023-030", "EU Sales ICP (3b)", "500.00", "0.00", "500.00"],
            ],
        );
        let own_account = BankTransaction { counterparty_iban: "NL91ABNA0417164300".to_owned(), ..tx("2023-06-01", -100_000, "Savings", "to savings") };
        let imported = import(
            &mut wb,
            vec![
                tx("2023-01-15", -10_000, "HETZNER ONLINE GMBH", "Invoice R12345 servers"),
                tx("2023-01-20", -4_500, "KPN BV", "Factuur januari"),
                tx("2023-02-10", -2_000, "Adobe Systems", "Creative Cloud"),
                tx("2023-03-05", 11_858, "Stripe Payments UK", "STRIPE payout Acme BV"),
                tx("2023-04-07", 42_350, "Mollie Payments", "Payout week 14"),
                tx("2023-04-25", -150_000, "Belastingdienst", "Omzetbelasting Q1 2023"),
                tx("2023-05-03", -1_234, "Unknown Shop", "card payment 1234"),
                tx("2023-05-10", 50_000, "Mueller GmbH", "INV-2023-030"),
                tx("2023-05-12", -995, "ABN AMRO", "Bankkosten zakelijk pakket"),
                tx("2023-02-11", -2_000, "Adobe Systems", "Creative Cloud, checked by hand"),
                own_account,
                tx("2023-06-12", -12_100, "Kantoor Administratie BV", "ADM-2023-06 aangifte omzetbelasting Q1"),
                tx("2023-06-26", -199_999, "Groothandel Visser", "order juni"),
            ],
        );
        assert_eq!(imported.added, 13);
        // A payment typed in by hand: it has no record on the hidden sheet.
        let bank = wb.sheet_index(SHEET_BANK).unwrap();
        for (col, input) in [(bank_col::DATE, "2023-06-25"), (bank_col::QUARTER, "2023 Q2"), (bank_col::DIRECTION, "OUT"), (bank_col::COUNTERPARTY, "Drukkerij Jansen"), (bank_col::DESCRIPTION, "DJ-5521"), (bank_col::AMOUNT, "-60.50"), (bank_col::CURRENCY, "EUR")] {
            wb.sheets[bank].set_cell_raw((14, col), input, CellFormat::default(), None);
        }
        wb.recalc_all();
        assert!(resolve_row_link(&wb, SHEET_BANK, 15).is_none());
        let by_hand =
            BankClassification { status: MatchStatus::Verified, invoice_no: "ADB-0999".to_owned(), category: Some(VatCategory::Nl21), net_cents: 1_653, vat_cents: 347, country: "NL".to_owned(), vat_id: String::new(), note: "my own note".to_owned() };
        classify_bank_row(&mut wb, 11, &by_hand).unwrap();

        let (found, others) = compute_deterministic_matches(&wb, Some("2023 Q1"));
        assert_eq!(found.iter().map(|p| (p.tx_row_1based, p.invoice_row_1based, p.confidence, p.score)).collect::<Vec<_>>(), [(2, 2, MatchConfidence::High, 130), (3, 3, MatchConfidence::High, 95), (4, 4, MatchConfidence::Review, 95), (5, 2, MatchConfidence::Review, 40)]);
        assert!(others.is_empty() && !wb.sheet_by_name(SHEET_BANK).unwrap().display((1, bank_col::STATUS)).contains("Auto"), "computing books nothing");

        let report = apply_deterministic_match_pass(&mut wb, None);
        assert_eq!(report, AutoMatchReport { auto_matched: 4, flagged_review: 4, flagged_missing: 1, transfer_candidates: 3, batch_payout_hints: 1 });
        let bank = wb.sheet_by_name(SHEET_BANK).unwrap();
        let cell = |row_1based: usize, col: usize| text_of(bank, row_1based - 1, col);
        let status_and_note = |row_1based: usize| (cell(row_1based, bank_col::STATUS), cell(row_1based, bank_col::NOTES));

        // The invoice number, written without its zeros: booked, with the invoice's VAT facts and links.
        assert_eq!(
            [bank_col::STATUS, bank_col::INVOICE_NO, bank_col::VAT_CATEGORY, bank_col::COUNTRY, bank_col::VAT_ID, bank_col::EMAIL, bank_col::ATTACHMENT, bank_col::NOTES].map(|col| cell(2, col)),
            ["Auto-Matched", "R0012345", "EU Reverse Charge (4b)", "DE", "DE812871812", "Open Email", "invoice.pdf", "[auto] Matched R0012345: the exact amount, and the invoice number is in the description"]
        );
        assert_eq!((cents_of(bank, 1, bank_col::NET), bank.input((1, bank_col::VAT))), (Some(10_000), "=ROUND(L2*0.21,2)"));
        assert_eq!(bank.hyperlink((1, bank_col::EMAIL)).map(|link| link.target.as_str()), Some("https://mail.google.com/mail/u/0/#all/msg-R0012345"));
        assert_eq!(bank.hyperlink((1, bank_col::ATTACHMENT)), Some(&CellHyperlink { target: "file:///cache/invoice.pdf".to_owned(), tooltip: None }));
        let record = resolve_row_link(&wb, SHEET_BANK, 2).unwrap();
        assert!(record.tx_id.starts_with("tx-"));
        assert_eq!((record.msg_key.as_str(), record.attachment_id.as_str(), record.source_file.as_str(), record.provenance.as_str()), ("msg-R0012345", "att-R0012345", "bank-2023.xml", "auto_match:exact_inv_no"));
        let expenses = wb.sheet_by_name(SHEET_EXPENSES).unwrap();
        assert_eq!((text_of(expenses, 1, invoice_col::PAID_STATUS), text_of(expenses, 1, invoice_col::BANK_TX_ID)), ("Auto-Matched".to_owned(), record.tx_id.clone()));

        // The same vendor under another spelling: booked on the name and the exact amount.
        assert_eq!([bank_col::STATUS, bank_col::INVOICE_NO, bank_col::VAT_CATEGORY, bank_col::NOTES].map(|col| cell(3, col)), ["Auto-Matched", "KPN-7781", "NL 21%", "[auto] Matched KPN-7781: the exact amount, and the name matches"]);
        assert_eq!((cents_of(bank, 2, bank_col::NET), cents_of(bank, 2, bank_col::VAT)), (Some(3_719), Some(781)));
        assert_eq!(resolve_row_link(&wb, SHEET_BANK, 3).unwrap().provenance, "auto_match:exact_party");

        // Two invoices of one vendor for the same amount: never booked by guess.
        let (status, note) = status_and_note(4);
        assert_eq!(status, "Needs Review");
        assert!(note.starts_with("[auto] Possible match ADB-1001 (Adobe Systems Software, 2023-02-01, 20.00)") && note.ends_with("other invoices or payments fit as well"), "{note}");
        assert_eq!((cell(4, bank_col::VAT_CATEGORY), cell(4, bank_col::INVOICE_NO)), (String::new(), String::new()), "a row for review counts in no rubriek");
        assert_eq!([3, 4].map(|row| text_of(expenses, row, invoice_col::PAID_STATUS)), ["Unpaid", "Unpaid"]);

        // A provider's payout of one invoice, less its 2% fee.
        let (status, note) = status_and_note(5);
        assert_eq!(status, "Needs Review");
        assert!(note.contains("INV-2023-010") && note.contains("the amount differs by 2.42 (2.0%)"), "{note}");
        // A payout of three invoices in one credit.
        assert_eq!(status_and_note(6), ("Needs Review".to_owned(), "[auto] Batch payout candidate: INV-2023-021 + INV-2023-022 + INV-2023-023".to_owned()));
        // Tax, the owner's own account and bank costs are no purchases; bank costs are never private.
        for (row, suggests) in [(7, "(belastingdienst): suggest Non-VAT / Transfer"), (12, "(your own account): suggest Non-VAT / Transfer"), (10, "Looks like bank costs: suggest Exempt (0%)")] {
            let (status, note) = status_and_note(row);
            assert!(status == "Needs Review" && note.starts_with("[auto] ") && note.ends_with(suggests), "row {row}: {status}, {note}");
        }
        assert_eq!(status_and_note(8), ("Missing Invoice".to_owned(), String::new()));
        // The exact amount and the invoice number, yet a 3b sale without a VAT ID is not booked.
        let (status, note) = status_and_note(9);
        assert!(status == "Needs Review" && note.contains("INV-2023-030") && note.ends_with("an intra-EU sale (3b) needs the customer's valid EU VAT ID"), "{status}, {note}");
        assert_eq!(text_of(wb.sheet_by_name(SHEET_SALES).unwrap(), 5, invoice_col::PAID_STATUS), "Unpaid");
        // What a person verified stays as it is.
        assert_eq!([bank_col::STATUS, bank_col::INVOICE_NO, bank_col::NOTES].map(|col| cell(11, col)), ["Verified", "ADB-0999", "my own note"]);
        // An accountant's bill that names the tax it is about is matched to its invoice: the words decide only where no invoice fits.
        assert_eq!([bank_col::STATUS, bank_col::INVOICE_NO, bank_col::VAT_CATEGORY].map(|col| cell(13, col)), ["Auto-Matched", "ADM-2023-06", "NL 21%"]);
        // A cent of rounding on a large invoice is a match for review, not a missing invoice.
        let (status, note) = status_and_note(14);
        assert!(status == "Needs Review" && note.contains("GV-88") && note.contains("the amount differs by 0.01"), "{status}, {note}");
        // The row typed in by hand is matched too, and gets its record with the invoice's email.
        assert_eq!([bank_col::STATUS, bank_col::INVOICE_NO, bank_col::EMAIL].map(|col| cell(15, col)), ["Auto-Matched", "DJ-5521", "Open Email"]);
        let typed = resolve_row_link(&wb, SHEET_BANK, 15).expect("a hand-typed row gets a record when it is matched");
        assert_eq!((typed.tx_id.as_str(), typed.msg_key.as_str(), typed.local_pdf_path.as_str(), typed.provenance.as_str()), ("", "msg-DJ-5521", "/cache/invoice.pdf", "auto_match:exact_inv_no"));

        // The summary follows: 4b self-assessed in 5a and deducted in 5b, the 21% purchase and the verified one deducted.
        let vat = wb.sheet_by_name(SHEET_VAT).unwrap();
        assert_eq!([(9, 3), (11, 3), (12, 3), (13, 3)].map(|(row, col)| cents_of(vat, row, col)), [Some(2_100), Some(2_100), Some(2_100 + 781 + 347), Some(-781 - 347)], "Q1: 4b VAT, 5a, 5b, 5e/5g");

        // A second pass finds nothing new and changes nothing: one undo takes the first one back whole.
        assert_eq!(apply_deterministic_match_pass(&mut wb, None), AutoMatchReport { auto_matched: 0, ..report });
        assert!(wb.undo());
        assert!(resolve_row_link(&wb, SHEET_BANK, 15).is_none(), "the hand-typed row's record goes with the pass");
        let bank = wb.sheet_by_name(SHEET_BANK).unwrap();
        for row in [1, 2, 3, 4, 5, 6, 7, 8, 9, 11] {
            assert_eq!((2..bank_col::NOTES + 1).filter(|col| *col >= bank_col::STATUS).map(|col| bank.input((row, col)).to_owned()).collect::<String>(), "", "bank row {} is as it was imported", row + 1);
        }
        assert_eq!([bank_col::STATUS, bank_col::NOTES].map(|col| text_of(bank, 10, col)), ["Verified", "my own note"]);
        let record = resolve_row_link(&wb, SHEET_BANK, 2).unwrap();
        assert_eq!((record.msg_key.as_str(), record.provenance.as_str()), ("", "camt053:bank-2023.xml"));
        let expenses = wb.sheet_by_name(SHEET_EXPENSES).unwrap();
        assert_eq!((text_of(expenses, 1, invoice_col::PAID_STATUS), text_of(expenses, 1, invoice_col::BANK_TX_ID)), ("Unpaid".to_owned(), String::new()));
        assert_eq!(cents_of(wb.sheet_by_name(SHEET_VAT).unwrap(), 11, 3), Some(0), "5a is empty again");
    }

    #[test]
    fn invoice_numbers_and_payouts_are_found_only_when_unambiguous() {
        let key = |text: &str| (reference_key(text, false), reference_key(text, true));
        assert_eq!(key("Inv. 2023-010 / r0012345"), ("INV2023010R0012345".to_owned(), "INV202310R12345".to_owned()));
        assert_eq!(key("000-10"), ("00010".to_owned(), "010".to_owned()));
        assert_eq!([searchable("2023".into()), searchable("12345".into()), searchable("A12".into()), searchable("INVX".into()), searchable("A123".into())], [None, Some("12345".to_owned()), None, None, Some("A123".to_owned())]);
        assert!(mentions("PAYMENTINV123THANKS", "INV123") && !mentions("PAYMENTINV1234", "INV123"), "INV-123 is not INV-1234");
        assert!(mentions("REF12345", "12345") && !mentions("REF912345", "12345") && !mentions("REF123456", "12345"));

        assert_eq!(payout_subset(42_350, &[6_050, 12_100, 24_200, 9_900]), Some((vec![0, 1, 2], 0)), "to the cent");
        assert_eq!(payout_subset(9_700, &[5_000, 5_000, 7_000]), Some((vec![0, 1], 300)), "less a 3% fee");
        assert_eq!(payout_subset(9_600, &[5_000, 5_000, 7_000]), None, "4% is no fee");
        assert_eq!(payout_subset(10_000, &[5_000, 5_000, 5_000]), None, "three ways to add up to it");
        assert_eq!(payout_subset(5_000, &[5_000, 7_000]), None, "one invoice is no batch");
    }
}
