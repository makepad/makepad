//! The AI scanner: a virtual mailbox is a question ("all invoices of 2023")
//! answered into a real `.xlsx`. Three stages keep it cheap. Stage 0 skips
//! mail by learned regex rules, Stage 1 screens batches of envelopes on a
//! local model, and Stage 2 reads the mail and its PDFs with tool calls and
//! writes the rows. One coordinator thread owns the store, the workbooks and
//! the rules; one worker per GPU does the model work.
pub mod agent;
pub mod classifier;
pub mod date_range;
pub mod engine;
pub mod fleet_pool;
pub mod rules;
pub mod store;
pub mod templates;
pub mod tools;
pub mod worker;
pub mod workbook_bridge;

use crate::source::{AttachmentRef, MailListHeaders, MailMessage};
use date_range::ScanDateRange;
use rules::{FastRule, RuleField, RuleScope};
use std::path::PathBuf;
use templates::QueryTemplateId;
use workbook_bridge::{MailRowLink, SendWorkbook};

pub const DEFAULT_SCANNER_MODEL: &str = "qwen3.8-27b";
pub const MAX_RULE_PATTERN_BYTES: usize = 256;
pub const RULE_REGEX_MAX_SIZE: usize = 4096;
pub const RULE_REGEX_MAX_HEAP_BYTES: usize = 128 * 1024;
pub const MAX_RULES_PER_MAILBOX: usize = 256;
pub const MAX_SHARED_RULES: usize = 256;
pub const MAX_RULE_SAMPLES: usize = 5;
pub const LLM_BATCH_SIZE: usize = 6;
pub const MAX_BATCH_PROMPT_BYTES: usize = 10_000;
pub const MAX_BODY_CHARS_FOR_AI: usize = 6_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanScope {
    Inbox,
    AllMail,
}

impl ScanScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::AllMail => "all_mail",
        }
    }
    pub fn from_str_lossy(text: &str) -> Self {
        if text == "all_mail" {
            Self::AllMail
        } else {
            Self::Inbox
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanRunStatus {
    Idle,
    Running,
    Paused,
    WaitingQuota,
    Completed,
    Error,
}

impl ScanRunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::WaitingQuota => "waiting_quota",
            Self::Completed => "completed",
            Self::Error => "error",
        }
    }
    pub fn from_str_lossy(text: &str) -> Self {
        match text {
            "running" => Self::Running,
            "paused" => Self::Paused,
            "waiting_quota" => Self::WaitingQuota,
            "completed" => Self::Completed,
            "error" => Self::Error,
            _ => Self::Idle,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ItemDisposition {
    /// Listed, not yet screened.
    Pending,
    /// Screening found it worth reading: Stage 2 decides and writes the row.
    NeedExtract,
    Matched,
    NotMatched,
    SkippedByRule,
    /// Listed by the server's day-wide cushion, outside the exact range.
    OutOfRange,
    Gone,
    Error,
}

impl ItemDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::NeedExtract => "need_extract",
            Self::Matched => "matched",
            Self::NotMatched => "not_matched",
            Self::SkippedByRule => "skipped_rule",
            Self::OutOfRange => "out_of_range",
            Self::Gone => "gone",
            Self::Error => "error",
        }
    }
    pub fn from_str_lossy(text: &str) -> Self {
        match text {
            "need_extract" => Self::NeedExtract,
            "matched" => Self::Matched,
            "not_matched" => Self::NotMatched,
            "skipped_rule" => Self::SkippedByRule,
            "out_of_range" => Self::OutOfRange,
            "gone" => Self::Gone,
            "error" => Self::Error,
            _ => Self::Pending,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmartMailboxConfig {
    pub id: String,
    pub name: String,
    /// The person's question in their own words.
    pub prompt: String,
    pub scope: ScanScope,
    /// Empty means the best local Qwen the AI Hub offers.
    pub model_id: String,
    pub use_shared_list_rules: bool,
    pub date_range: ScanDateRange,
    /// The range as the person wrote it ("all of 2023").
    pub date_label: String,
    pub xlsx_path: PathBuf,
    pub template_id: QueryTemplateId,
    /// The editable search and extraction instructions, at most
    /// [`templates::MAX_USER_SYSTEM_PROMPT_BYTES`].
    pub system_prompt: String,
    pub parallel_gpus: bool,
}

impl SmartMailboxConfig {
    /// The model to ask for, or `None` to let the hub choose.
    pub fn preferred_model(&self) -> String {
        let model = self.model_id.trim();
        if !model.is_empty() {
            return model.to_owned();
        }
        std::env::var("MAKEPAD_AI_MODEL").ok().map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).unwrap_or_else(|| DEFAULT_SCANNER_MODEL.to_owned())
    }
}

/// What a person fills in to make or change a virtual mailbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxSpec {
    pub name: String,
    pub prompt: String,
    pub scope: ScanScope,
    pub model_id: String,
    pub use_shared_list_rules: bool,
    pub date_range: ScanDateRange,
    pub date_label: String,
    pub template_id: QueryTemplateId,
    pub system_prompt: String,
    pub parallel_gpus: bool,
}

impl MailboxSpec {
    /// A new mailbox of `template`, its name, instructions and rules as the template sets them.
    pub fn from_template(template_id: QueryTemplateId, date_range: ScanDateRange, date_label: &str) -> Self {
        let template = template_id.template();
        Self {
            name: template.default_name.to_owned(),
            prompt: template.description.to_owned(),
            scope: ScanScope::AllMail,
            model_id: String::new(),
            use_shared_list_rules: template.use_shared_list_rules_default,
            date_range,
            date_label: date_label.to_owned(),
            template_id,
            system_prompt: template.system_prompt.to_owned(),
            parallel_gpus: fleet_pool::DEFAULT_PARALLEL_GPUS,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SmartMailboxSummary {
    pub config: SmartMailboxConfig,
    pub status: ScanRunStatus,
    pub status_detail: String,
    pub quota_resume_unix: i64,
    pub progress: ScanProgress,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanProgress {
    pub enumerated: u64,
    pub server_total_estimate: u64,
    pub enum_done: bool,
    /// matched + not_matched + skipped_by_rule + gone
    pub scanned: u64,
    pub matched: u64,
    pub not_matched: u64,
    pub skipped_by_rule: u64,
    pub need_extract: u64,
    pub out_of_range: u64,
    pub gone: u64,
    pub errors: u64,
    pub active_rules: u64,
    /// Data rows of the mailbox's spreadsheet.
    pub extracted_rows: u64,
    /// For example "qwen3.8-27b on 192.0.2.76".
    pub active_route_label: String,
    pub items_per_sec: f64,
    pub eta_secs: Option<u64>,
    /// Workers that can take work now (idle or busy).
    pub active_gpus: usize,
    pub busy_gpus: usize,
    /// Every worker of the pool that is not being retired.
    pub total_gpus: usize,
    pub emails_per_min: f32,
    pub gpu_labels: Vec<String>,
}

impl ScanProgress {
    /// The denominator of the progress bar, and whether it is an estimate.
    /// Mail outside the exact date range is not part of the work.
    pub fn total_display(&self) -> (u64, bool) {
        let listed = self.enumerated.saturating_sub(self.out_of_range);
        if self.enum_done {
            (listed, false)
        } else {
            (listed.max(self.server_total_estimate), true)
        }
    }

    /// The one line of the control banner.
    pub fn banner_line(&self) -> String {
        let (total, estimate) = self.total_display();
        let scanned = format!("Scanned {} / {}{}", group_thousands(self.scanned), if estimate { "~" } else { "" }, group_thousands(total));
        let skipped = format!("{} fast-skipped", group_thousands(self.skipped_by_rule));
        if self.active_gpus == 0 && self.total_gpus > 0 {
            return format!("0 / {} GPUs active (waiting for GPU) · {scanned} · {skipped}", self.total_gpus);
        }
        let gpus = if self.total_gpus > 1 {
            format!("{} GPUs active", self.active_gpus)
        } else if self.active_route_label.is_empty() {
            "1 GPU".to_owned()
        } else {
            format!("1 GPU ({})", self.active_route_label)
        };
        let mut line = format!("{gpus} · {:.0}/min · {scanned} · {skipped} · {} rows", self.emails_per_min, group_thousands(self.extracted_rows));
        if let Some(eta) = self.eta_secs {
            line.push_str(&match eta {
                0..=59 => format!(" · ETA ~{eta}s"),
                60..=3599 => format!(" · ETA ~{}m", eta.div_ceil(60)),
                _ => format!(" · ETA ~{}h", eta.div_ceil(3600)),
            });
        }
        line
    }
}

fn group_thousands(number: u64) -> String {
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

/// What the scanner knows of one message: its metadata for screening, and
/// its text and attachments once Stage 2 has read it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanEnvelope {
    pub msg_key: String,
    pub thread_id: String,
    pub message_id: String,
    pub date_unix: i64,
    pub from: String,
    pub to: String,
    pub list_headers: MailListHeaders,
    pub subject: String,
    pub snippet: String,
    pub label_ids: Vec<String>,
    pub attachments: Vec<AttachmentRef>,
    pub body_text: String,
    pub presentation: String,
    pub body_fetched: bool,
}

impl ScanEnvelope {
    pub fn from_message(msg_key: &str, message: MailMessage) -> Self {
        let fetched = message.body_fetched;
        let snippet: String = message.body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect();
        Self {
            msg_key: msg_key.to_owned(),
            thread_id: message.thread_id,
            message_id: message.message_id,
            date_unix: message.date,
            from: message.from,
            to: message.to,
            list_headers: message.list_headers,
            subject: message.subject,
            snippet,
            label_ids: message.label_ids,
            attachments: message.attachment_refs,
            body_text: if fetched { message.body } else { String::new() },
            presentation: if fetched { message.presentation } else { String::new() },
            body_fetched: fetched,
        }
    }

    /// True when the standard bulk and mailing-list headers are present.
    pub fn has_mailing_list_evidence(&self) -> bool {
        let h = &self.list_headers;
        !h.list_id.trim().is_empty()
            || !h.list_unsubscribe.trim().is_empty()
            || matches!(h.precedence.trim().to_ascii_lowercase().as_str(), "bulk" | "list" | "junk")
            || (!h.auto_submitted.trim().is_empty() && !h.auto_submitted.trim().eq_ignore_ascii_case("no"))
    }

    /// The envelope as screening sees it: no body, no presentation.
    pub fn without_body(&self) -> Self {
        Self { body_text: String::new(), presentation: String::new(), ..self.clone() }
    }
}

#[derive(Clone, Debug)]
pub struct SmartMatchRow {
    pub msg_key: String,
    pub thread_id: String,
    pub message_id: String,
    pub from: String,
    pub to: String,
    pub subject: String,
    pub snippet: String,
    pub date_unix: i64,
    pub attachments: Vec<AttachmentRef>,
    pub body_fetched: bool,
    pub confidence: f32,
    pub reason: String,
}

pub enum AiScanRequest {
    ListMailboxes,
    CreateMailbox { spec: MailboxSpec, start_immediately: bool },
    /// A changed date range lists the mail again; cached envelopes and rows stay.
    UpdateMailbox { id: String, spec: MailboxSpec },
    DeleteMailbox { id: String },
    StartOrContinue { mailbox_id: String },
    Pause { mailbox_id: String },
    /// Look for mail that arrived since the last listing and scan it first.
    ScanNew { mailbox_id: String },
    /// Send the mailbox's spreadsheet as it is on disk.
    OpenWorkbook { mailbox_id: String },
    /// The person edited cells; refused while that mailbox's scan runs.
    SaveUserWorkbook { mailbox_id: String, workbook: SendWorkbook },
    LoadMatches { mailbox_id: String, filter_query: String },
    LoadRules { mailbox_id: String },
    SetRuleEnabled { mailbox_id: String, rule_id: String, enabled: bool, rescan_skipped: bool },
    DeleteRule { mailbox_id: String, rule_id: String, rescan_skipped: bool },
    AddManualRule { mailbox_id: String, scope: RuleScope, field: RuleField, pattern: String, reason: String },
    ReadMessage { msg_key: String },
    OpenAttachment { msg_key: String, att: AttachmentRef, index: usize },
    Shutdown,
}

pub enum AiScanReply {
    Mailboxes(Vec<SmartMailboxSummary>),
    Progress { mailbox_id: String, status: ScanRunStatus, detail: String, progress: ScanProgress },
    WorkbookUpdated { mailbox_id: String, workbook: SendWorkbook, links: Vec<MailRowLink>, xlsx_path: PathBuf },
    Matches { mailbox_id: String, rows: Vec<SmartMatchRow>, total: usize },
    Rules { mailbox_id: String, rules: Vec<FastRule> },
    RuleError { mailbox_id: String, message: String },
    /// One message for the reader: its headers, its text, its attachments.
    MessageBody { msg_key: String, from: String, to: String, subject: String, date_unix: i64, presentation_html: std::sync::Arc<String>, attachments: Vec<AttachmentRef> },
    MessageBodyError { msg_key: String, message: String },
    AttachmentSaved { msg_key: String, index: usize, path: PathBuf },
    AttachmentError { msg_key: String, index: usize, message: String },
    Notice(String),
}

pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// A short random id with a prefix, for mailboxes and rules.
pub(crate) fn new_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos());
    let seed = format!("{nanos}-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    format!("{prefix}-{}", &crate::gmail::encoding::sha256_hex(seed.as_bytes())[..16])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_line_shows_gpus_rate_and_honest_totals() {
        let mut progress = ScanProgress {
            enumerated: 1500,
            server_total_estimate: 4100,
            scanned: 1420,
            skipped_by_rule: 890,
            extracted_rows: 47,
            active_gpus: 5,
            busy_gpus: 4,
            total_gpus: 5,
            emails_per_min: 48.2,
            eta_secs: Some(290),
            ..Default::default()
        };
        assert_eq!(progress.banner_line(), "5 GPUs active · 48/min · Scanned 1,420 / ~4,100 · 890 fast-skipped · 47 rows · ETA ~5m");
        progress.active_gpus = 0;
        assert_eq!(progress.banner_line(), "0 / 5 GPUs active (waiting for GPU) · Scanned 1,420 / ~4,100 · 890 fast-skipped");
        // Once the listing is done the total is exact, without what fell outside the date range.
        let single = ScanProgress {
            enumerated: 400,
            out_of_range: 60,
            enum_done: true,
            server_total_estimate: 4100,
            scanned: 340,
            skipped_by_rule: 210,
            extracted_rows: 11,
            active_gpus: 1,
            total_gpus: 1,
            emails_per_min: 12.0,
            active_route_label: "qwen3.8-27b on 192.0.2.76".into(),
            ..Default::default()
        };
        assert_eq!(single.total_display(), (340, false));
        assert_eq!(single.banner_line(), "1 GPU (qwen3.8-27b on 192.0.2.76) · 12/min · Scanned 340 / 340 · 210 fast-skipped · 11 rows");
    }
}
