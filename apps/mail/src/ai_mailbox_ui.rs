//! The AI virtual mailboxes as the mailbox window shows them: what is known
//! of each, the form that makes or changes one, the words of the banner
//! over its spreadsheet and of its skip rules, and which mail a spreadsheet
//! cell stands for. Plain state and text: the widgets are `MailboxView`'s.
//! A sample mailbox for looking at all of it offline is at the end.
use crate::{
    ai_scanner::{
        date_range::{DateRangePreset, ScanDateRange},
        engine::{ScanMailSource, ThreeStageScanner},
        fleet_pool::{HubFleetBackend, DEFAULT_PARALLEL_GPUS},
        rules::{FastRule, RuleField, RuleOrigin, RuleSample, RuleScope, RuleState},
        store::{AiScannerStore, ItemCommit},
        templates::{QueryTemplateId, MAX_USER_SYSTEM_PROMPT_BYTES},
        tools::attachment_tool_id,
        worker::{AiScanWorker, WakeUi},
        workbook_bridge::{unique_xlsx_path, MailRowLink, MailboxBook, RowSource, ATTACHMENT_COLUMN, EMAIL_COLUMN, LINKS_SHEET},
        AiScanRequest, ItemDisposition, MailboxSpec, ScanEnvelope, ScanProgress, ScanRunStatus, ScanScope, SmartMailboxConfig, SmartMailboxSummary,
    },
    attachment_cache::{is_pdf_attachment, AttachmentCache},
    gmail::{parse::MessageListPage, GmailError},
    source::AttachmentRef,
};
use makepad_app_sheets::sheet::{Pos, Workbook};
use makepad_civil_time::{self as ct, Day};
use std::{
    collections::VecDeque,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};

/// The sidebar key of a virtual mailbox is this and its id.
pub const SMART_KEY_PREFIX: &str = "__ai__:";
/// The sidebar key of the row that opens the form for a new one.
pub const SMART_NEW_KEY: &str = "__ai_new__";
pub const SMART_HEADING: &str = "AI Virtual Mailboxes (.xlsx)";
/// A person's edits are saved this long after the last one.
pub const SAVE_DEBOUNCE_MS: u64 = 700;

pub fn key_of(mailbox_id: &str) -> String {
    format!("{SMART_KEY_PREFIX}{mailbox_id}")
}

/// The email the reader shows for a spreadsheet row.
pub struct Inspected {
    /// The row's record in the links sheet.
    pub link: MailRowLink,
    /// Its attachments, once the message has been read.
    pub attachments: Vec<AttachmentRef>,
    pub loaded: bool,
    /// The attachment (its id and its name in the links sheet) to show
    /// inline once the message is read and the file is on disk.
    pub want_pdf: Option<(String, String)>,
}

/// What the window knows of the account's virtual mailboxes.
pub struct SmartUi {
    pub worker: Option<AiScanWorker>,
    /// Raised by the last retired scanner when it has let go of its files.
    pub retired: Option<Arc<AtomicBool>>,
    /// Requests the scanner's queue had no room for yet.
    outbox: VecDeque<AiScanRequest>,
    pub mailboxes: Vec<SmartMailboxSummary>,
    /// The mailbox whose spreadsheet shows.
    pub selected: Option<String>,
    pub links: Vec<MailRowLink>,
    /// The spreadsheet of `selected` is in the sheet widget.
    pub loaded: bool,
    /// When the person's edits are sent to be saved.
    pub save_at: Option<Instant>,
    /// What the sheet widget was last told about editing.
    pub read_only: Option<bool>,
    pub rules: Vec<FastRule>,
    pub rules_open: bool,
    pub rule_field: RuleField,
    pub rule_error: String,
    pub form: Option<SmartForm>,
    /// Select the mailbox the form made as soon as the scanner lists it.
    pub select_new: bool,
    /// Delete was pressed once.
    pub delete_armed: bool,
    pub inspected: Option<Inspected>,
    pub notice: String,
    /// Where the scanner keeps the account's attachments: the only folder a row's PDF is read from.
    pub cache_dir: PathBuf,
    pub mailboxes_dir: PathBuf,
}

impl Default for SmartUi {
    fn default() -> Self {
        Self {
            worker: None,
            retired: None,
            outbox: VecDeque::new(),
            mailboxes: Vec::new(),
            selected: None,
            links: Vec::new(),
            loaded: false,
            save_at: None,
            read_only: None,
            rules: Vec::new(),
            rules_open: false,
            rule_field: RuleField::From,
            rule_error: String::new(),
            form: None,
            select_new: false,
            delete_armed: false,
            inspected: None,
            notice: String::new(),
            cache_dir: PathBuf::new(),
            mailboxes_dir: PathBuf::new(),
        }
    }
}

impl SmartUi {
    /// An account's virtual mailboxes, on its scanner.
    pub fn open(worker: AiScanWorker, cache_dir: PathBuf, mailboxes_dir: PathBuf) -> Self {
        Self { worker: Some(worker), cache_dir, mailboxes_dir, ..Default::default() }
    }

    /// No account's: only the flag of a scanner that may still be ending.
    pub fn closed(retired: Option<Arc<AtomicBool>>) -> Self {
        Self { retired, ..Default::default() }
    }

    /// Queue a request. It goes at once when the scanner has room, else
    /// with a later `pump`; without a scanner it is dropped.
    pub fn send(&mut self, request: AiScanRequest) {
        self.outbox.push_back(request);
        self.pump();
    }

    /// Hand the scanner what is waiting, in order, as far as it has room.
    pub fn pump(&mut self) {
        let Some(worker) = &self.worker else {
            self.outbox.clear();
            return;
        };
        while let Some(request) = self.outbox.pop_front() {
            if let Err(request) = worker.send(request) {
                self.outbox.push_front(request);
                break;
            }
        }
    }

    /// Hand the scanner over, with what the view had for it sent.
    pub fn take_worker(&mut self) -> Option<AiScanWorker> {
        self.pump();
        self.outbox.clear();
        self.worker.take()
    }

    /// End the scanner once it has handled what was sent to it.
    pub fn retire(&mut self) {
        if let Some(worker) = self.take_worker() {
            self.retired = Some(worker.retire());
        }
    }

    /// What waits for room in the scanner's queue.
    pub fn waiting(&self) -> usize {
        self.outbox.len()
    }

    /// No retired scanner still holds the store or a spreadsheet.
    pub fn gone(&self) -> bool {
        self.retired.as_ref().is_none_or(|finished| finished.load(Ordering::Acquire))
    }

    pub fn summary(&self) -> Option<&SmartMailboxSummary> {
        let id = self.selected.as_deref()?;
        self.mailboxes.iter().find(|mailbox| mailbox.config.id == id)
    }

    /// The scanner writes the shown spreadsheet: the person may not.
    pub fn scanning(&self) -> bool {
        self.summary().is_some_and(|mailbox| matches!(mailbox.status, ScanRunStatus::Running | ScanRunStatus::WaitingQuota))
    }

    /// Forget what was shown of the selected mailbox.
    pub fn deselect(&mut self) {
        (self.selected, self.loaded, self.save_at, self.read_only) = (None, false, None, None);
        (self.rules_open, self.delete_armed, self.inspected) = (false, false, None);
        self.links.clear();
        self.rules.clear();
        self.rule_error.clear();
        self.notice.clear();
    }
}

/// The years the form offers: this one and the four before it.
pub fn year_presets(today: Day) -> [i32; 5] {
    let year = ct::year_of(today);
    [year, year - 1, year - 2, year - 3, year - 4]
}

fn preset_of(range: ScanDateRange, today: Day) -> DateRangePreset {
    if range.is_all_time() {
        return DateRangePreset::AllTime;
    }
    if range == ScanDateRange::from_preset(DateRangePreset::Last90Days, today) {
        return DateRangePreset::Last90Days;
    }
    year_presets(today)
        .into_iter()
        .find(|year| range == ScanDateRange::from_preset(DateRangePreset::Year(*year), today))
        .map_or(DateRangePreset::Custom, DateRangePreset::Year)
}

/// A range as words `ScanDateRange::parse_shorthand` reads back to the same range.
fn range_text(range: ScanDateRange) -> String {
    match (range.from_day, range.to_day) {
        (None, None) => String::new(),
        (Some(from), Some(to)) => format!("{} to {}", ct::format_iso(from), ct::format_iso(to)),
        (Some(from), None) => format!("since {}", ct::format_iso(from)),
        (None, Some(to)) => format!("before {}", ct::format_iso(ct::add_days(to, 1))),
    }
}

/// The exact days of a range, for the banner's badge: `2023-01-01 .. 2023-12-31`.
pub fn range_badge(range: ScanDateRange) -> String {
    match (range.from_day, range.to_day) {
        (Some(from), Some(to)) => format!("{} .. {}", ct::format_iso(from), ct::format_iso(to)),
        _ => range.badge_label(),
    }
}

/// The form of the in-window dialog that makes or changes a virtual mailbox.
#[derive(Clone, Debug, PartialEq)]
pub struct SmartForm {
    /// The mailbox being changed; `None` for a new one.
    pub editing: Option<String>,
    pub template: QueryTemplateId,
    pub name: String,
    /// The person wrote the name: a template or a date range no longer renames it.
    name_typed: bool,
    pub prompt: String,
    prompt_typed: bool,
    pub preset: DateRangePreset,
    /// The range in the person's words: "all of 2023".
    pub date_text: String,
    pub from: String,
    pub to: String,
    pub range: Result<ScanDateRange, String>,
    pub scope: ScanScope,
    pub shared_rules: bool,
    pub system_prompt: String,
    pub parallel_gpus: bool,
    model_id: String,
    today: Day,
}

impl SmartForm {
    /// A new mailbox from the Invoices template, over all time.
    pub fn new(today: Day) -> Self {
        let mut form = Self {
            editing: None,
            template: QueryTemplateId::Invoices,
            name: String::new(),
            name_typed: false,
            prompt: String::new(),
            prompt_typed: false,
            preset: DateRangePreset::AllTime,
            date_text: String::new(),
            from: String::new(),
            to: String::new(),
            range: Ok(ScanDateRange::ALL_TIME),
            scope: ScanScope::AllMail,
            shared_rules: true,
            system_prompt: String::new(),
            parallel_gpus: DEFAULT_PARALLEL_GPUS,
            model_id: String::new(),
            today,
        };
        form.pick_template(QueryTemplateId::Invoices);
        form
    }

    /// The form filled with a mailbox as it is.
    pub fn edit(config: &SmartMailboxConfig, today: Day) -> Self {
        let (from, to) = config.date_range.to_iso_strings();
        Self {
            editing: Some(config.id.clone()),
            template: config.template_id,
            name: config.name.clone(),
            name_typed: true,
            prompt: config.prompt.clone(),
            prompt_typed: true,
            preset: preset_of(config.date_range, today),
            date_text: if config.date_label.trim().is_empty() { range_text(config.date_range) } else { config.date_label.clone() },
            from,
            to,
            range: Ok(config.date_range),
            scope: config.scope,
            shared_rules: config.use_shared_list_rules,
            system_prompt: config.system_prompt.clone(),
            parallel_gpus: config.parallel_gpus,
            model_id: config.model_id.clone(),
            today,
        }
    }

    /// The template's name with the range before it when the range has a
    /// short name: `2023 Invoices`, `2023 Q4 Invoices`.
    pub fn suggested_name(&self) -> String {
        let base = self.template.template().default_name;
        match &self.range {
            Ok(range) if !range.is_all_time() => {
                let label = range.badge_label();
                if label.contains("..") || label.starts_with("Since") || label.starts_with("Until") {
                    base.to_owned()
                } else {
                    format!("{label} {base}")
                }
            }
            _ => base.to_owned(),
        }
    }

    fn rename(&mut self) {
        if !self.name_typed {
            self.name = self.suggested_name();
        }
    }

    /// A template fills in its name, its question, its rules default and
    /// its instructions; a name or a question the person wrote stays.
    pub fn pick_template(&mut self, template: QueryTemplateId) {
        self.template = template;
        let chosen = template.template();
        self.rename();
        if !self.prompt_typed {
            self.prompt = chosen.description.to_owned();
        }
        self.shared_rules = chosen.use_shared_list_rules_default;
        self.system_prompt = chosen.system_prompt.to_owned();
    }

    pub fn set_name(&mut self, text: &str) {
        self.name = text.to_owned();
        self.name_typed = !text.trim().is_empty() && text.trim() != self.suggested_name();
    }

    pub fn set_prompt(&mut self, text: &str) {
        self.prompt = text.to_owned();
        self.prompt_typed = !text.trim().is_empty() && text.trim() != self.template.template().description;
    }

    fn take_range(&mut self, range: ScanDateRange) {
        (self.from, self.to) = range.to_iso_strings();
        self.preset = preset_of(range, self.today);
        self.range = Ok(range);
        self.rename();
    }

    /// One of the quick ranges. `Custom` keeps the range and waits for dates.
    pub fn pick_preset(&mut self, preset: DateRangePreset) {
        if preset == DateRangePreset::Custom {
            self.preset = preset;
            return;
        }
        self.date_text = match preset {
            DateRangePreset::Year(year) => format!("all of {year}"),
            DateRangePreset::Last90Days => "last 90 days".to_owned(),
            DateRangePreset::AllTime | DateRangePreset::Custom => String::new(),
        };
        self.take_range(ScanDateRange::from_preset(preset, self.today));
    }

    /// What the person typed for the range: `all of 2023`, `2023 Q4`, `2023-06`.
    pub fn set_date_text(&mut self, text: &str) {
        self.date_text = text.to_owned();
        match ScanDateRange::parse_shorthand(text, self.today) {
            Ok(range) => self.take_range(range),
            Err(error) => {
                self.range = Err(error);
                self.preset = DateRangePreset::Custom;
            }
        }
    }

    /// The two exact dates, either one open.
    pub fn set_bounds(&mut self, from: &str, to: &str) {
        match ScanDateRange::from_iso_bounds(from, to) {
            Ok(range) => {
                self.take_range(range);
                self.date_text = range_text(range);
            }
            Err(error) => {
                self.range = Err(error);
                self.preset = DateRangePreset::Custom;
            }
        }
        // As typed, also while they do not make a range yet.
        (self.from, self.to) = (from.to_owned(), to.to_owned());
    }

    pub fn system_prompt_edited(&self) -> bool {
        self.system_prompt != self.template.template().system_prompt
    }

    pub fn reset_system_prompt(&mut self) {
        self.system_prompt = self.template.template().system_prompt.to_owned();
    }

    /// The years of the quick ranges, this year first.
    pub fn year_choices(&self) -> [i32; 5] {
        year_presets(self.today)
    }

    /// The spreadsheet's columns as the template sets them.
    pub fn columns_preview(&self) -> String {
        let columns = self.template.template().default_columns;
        if columns.is_empty() {
            "Columns: the model sets them up on its first match, from what you ask for.".to_owned()
        } else {
            format!("Columns: {}", columns.join(" · "))
        }
    }

    /// The range in exact days, for the line under the date fields.
    pub fn range_preview(&self) -> String {
        match &self.range {
            Ok(range) => match (range.from_day, range.to_day) {
                (Some(from), Some(to)) => format!("{} · {} days", range_badge(*range), to - from + 1),
                (None, None) => "All mail, of any date".to_owned(),
                _ => range_badge(*range),
            },
            Err(_) => String::new(),
        }
    }

    /// Why the form cannot be sent as it is.
    pub fn problem(&self) -> Option<String> {
        if let Err(error) = &self.range {
            return Some(error.clone());
        }
        if self.system_prompt.len() > MAX_USER_SYSTEM_PROMPT_BYTES {
            return Some(format!("The search instructions are longer than {} KiB.", MAX_USER_SYSTEM_PROMPT_BYTES / 1024));
        }
        None
    }

    /// The file the mailbox would be written to, by its name alone.
    pub fn file_preview(&self, dir: &Path, taken: &[PathBuf]) -> String {
        let name = Some(self.name.trim()).filter(|name| !name.is_empty()).unwrap_or(self.template.template().default_name);
        unique_xlsx_path(dir, name, taken).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
    }

    pub fn spec(&self) -> Result<MailboxSpec, String> {
        if let Some(problem) = self.problem() {
            return Err(problem);
        }
        let date_range = self.range.clone()?;
        let date_label = if self.date_text.trim().is_empty() { date_range.badge_label() } else { self.date_text.trim().to_owned() };
        Ok(MailboxSpec {
            name: self.name.trim().to_owned(),
            prompt: self.prompt.trim().to_owned(),
            scope: self.scope,
            model_id: self.model_id.clone(),
            use_shared_list_rules: self.shared_rules,
            date_range,
            date_label,
            template_id: self.template,
            system_prompt: self.system_prompt.clone(),
            parallel_gpus: self.parallel_gpus,
        })
    }
}

/// The run button of the banner: its word, and whether it can be pressed.
pub fn run_button(status: ScanRunStatus, errors: u64) -> (&'static str, bool) {
    match status {
        ScanRunStatus::Idle => ("Start", true),
        ScanRunStatus::Running | ScanRunStatus::WaitingQuota => ("Pause", true),
        ScanRunStatus::Paused | ScanRunStatus::Error => ("Continue", true),
        ScanRunStatus::Completed if errors > 0 => ("Retry Errors", true),
        ScanRunStatus::Completed => ("Completed", false),
    }
}

/// What the scan is doing, in a few words.
pub fn state_line(status: ScanRunStatus, detail: &str, saving: bool) -> String {
    let state = match status {
        ScanRunStatus::Running => "Scanning — Pause to edit",
        ScanRunStatus::WaitingQuota => "Waiting for Gmail's quota — Pause to edit",
        ScanRunStatus::Idle => "Not started",
        ScanRunStatus::Paused => "Paused",
        ScanRunStatus::Completed => "Completed",
        ScanRunStatus::Error => "Stopped on an error",
    };
    let mut line = state.to_owned();
    if !detail.trim().is_empty() {
        line.push_str(" · ");
        line.push_str(detail.trim());
    }
    if saving {
        line.push_str(" · Saving your edits…");
    }
    line
}

/// The banner's telemetry line. While a scan runs it leads with the GPUs
/// and the rate; at rest with what was done.
pub fn stats_line(mailbox: &SmartMailboxSummary) -> String {
    let progress = &mailbox.progress;
    if matches!(mailbox.status, ScanRunStatus::Running | ScanRunStatus::WaitingQuota) {
        let mut line = progress.banner_line();
        let model = mailbox.config.preferred_model();
        if progress.total_gpus > 1 || progress.active_route_label.is_empty() {
            line.push_str(" · ");
            line.push_str(&model);
        }
        return line;
    }
    let (total, estimate) = progress.total_display();
    let mut line = format!("Scanned {} / {}{}", group(progress.scanned), if estimate { "~" } else { "" }, group(total));
    line.push_str(&format!(" · {} fast-skipped · {} rows", group(progress.skipped_by_rule), group(progress.extracted_rows)));
    if progress.errors > 0 {
        line.push_str(&format!(" · {} could not be read", group(progress.errors)));
    }
    line
}

/// How far the scan is, 0 to 1.
pub fn fraction(progress: &ScanProgress) -> f64 {
    let (total, _) = progress.total_display();
    if total == 0 {
        0.0
    } else {
        ((progress.scanned + progress.errors) as f64 / total as f64).clamp(0.0, 1.0)
    }
}

fn group(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The header fields a manual rule may test, in the order the field button steps through them.
const RULE_FIELDS: [RuleField; 7] =
    [RuleField::From, RuleField::ListId, RuleField::Sender, RuleField::ReturnPath, RuleField::Subject, RuleField::Snippet, RuleField::AnyHeader];

pub fn next_rule_field(field: RuleField) -> RuleField {
    let at = RULE_FIELDS.iter().position(|other| *other == field).unwrap_or(0);
    RULE_FIELDS[(at + 1) % RULE_FIELDS.len()]
}

pub fn rule_field_label(field: RuleField) -> &'static str {
    match field {
        RuleField::From => "From",
        RuleField::ListId => "List-Id",
        RuleField::Sender => "Sender",
        RuleField::ReturnPath => "Return-Path",
        RuleField::Subject => "Subject",
        RuleField::Snippet => "Snippet",
        RuleField::AnyHeader => "Any header",
    }
}

/// A rule in the drawer: what it matches, why and how often, and mail it skipped.
pub fn rule_lines(rule: &FastRule) -> (String, String, String) {
    let pattern = format!("{} ~ {}", rule_field_label(rule.field), rule.pattern);
    let mut detail = Vec::new();
    if !rule.reason.trim().is_empty() {
        detail.push(rule.reason.trim().to_owned());
    }
    detail.push(format!("{} skipped", group(rule.skipped_count)));
    detail.push(if rule.origin == RuleOrigin::Ai { "learned by the model" } else { "added by you" }.to_owned());
    if rule.scope == RuleScope::SharedList {
        detail.push("all mailboxes".to_owned());
    }
    let samples: Vec<String> = rule.samples.iter().map(|sample| format!("{} — {}", sample.from.trim(), sample.subject.trim())).collect();
    let samples = if samples.is_empty() { String::new() } else { format!("Skipped: {}", samples.join("  ·  ")) };
    (pattern, detail.join(" · "), samples)
}

/// What a press on a spreadsheet cell asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowClick {
    /// A cell of the row that is neither of the two below: the row's email,
    /// where the window has room to show it beside the spreadsheet.
    Row(MailRowLink),
    /// The row's Email cell: read the email.
    Email(MailRowLink),
    /// The row's Attachment cell: show the attachment.
    Attachment(MailRowLink),
}

impl RowClick {
    pub fn link(&self) -> &MailRowLink {
        match self {
            RowClick::Row(link) | RowClick::Email(link) | RowClick::Attachment(link) => link,
        }
    }
}

/// The mail behind a pressed cell: a data row of the data sheet that the
/// links sheet has a record for.
pub fn resolve_click(workbook: &Workbook, links: &[MailRowLink], sheet: &str, pos: Pos) -> Option<RowClick> {
    let data = workbook.sheets.iter().find(|sheet| !sheet.name.eq_ignore_ascii_case(LINKS_SHEET))?;
    if !data.name.eq_ignore_ascii_case(sheet) || pos.0 == 0 {
        return None;
    }
    let link = links.iter().find(|link| link.row_1based == pos.0 + 1)?.clone();
    let header = data.display((0, pos.1));
    Some(match header.trim() {
        ATTACHMENT_COLUMN if !(link.attachment_id.is_empty() && link.local_pdf_path.is_empty()) => RowClick::Attachment(link),
        EMAIL_COLUMN => RowClick::Email(link),
        _ => RowClick::Row(link),
    })
}

/// The row's PDF where the scanner kept it. A path that is not a PDF inside
/// the account's attachment folder is not read: the links sheet is part of
/// a file other programs can write.
pub fn cached_pdf(link: &MailRowLink, cache_dir: &Path) -> Option<PathBuf> {
    let path = PathBuf::from(&link.local_pdf_path);
    let inside = !cache_dir.as_os_str().is_empty() && path.starts_with(cache_dir) && path.components().all(|part| !matches!(part, Component::ParentDir));
    let is_pdf = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
    // A file of the cache's own: a link placed there could point anywhere.
    (inside && is_pdf && AttachmentCache::is_kept_file(&path)).then_some(path)
}

/// Which of a message's attachments a row's record names: by its id, else by its name.
pub fn attachment_index(attachments: &[AttachmentRef], attachment_id: &str, attachment_name: &str) -> Option<usize> {
    (0..attachments.len())
        .find(|index| attachment_tool_id(*index) == attachment_id)
        .or_else(|| attachments.iter().position(|att| !attachment_name.is_empty() && att.name == attachment_name))
        .or_else(|| attachments.iter().position(|att| is_pdf_attachment(&att.name, &att.mime_type)))
}

// --- a sample mailbox, offline ---

const DEMO_ID: &str = "mb-demo";

struct DemoMail {
    mails: Vec<(ScanEnvelope, Vec<u8>)>,
}

impl ScanMailSource for DemoMail {
    fn estimate_total(&self, _scope: ScanScope) -> Result<u64, GmailError> {
        Ok(self.mails.len() as u64)
    }
    fn list_ids_page(&self, _scope: ScanScope, _q: Option<&str>, _max_results: u32, _page_token: Option<&str>) -> Result<MessageListPage, GmailError> {
        // Everything the sample holds is in its spreadsheet already.
        Ok(MessageListPage { ids: Vec::new(), next_page_token: None, result_size_estimate: Some(0) })
    }
    fn fetch_envelope(&self, msg_key: &str) -> Result<ScanEnvelope, GmailError> {
        self.fetch_full_envelope(msg_key).map(|env| env.without_body())
    }
    fn fetch_full_envelope(&self, msg_key: &str) -> Result<ScanEnvelope, GmailError> {
        self.mails.iter().find(|(env, _)| env.msg_key == msg_key).map(|(env, _)| env.clone()).ok_or(GmailError::NotFound)
    }
    fn fetch_attachment(&self, msg_key: &str, _att: &AttachmentRef, _index: usize) -> Result<Vec<u8>, GmailError> {
        self.mails.iter().find(|(env, _)| env.msg_key == msg_key).map(|(_, pdf)| pdf.clone()).ok_or(GmailError::NotFound)
    }
}

fn demo_mails() -> Vec<(ScanEnvelope, Vec<u8>, [&'static str; 12])> {
    let mail = |key: &str, date: &str, vendor: &str, number: &str, cells: [&'static str; 12], pages: usize| {
        let pdf = makepad_pdf_parse::generate_test_pdf(pages);
        let env = ScanEnvelope {
            msg_key: key.to_owned(),
            thread_id: format!("thread-{key}"),
            message_id: format!("<{key}@billing.example>"),
            date_unix: ct::parse_iso(date).unwrap_or(0) as i64 * 86_400 + 9 * 3600,
            from: format!("{vendor} Billing <billing@{}.example>", vendor.split_whitespace().next().unwrap_or("vendor").to_lowercase()),
            to: "you@example.org".to_owned(),
            subject: format!("Your invoice {number}"),
            snippet: format!("Invoice {number} is attached."),
            attachments: vec![AttachmentRef { name: format!("{number}.pdf"), mime_type: "application/pdf".to_owned(), size_bytes: pdf.len() as u64, remote_id: String::new() }],
            body_text: format!("Dear customer,\n\nInvoice {number} is attached as a PDF.\n\nKind regards,\n{vendor}"),
            presentation: format!("<p>Dear customer,</p><p>Invoice <b>{number}</b> of {date} is attached as a PDF.</p><p>Kind regards,<br>{vendor}</p>"),
            body_fetched: true,
            ..Default::default()
        };
        (env, pdf, cells)
    };
    vec![
        mail("demo-1", "2023-03-14", "Hetzner Online", "INV-2023-0314", ["2023-03-14", "Hetzner Online GmbH", "DE", "DE812871812", "INV-2023-0314", "Cloud servers, March", "EU reverse charge", "100.00", "0.00", "100.00", "EUR", "Paid"], 2),
        mail("demo-2", "2023-06-02", "Boekhandel Noord", "F-23-1180", ["2023-06-02", "Boekhandel Noord B.V.", "NL", "NL001234567B01", "F-23-1180", "Reference books", "NL 9%", "55.05", "4.95", "60.00", "EUR", "Paid"], 1),
        mail("demo-3", "2023-11-20", "Atelier Lumen", "2023-447", ["2023-11-20", "Atelier Lumen SARL", "FR", "FR40303265045", "2023-447", "Studio lighting", "EU reverse charge", "840.00", "0.00", "840.00", "EUR", "Open"], 3),
    ]
}

/// A sample virtual mailbox for looking at this UI without an account:
/// three invoices of 2023 in `dir`, their mail and their PDFs made here. No
/// Google is asked anything; a scan started on it finds no mail to read.
/// Returns the scanner and the folder its attachments are in.
pub fn spawn_demo(dir: &Path, wake: Option<WakeUi>) -> Result<(AiScanWorker, PathBuf, PathBuf), String> {
    let (mailboxes_dir, cache_dir, db_path) = (dir.join("mailboxes"), dir.join("attachments"), dir.join("ai-scan.sqlite3"));
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let cache = Arc::new(AttachmentCache::at_dir(cache_dir.clone()));
    let mails = demo_mails();
    seed_demo(&db_path, &mailboxes_dir, &cache, &mails)?;
    let mail: Arc<dyn ScanMailSource> = Arc::new(DemoMail { mails: mails.into_iter().map(|(env, pdf, _)| (env, pdf)).collect() });
    let dirs = (cache_dir, mailboxes_dir.clone());
    // The store is the scanner thread's own: it is opened there.
    let worker = AiScanWorker::spawn(
        Some(mail.clone()),
        move |emit| ThreeStageScanner::new(AiScannerStore::open(&db_path)?, mailboxes_dir, mail, cache, Arc::new(HubFleetBackend), emit),
        wake,
    )?;
    Ok((worker, dirs.0, dirs.1))
}

/// Write the sample mailbox, its spreadsheet and its PDFs, unless they are there.
fn seed_demo(db_path: &Path, mailboxes_dir: &Path, cache: &AttachmentCache, mails: &[(ScanEnvelope, Vec<u8>, [&'static str; 12])]) -> Result<(), String> {
    let mut store = AiScannerStore::open(db_path)?;
    if store.get_mailbox(DEMO_ID)?.is_none() {
        let range = ScanDateRange::from_preset(DateRangePreset::Year(2023), 0);
        let spec = MailboxSpec::from_template(QueryTemplateId::Invoices, range, "all of 2023");
        let config = SmartMailboxConfig {
            id: DEMO_ID.to_owned(),
            name: "2023 Invoices".to_owned(),
            prompt: spec.prompt,
            scope: spec.scope,
            model_id: spec.model_id,
            use_shared_list_rules: spec.use_shared_list_rules,
            date_range: range,
            date_label: spec.date_label,
            xlsx_path: mailboxes_dir.join("2023-invoices.xlsx"),
            template_id: spec.template_id,
            system_prompt: spec.system_prompt,
            parallel_gpus: spec.parallel_gpus,
        };
        let mut book = MailboxBook::create(&config);
        let mut commits = Vec::new();
        for (env, pdf, cells) in mails {
            let att = &env.attachments[0];
            let path = cache.put(&env.msg_key, &attachment_tool_id(0), &att.name, pdf)?;
            let cells: Vec<String> = cells.iter().map(|cell| (*cell).to_owned()).collect();
            let source = RowSource { msg_key: &env.msg_key, thread_id: &env.thread_id, subject: &env.subject };
            book.append_row(source, &cells, &attachment_tool_id(0), &att.name, &path.to_string_lossy(), "An invoice with its PDF")?;
            store.upsert_envelope(env)?;
            commits.push(ItemCommit::new(&env.msg_key, ItemDisposition::Matched, "An invoice with its PDF"));
        }
        book.save(&config.xlsx_path)?;
        store.create_mailbox(&config)?;
        // Two newsletters a learned rule skipped, so the rules drawer has something to show.
        let rule = FastRule {
            id: "rule-demo".to_owned(),
            scope: RuleScope::Mailbox,
            mailbox_id: DEMO_ID.to_owned(),
            field: RuleField::ListId,
            pattern: "^<weekly\\.lists\\.example\\.org>$".to_owned(),
            reason: "A weekly newsletter, never an invoice".to_owned(),
            origin: RuleOrigin::Ai,
            state: RuleState::Enabled,
            skipped_count: 0,
            samples: Vec::new(),
            created_at_unix: 0,
        };
        let sample = RuleSample { from: "Weekly News <news@lists.example.org>".to_owned(), subject: "This week in review".to_owned() };
        let mut ids: Vec<String> = mails.iter().map(|(env, _, _)| env.msg_key.clone()).collect();
        for key in ["demo-news-1", "demo-news-2"] {
            ids.push(key.to_owned());
            commits.push(ItemCommit { rule_id: rule.id.clone(), ..ItemCommit::new(key, ItemDisposition::SkippedByRule, "") });
        }
        store.append_enumerated_ids(DEMO_ID, &ids, None)?;
        let hits = vec![(rule.id.clone(), sample.clone()), (rule.id.clone(), sample)];
        store.record_decisions_and_rules(DEMO_ID, &commits, &[rule], &hits)?;
        store.set_extracted_rows(DEMO_ID, mails.len() as u64)?;
        store.set_mailbox_status(DEMO_ID, ScanRunStatus::Paused, "", 0)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ai_scanner::AiScanReply, gmail::testutil::TempDir};
    use std::time::Duration;

    #[test]
    fn form_prefills_from_templates_and_reads_date_ranges() {
        let today = ct::parse_iso("2026-12-04").unwrap();
        assert_eq!(year_presets(today), [2026, 2025, 2024, 2023, 2022]);
        let mut form = SmartForm::new(today);
        let invoices = QueryTemplateId::Invoices.template();
        assert_eq!((form.name.as_str(), form.preset, form.problem()), ("Invoices", DateRangePreset::AllTime, None));
        assert_eq!((form.prompt.as_str(), form.system_prompt.as_str()), (invoices.description, invoices.system_prompt));
        assert!(form.columns_preview().starts_with("Columns: Date · Vendor") && form.range_preview() == "All mail, of any date");

        // A range names the mailbox until the person names it.
        form.set_date_text("all of 2023");
        assert_eq!((form.from.as_str(), form.to.as_str(), form.preset), ("2023-01-01", "2023-12-31", DateRangePreset::Year(2023)));
        assert_eq!((form.name.as_str(), form.range_preview().as_str()), ("2023 Invoices", "2023-01-01 .. 2023-12-31 · 365 days"));
        form.set_date_text("2023 Q4");
        assert_eq!((form.name.as_str(), form.preset), ("2023 Q4 Invoices", DateRangePreset::Custom));
        form.pick_preset(DateRangePreset::Year(2025));
        assert_eq!((form.date_text.as_str(), form.name.as_str()), ("all of 2025", "2025 Invoices"));
        form.pick_template(QueryTemplateId::Subscriptions);
        assert_eq!(form.name, "2025 Subscriptions", "the template renames a mailbox nobody named");
        assert_eq!(form.system_prompt, QueryTemplateId::Subscriptions.template().system_prompt);
        form.set_name("Software I pay for");
        form.pick_preset(DateRangePreset::Last90Days);
        form.pick_template(QueryTemplateId::Invoices);
        assert_eq!((form.name.as_str(), form.from.as_str(), form.to.as_str()), ("Software I pay for", "2026-09-06", "2026-12-04"));

        // What is no range says why and blocks the form; exact dates work, either one open.
        form.set_date_text("not-a-date");
        assert!(form.problem().is_some_and(|problem| problem.contains("is not a date")), "{:?}", form.problem());
        assert!(form.spec().is_err() && form.range_preview().is_empty() && form.preset == DateRangePreset::Custom);
        form.set_bounds("2023-06-01", "2023-05-01");
        assert!(form.problem().is_some_and(|problem| problem.contains("before it starts")) && form.from == "2023-06-01");
        form.set_bounds("2023-06-01", "");
        assert_eq!((form.problem(), form.date_text.as_str(), form.preset), (None, "since 2023-06-01", DateRangePreset::Custom));
        form.set_bounds("", "2023-06-30");
        assert_eq!(ScanDateRange::parse_shorthand(&form.date_text, today), form.range, "the words read back to the same range");

        // The instructions are the person's to edit, within their size, and to reset.
        form.system_prompt.push_str("\nAlso exclude invoices under 10 EUR.");
        assert!(form.system_prompt_edited() && form.spec().unwrap().system_prompt.ends_with("under 10 EUR."));
        form.system_prompt = "x".repeat(MAX_USER_SYSTEM_PROMPT_BYTES + 1);
        assert!(form.problem().is_some_and(|problem| problem.contains("8 KiB")));
        form.reset_system_prompt();
        assert!(!form.system_prompt_edited());
        let spec = form.spec().unwrap();
        assert_eq!((spec.name.as_str(), spec.template_id, spec.parallel_gpus, spec.scope), ("Software I pay for", QueryTemplateId::Invoices, true, ScanScope::AllMail));
        assert_eq!((spec.date_range.to_iso_strings(), spec.date_label.as_str()), ((String::new(), "2023-06-30".to_owned()), "before 2023-07-01"));
        let dir = TempDir::new("smart-form");
        assert_eq!(form.file_preview(dir.path(), &[]), "software-i-pay-for.xlsx");
        assert_eq!(form.file_preview(dir.path(), &[dir.path().join("software-i-pay-for.xlsx")]), "software-i-pay-for-2.xlsx");

        // Editing starts from the mailbox as it is.
        let config = SmartMailboxConfig {
            id: "mb-1".into(),
            name: "Trips".into(),
            prompt: "Flights and hotels".into(),
            scope: ScanScope::Inbox,
            model_id: String::new(),
            use_shared_list_rules: false,
            date_range: ScanDateRange::from_preset(DateRangePreset::Year(2024), today),
            date_label: "2024".into(),
            xlsx_path: dir.path().join("trips.xlsx"),
            template_id: QueryTemplateId::TravelAndBookings,
            system_prompt: "Only trips I paid for.".into(),
            parallel_gpus: false,
        };
        let mut edit = SmartForm::edit(&config, today);
        assert_eq!((edit.editing.as_deref(), edit.preset, edit.date_text.as_str()), (Some("mb-1"), DateRangePreset::Year(2024), "2024"));
        edit.pick_preset(DateRangePreset::AllTime);
        let spec = edit.spec().unwrap();
        assert_eq!((spec.name.as_str(), spec.prompt.as_str(), spec.date_label.as_str(), spec.parallel_gpus), ("Trips", "Flights and hotels", "All Time", false));
    }

    #[test]
    fn banner_words_rule_lines_and_cell_clicks() {
        // The banner: GPUs and rate while scanning, what was done at rest.
        let config = SmartMailboxConfig {
            id: "mb-1".into(),
            name: "2023 Invoices".into(),
            prompt: String::new(),
            scope: ScanScope::AllMail,
            model_id: "qwen3.8-27b".into(),
            use_shared_list_rules: true,
            date_range: ScanDateRange::from_preset(DateRangePreset::Year(2023), 0),
            date_label: "2023".into(),
            xlsx_path: PathBuf::from("2023-invoices.xlsx"),
            template_id: QueryTemplateId::Invoices,
            system_prompt: String::new(),
            parallel_gpus: true,
        };
        assert_eq!(range_badge(config.date_range), "2023-01-01 .. 2023-12-31");
        assert_eq!(range_badge(ScanDateRange::ALL_TIME), "All Time");
        let progress = ScanProgress {
            enumerated: 1500,
            server_total_estimate: 4100,
            scanned: 1420,
            skipped_by_rule: 890,
            extracted_rows: 47,
            active_gpus: 5,
            busy_gpus: 4,
            total_gpus: 5,
            emails_per_min: 48.0,
            eta_secs: Some(290),
            ..Default::default()
        };
        let mut mailbox = SmartMailboxSummary { config, status: ScanRunStatus::Running, status_detail: String::new(), quota_resume_unix: 0, progress };
        assert_eq!(stats_line(&mailbox), "5 GPUs active · 48/min · Scanned 1,420 / ~4,100 · 890 fast-skipped · 47 rows · ETA ~5m · qwen3.8-27b");
        assert!((fraction(&mailbox.progress) - 1420.0 / 4100.0).abs() < 1e-9);
        (mailbox.status, mailbox.progress.errors) = (ScanRunStatus::Paused, 2);
        assert_eq!(stats_line(&mailbox), "Scanned 1,420 / ~4,100 · 890 fast-skipped · 47 rows · 2 could not be read");
        assert_eq!(fraction(&ScanProgress::default()), 0.0);
        let buttons: Vec<(&str, bool)> = [ScanRunStatus::Idle, ScanRunStatus::Running, ScanRunStatus::WaitingQuota, ScanRunStatus::Paused, ScanRunStatus::Error, ScanRunStatus::Completed]
            .into_iter()
            .map(|status| run_button(status, 0))
            .collect();
        assert_eq!(buttons, [("Start", true), ("Pause", true), ("Pause", true), ("Continue", true), ("Continue", true), ("Completed", false)]);
        assert_eq!(run_button(ScanRunStatus::Completed, 3), ("Retry Errors", true));
        assert_eq!(state_line(ScanRunStatus::Running, "", false), "Scanning — Pause to edit");
        assert_eq!(state_line(ScanRunStatus::Error, "The AI Hub is unreachable", true), "Stopped on an error · The AI Hub is unreachable · Saving your edits…");

        // A rule row; the field button visits every field and comes back.
        let rule = FastRule {
            id: "rule-1".into(),
            scope: RuleScope::SharedList,
            mailbox_id: String::new(),
            field: RuleField::ListId,
            pattern: "^<news\\.example\\.org>$".into(),
            reason: "A newsletter".into(),
            origin: RuleOrigin::Ai,
            state: RuleState::Enabled,
            skipped_count: 1240,
            samples: vec![RuleSample { from: "News <news@example.org>".into(), subject: "Issue 12".into() }],
            created_at_unix: 0,
        };
        let (pattern, detail, samples) = rule_lines(&rule);
        assert_eq!(pattern, "List-Id ~ ^<news\\.example\\.org>$");
        assert_eq!(detail, "A newsletter · 1,240 skipped · learned by the model · all mailboxes");
        assert_eq!(samples, "Skipped: News <news@example.org> — Issue 12");
        let mut field = RuleField::From;
        let mut seen = vec![field];
        for _ in 0..RULE_FIELDS.len() {
            field = next_rule_field(field);
            seen.push(field);
        }
        assert!(seen.len() == 8 && seen[7] == RuleField::From && RULE_FIELDS.iter().all(|field| seen.contains(field)));

        // The sample mailbox: its scanner sends a workbook whose rows lead to their mail and PDFs.
        let dir = TempDir::new("smart-demo");
        let (worker, cache_dir, _) = spawn_demo(dir.path(), None).unwrap();
        assert!(worker.send(AiScanRequest::ListMailboxes).is_ok() && worker.send(AiScanRequest::OpenWorkbook { mailbox_id: DEMO_ID.into() }).is_ok());
        assert!(worker.send(AiScanRequest::LoadRules { mailbox_id: DEMO_ID.into() }).is_ok() && worker.send(AiScanRequest::ReadMessage { msg_key: "demo-2".into() }).is_ok());
        let (mut listed, mut book, mut rules, mut read) = (None, None, None, None);
        let started = Instant::now();
        while listed.is_none() || book.is_none() || rules.is_none() || read.is_none() {
            assert!(started.elapsed() < Duration::from_secs(20), "the sample scanner did not answer");
            match worker.poll() {
                Some(AiScanReply::Mailboxes(all)) => listed = Some(all),
                Some(AiScanReply::WorkbookUpdated { workbook, links, .. }) => book = Some((workbook.into_workbook(), links)),
                Some(AiScanReply::Rules { rules: found, .. }) => rules = Some(found),
                Some(AiScanReply::MessageBody { subject, attachments, .. }) => read = Some((subject, attachments)),
                Some(AiScanReply::Notice(notice)) => panic!("{notice}"),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        let (listed, (workbook, links), rules, (subject, attachments)) = (listed.unwrap(), book.unwrap(), rules.unwrap(), read.unwrap());
        assert_eq!((listed.len(), listed[0].status, listed[0].progress.matched, listed[0].progress.skipped_by_rule, listed[0].progress.extracted_rows), (1, ScanRunStatus::Paused, 3, 2, 3));
        assert_eq!((rules.len(), rules[0].skipped_count, rules[0].samples.len()), (1, 2, 1), "the same sample is kept once");
        assert_eq!((subject.as_str(), attachments.len()), ("Your invoice F-23-1180", 1));
        let sheet = workbook.sheets.iter().find(|sheet| !sheet.hidden).unwrap();
        assert_eq!((sheet.name.as_str(), links.len()), ("2023 Invoices", 3));
        let column = |name: &str| (0..20).find(|col| sheet.display((0, *col)) == name).unwrap();
        let row = links[1].row_1based - 1;
        assert_eq!(sheet.display((row, column("Vendor"))), "Boekhandel Noord B.V.");
        // A cell of a data row stands for its email; its Attachment cell for its PDF.
        assert_eq!(resolve_click(&workbook, &links, "2023 Invoices", (row, column("Vendor"))), Some(RowClick::Row(links[1].clone())));
        assert_eq!(resolve_click(&workbook, &links, "2023 Invoices", (row, column("Email"))), Some(RowClick::Email(links[1].clone())));
        assert_eq!(resolve_click(&workbook, &links, "2023 invoices", (row, column("Attachment"))), Some(RowClick::Attachment(links[1].clone())));
        assert_eq!(resolve_click(&workbook, &links, "2023 Invoices", (0, column("Vendor"))), None, "the header row is no mail");
        assert_eq!(resolve_click(&workbook, &links, LINKS_SHEET, (row, 0)), None);
        assert_eq!(resolve_click(&workbook, &links, "2023 Invoices", (row + 40, 0)), None, "a row without a record is no mail");
        // The PDF is read from the scanner's own folder and nowhere else.
        let pdf = cached_pdf(&links[1], &cache_dir).unwrap();
        assert!(pdf.starts_with(&cache_dir) && pdf.to_string_lossy().ends_with("F-23-1180.pdf"));
        let elsewhere = MailRowLink { local_pdf_path: dir.path().join("ai-scan.sqlite3").to_string_lossy().into_owned(), ..links[1].clone() };
        assert_eq!(cached_pdf(&elsewhere, &cache_dir), None);
        let outside = MailRowLink { local_pdf_path: format!("{}/../attachments/x.pdf", cache_dir.display()), ..links[1].clone() };
        assert_eq!(cached_pdf(&outside, &cache_dir), None);
        assert_eq!(cached_pdf(&links[1], Path::new("")), None);
        assert_eq!(attachment_index(&attachments, "att-0", ""), Some(0));
        assert_eq!(attachment_index(&attachments, "", "F-23-1180.pdf"), Some(0));
        assert_eq!(attachment_index(&[], "att-0", "x.pdf"), None);
        let finished = worker.retire();
        while !finished.load(Ordering::Acquire) {
            assert!(started.elapsed() < Duration::from_secs(20), "the sample scanner did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
