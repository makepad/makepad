//! Stage 2: extraction. The model works on one email with tool calls: it
//! reads the mail and its PDFs, writes rows, and says when it is done. The
//! loop here is bounded in rounds and calls, runs against any
//! [`ScanAgentBackend`], and leaves every decision about the sheet to the
//! coordinator behind the tools.
use super::{
    classifier::{iso_day, wait_for_turn, HubSessionSlot, TurnFailure, TurnOutput},
    fleet_pool::WorkerFailure,
    templates::{clip_bytes, neutralize_fences},
    tools::ToolDispatcher,
    ScanEnvelope,
};
use makepad_ai_hub::local_llm::ToolSpec;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

pub const MAX_TOOL_ROUNDS: usize = 6;
pub const MAX_TOOL_CALLS_PER_EMAIL: usize = 12;
pub const STAGE2_TURN_TIMEOUT_SECS: u64 = 120;
const STAGE2_MAX_TOKENS: u32 = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentToolCall {
    pub name: String,
    pub args: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentTurnOutcome {
    ToolCalls(Vec<AgentToolCall>),
    Finished { final_text: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentError {
    Transient(String),
    /// The node gave its GPU to its own desktop.
    GpuYielded(String),
    Unavailable(String),
    ToolsUnsupported(String),
    /// The turn ended in order without an answer (a full context, an
    /// empty completion): the email's failure, not the GPU's.
    MalformedOutput(String),
    Cancelled,
}

impl From<TurnFailure> for AgentError {
    fn from(failure: TurnFailure) -> Self {
        match failure {
            TurnFailure::Cancelled => AgentError::Cancelled,
            TurnFailure::Transient(why) => AgentError::Transient(why),
            TurnFailure::GpuYielded(why) => AgentError::GpuYielded(why),
            TurnFailure::Unavailable(why) => AgentError::Unavailable(why),
            TurnFailure::ToolsUnsupported(why) => AgentError::ToolsUnsupported(why),
            TurnFailure::Malformed(why) => AgentError::MalformedOutput(why),
        }
    }
}

/// The model side of Stage 2. In the app it is [`HubToolAgent`], one
/// persistent hub chat session; offline tests play scripted turns.
pub trait ScanAgentBackend: Send {
    /// Start on one email with a fresh history. Returns the first turn and
    /// a label of where it ran.
    fn begin_email(&mut self, model_id: &str, system_prompt: &str, tools: &[ToolSpec], initial_user_prompt: &str, cancel: &AtomicBool) -> Result<(AgentTurnOutcome, String), AgentError>;

    /// Answer the calls of the last turn, one result per call, in order.
    fn send_tool_results(&mut self, results: Vec<(String, bool)>, cancel: &AtomicBool) -> Result<AgentTurnOutcome, AgentError>;

    /// Drop the conversation (the job ended with calls unanswered).
    fn reset(&mut self);
}

/// The first user turn of one email's extraction.
pub fn stage2_user_prompt(env: &ScanEnvelope) -> String {
    let line = |text: &str, max: usize| clip_bytes(&neutralize_fences(text).split_whitespace().collect::<Vec<_>>().join(" "), max).to_owned();
    format!(
        "Process this email.\nmessage_id: {}\nDate: {}\nFrom: {}\nSubject: {}\nSnippet: {}\nStart with read_email_body.",
        env.msg_key,
        iso_day(env.date_unix),
        line(&env.from, 200),
        line(&env.subject, 240),
        line(&env.snippet, 300)
    )
}

/// How one email's extraction ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractionRun {
    /// What the model concluded. The coordinator still checks the sheet.
    pub matched: bool,
    pub reason: String,
    pub route_label: String,
    pub rounds: usize,
    pub tool_calls: usize,
}

fn worker_failure(error: AgentError) -> WorkerFailure {
    match error {
        AgentError::Transient(why) => WorkerFailure::Transient(why),
        AgentError::GpuYielded(why) => WorkerFailure::GpuYielded(why),
        AgentError::Unavailable(why) => WorkerFailure::ModelUnavailable(why),
        AgentError::ToolsUnsupported(why) => WorkerFailure::ToolsUnsupported(why),
        AgentError::MalformedOutput(why) => WorkerFailure::MalformedOutput(why),
        AgentError::Cancelled => WorkerFailure::Cancelled,
    }
}

/// Run the tool loop for one email: at most [`MAX_TOOL_ROUNDS`] model turns
/// with calls and [`MAX_TOOL_CALLS_PER_EMAIL`] calls. It ends when the
/// model calls `finish_email`, stops calling tools, or reaches a limit.
pub fn run_stage2_email(
    backend: &mut dyn ScanAgentBackend,
    model_id: &str,
    system_prompt: &str,
    tools: &[ToolSpec],
    initial_user_prompt: &str,
    dispatcher: &mut ToolDispatcher,
    cancel: &AtomicBool,
) -> Result<ExtractionRun, WorkerFailure> {
    let (mut outcome, route_label) = backend.begin_email(model_id, system_prompt, tools, initial_user_prompt, cancel).map_err(worker_failure)?;
    let (mut rounds, mut tool_calls) = (0, 0);
    let run = |matched: bool, reason: String, rounds, tool_calls| ExtractionRun { matched, reason, route_label: route_label.clone(), rounds, tool_calls };
    loop {
        let calls = match outcome {
            AgentTurnOutcome::ToolCalls(calls) if !calls.is_empty() => calls,
            AgentTurnOutcome::ToolCalls(_) | AgentTurnOutcome::Finished { .. } if tool_calls == 0 => {
                backend.reset();
                return Err(WorkerFailure::MalformedOutput("the model answered without using any tool".into()));
            }
            AgentTurnOutcome::ToolCalls(_) => return Ok(run(dispatcher.has_row(), "The model stopped without finish_email.".into(), rounds, tool_calls)),
            AgentTurnOutcome::Finished { final_text } => {
                // It read the mail and answered in words instead of finish_email.
                let said: String = final_text.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).take(240).collect();
                return Ok(run(dispatcher.has_row(), if said.is_empty() { "The model stopped without finish_email.".into() } else { said }, rounds, tool_calls));
            }
        };
        rounds += 1;
        let mut results = Vec::with_capacity(calls.len());
        for call in &calls {
            if cancel.load(Ordering::Relaxed) {
                backend.reset();
                return Err(WorkerFailure::Cancelled);
            }
            if tool_calls == MAX_TOOL_CALLS_PER_EMAIL || dispatcher.finished().is_some() {
                results.push(("Not run: the work on this email is over.".to_owned(), true));
                continue;
            }
            tool_calls += 1;
            results.push(dispatcher.dispatch(call));
            if let Some(error) = dispatcher.take_abort() {
                backend.reset();
                return Err(WorkerFailure::Mail(error));
            }
        }
        if let Some((matched, reason)) = dispatcher.finished().cloned() {
            // Its calls stay unanswered: the next email starts a fresh history.
            backend.reset();
            return Ok(run(matched, reason, rounds, tool_calls));
        }
        if rounds == MAX_TOOL_ROUNDS || tool_calls == MAX_TOOL_CALLS_PER_EMAIL {
            backend.reset();
            if dispatcher.has_row() {
                return Ok(run(true, "Recorded; the model did not call finish_email within its tool budget.".into(), rounds, tool_calls));
            }
            return Err(WorkerFailure::MalformedOutput(format!("no result after {rounds} tool rounds and {tool_calls} tool calls")));
        }
        outcome = backend.send_tool_results(results, cancel).map_err(worker_failure)?;
    }
}

/// Stage 2 on the AI Hub's local Qwen: one chat session per GPU worker,
/// kept across emails so that the hub's tool check runs once per session.
pub struct HubToolAgent {
    slot: HubSessionSlot,
    multi_gpu_active: Arc<AtomicBool>,
    turn_timeout: Duration,
}

impl HubToolAgent {
    pub fn new(pinned_base: Option<String>, multi_gpu_active: Arc<AtomicBool>) -> Self {
        Self { slot: HubSessionSlot::new(pinned_base), multi_gpu_active, turn_timeout: Duration::from_secs(STAGE2_TURN_TIMEOUT_SECS) }
    }

    fn finish_turn(&mut self, turn: Result<TurnOutput, TurnFailure>) -> Result<AgentTurnOutcome, AgentError> {
        match turn {
            Ok(output) if output.calls.is_empty() => Ok(AgentTurnOutcome::Finished { final_text: output.text }),
            Ok(output) => Ok(AgentTurnOutcome::ToolCalls(output.calls.into_iter().map(|(name, args)| AgentToolCall { name, args }).collect())),
            Err(failure) => {
                if !matches!(failure, TurnFailure::Cancelled) {
                    // The next email elects (or probes this node) again.
                    self.slot.drop_session();
                }
                Err(failure.into())
            }
        }
    }
}

impl ScanAgentBackend for HubToolAgent {
    fn begin_email(&mut self, model_id: &str, system_prompt: &str, tools: &[ToolSpec], initial_user_prompt: &str, cancel: &AtomicBool) -> Result<(AgentTurnOutcome, String), AgentError> {
        let session = self.slot.fresh(model_id, system_prompt, tools, STAGE2_MAX_TOKENS);
        session.send_user_turn(initial_user_prompt.to_owned());
        let turn = wait_for_turn(session, cancel, self.turn_timeout, &self.multi_gpu_active);
        let outcome = self.finish_turn(turn)?;
        Ok((outcome, self.slot.route_label()))
    }

    fn send_tool_results(&mut self, results: Vec<(String, bool)>, cancel: &AtomicBool) -> Result<AgentTurnOutcome, AgentError> {
        let Some(session) = self.slot.current() else {
            return Err(AgentError::Transient("the chat session ended".into()));
        };
        session.send_tool_results(results);
        let turn = wait_for_turn(session, cancel, self.turn_timeout, &self.multi_gpu_active);
        self.finish_turn(turn)
    }

    fn reset(&mut self) {
        if let Some(session) = self.slot.current() {
            session.reset_history();
        }
    }
}

/// A tool call from name and argument pairs.
#[cfg(test)]
pub(crate) fn call(name: &str, args: &[(&str, &str)]) -> AgentToolCall {
    AgentToolCall { name: name.to_owned(), args: args.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned())).collect() }
}

/// What a scripted model is asked.
#[cfg(test)]
pub enum MockTurn<'a> {
    Begin { system_prompt: &'a str, prompt: &'a str },
    Results(&'a [(String, bool)]),
}

/// A model played by a function, for offline tests.
#[cfg(test)]
pub struct MockToolAgent {
    #[allow(clippy::type_complexity)]
    step: Box<dyn FnMut(MockTurn, &AtomicBool) -> Result<AgentTurnOutcome, AgentError> + Send>,
    pub label: String,
}

#[cfg(test)]
impl MockToolAgent {
    /// `step` gets each turn and the cancel flag to watch while it waits.
    pub fn new(label: &str, step: impl FnMut(MockTurn, &AtomicBool) -> Result<AgentTurnOutcome, AgentError> + Send + 'static) -> Self {
        Self { step: Box::new(step), label: label.to_owned() }
    }
}

#[cfg(test)]
impl ScanAgentBackend for MockToolAgent {
    fn begin_email(&mut self, _model_id: &str, system_prompt: &str, tools: &[ToolSpec], initial_user_prompt: &str, cancel: &AtomicBool) -> Result<(AgentTurnOutcome, String), AgentError> {
        assert_eq!(tools.len(), 10, "the whole tool pack travels with every email");
        assert!(system_prompt.contains("<search_instructions>") && system_prompt.contains("ALWAYS end with finish_email"), "extraction always runs under the composed prompt");
        if cancel.load(Ordering::Relaxed) {
            return Err(AgentError::Cancelled);
        }
        (self.step)(MockTurn::Begin { system_prompt, prompt: initial_user_prompt }, cancel).map(|outcome| (outcome, self.label.clone()))
    }
    fn send_tool_results(&mut self, results: Vec<(String, bool)>, cancel: &AtomicBool) -> Result<AgentTurnOutcome, AgentError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(AgentError::Cancelled);
        }
        (self.step)(MockTurn::Results(&results), cancel)
    }
    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_scanner::{
        engine::testkit::{invoice_mail, list_mail, plain_mail, run_until_idle, Rig},
        rules::RuleField,
        templates::QueryTemplateId,
        ItemDisposition, ScanRunStatus,
    };
    use makepad_app_sheets::xlsx;

    #[test]
    fn end_to_end_three_stage_pdf_invoice_to_xlsx_pipeline() {
        let day = |iso: &str| makepad_civil_time::parse_iso(iso).unwrap() as i64 * 86_400;
        let mut mails = vec![
            invoice_mail("inv-a", "2023-05-14", "Hetzner Online GmbH", "INV-2023-0412", "100.00", "21.00", "121.00"),
            invoice_mail("inv-b", "2023-09-02", "Acme Hosting B.V.", "AH-77", "250.50", "52.61", "303.11"),
            plain_mail("lunch", "2023-03-03", "Alice <alice@company.example>", "Lunch on Friday?"),
            plain_mail("old-2021", "2021-06-01", "Bob <bob@company.example>", "Hello from 2021"),
            plain_mail("new-2024", "2024-02-01", "Bob <bob@company.example>", "Hello from 2024"),
            plain_mail("ship", "2023-07-07", "Shop <orders@shop.example>", "Your parcel is on its way"),
            plain_mail("note", "2023-08-08", "Carol <carol@company.example>", "Notes"),
        ];
        // An invoice of 31 December 2022, 23:30 UTC: inside the listing's day of cushion, outside the range.
        let mut edge = invoice_mail("inv-2022", "2022-12-31", "Old Vendor", "OV-1", "9.00", "0.00", "9.00");
        edge.env.date_unix = day("2022-12-31") + 23 * 3600 + 1800;
        mails.push(edge);
        // One newsletter lands in the first screening batch, the other three after it.
        for (i, date) in ["2023-01-05", "2023-01-20", "2023-02-05", "2023-06-05"].iter().enumerate() {
            mails.push(list_mail(&format!("news-{i}"), date, "rust-weekly.lists.example.org"));
        }
        assert_eq!(mails.len(), 12);
        let rig = Rig::new("ai-scan-e2e", mails);
        let mut scanner = rig.scanner(1);
        let id = rig.create(&mut scanner, QueryTemplateId::Custom, "all of 2023", true);
        run_until_idle(&mut scanner);
        let summary = &rig.mailboxes(&mut scanner)[0];
        assert_eq!((summary.status, summary.status_detail.as_str()), (ScanRunStatus::Completed, ""));

        // The listing was pruned on the server, a day wide on each side.
        let calls = rig.mail.calls();
        assert!(!calls.list_q.is_empty() && calls.list_q.iter().all(|q| q.as_deref() == Some("after:1672444800 before:1704153600")), "{:?}", calls.list_q);
        let progress = &summary.progress;
        assert_eq!((progress.enumerated, progress.enum_done, progress.total_display()), (10, true, (9, false)), "2021 and 2024 were never listed");
        // The boundary invoice is out of range without a single model call.
        let item = |scanner: &mut crate::ai_scanner::engine::ThreeStageScanner, key: &str| scanner.store_mut().item(&id, key).unwrap().unwrap();
        assert_eq!(item(&mut scanner, "inv-2022").disposition, ItemDisposition::OutOfRange);
        let screened = rig.screened();
        assert!(!screened.contains(&"inv-2022".to_owned()));
        // Screening the first newsletter taught a List-Id rule; the other three cost no model call.
        let rules = scanner.store_mut().list_rules_for_mailbox(&id, true).unwrap();
        assert_eq!((rules.len(), rules[0].field, rules[0].pattern.as_str(), rules[0].skipped_count), (1, RuleField::ListId, r"rust-weekly\.lists\.example\.org", 3));
        assert_eq!(screened.iter().filter(|key| key.starts_with("news-")).count(), 1, "{screened:?}");
        assert_eq!((progress.skipped_by_rule, progress.not_matched, progress.matched, progress.out_of_range, progress.errors), (3, 4, 2, 1, 0));
        // Extraction read each invoice and its PDF, set the headers once, and wrote the rows and a total.
        let agent_log = rig.agent_log();
        assert_eq!(agent_log["inv-b"], ["read_email_body", "read_pdf_attachment", "sheet_set_headers", "sheet_append_row", "sheet_write_cell", "sheet_write_cell", "finish_email"], "newest first");
        assert_eq!(agent_log["inv-a"], ["read_email_body", "read_pdf_attachment", "sheet_append_row", "finish_email"]);
        assert_eq!((agent_log.len(), calls.full.len(), calls.attachments.len()), (2, 2, 2), "only what screening kept is read in full");

        // The file on disk, as any spreadsheet program reads it.
        let path = summary.config.xlsx_path.clone();
        assert!(path.starts_with(rig.dir.path().join("mailboxes")) && path.extension().is_some_and(|ext| ext == "xlsx"));
        let (workbook, _) = xlsx::load_workbook(&path).unwrap();
        let sheet = &workbook.sheets[0];
        let row = |r: usize| (0..9).map(|c| sheet.display((r, c))).collect::<Vec<_>>();
        assert_eq!(row(0), ["Date", "Vendor", "Invoice #", "Subtotal", "VAT", "Total", "Currency", "Email", "Attachment"]);
        assert_eq!(row(1), ["2023-09-02", "Acme Hosting B.V.", "AH-77", "250.50", "52.61", "303.11", "EUR", "Open email", "AH-77.pdf"]);
        assert_eq!(row(2), ["2023-05-14", "Hetzner Online GmbH", "INV-2023-0412", "100.00", "21.00", "121.00", "EUR", "Open email", "INV-2023-0412.pdf"]);
        assert_eq!((sheet.input((3, 0)), sheet.input((3, 5)), sheet.display((3, 5))), ("TOTAL", "=SUM(F2:F3)", "424.11".to_owned()), "the model's total grew with the second row");
        assert_eq!(sheet.hyperlink((1, 7)).unwrap().target, "https://mail.google.com/mail/u/0/#all/inv-b");
        let attachment = &sheet.hyperlink((2, 8)).unwrap().target;
        assert!(attachment.starts_with("file:///") && attachment.ends_with("-INV-2023-0412.pdf"), "{attachment}");
        let links = workbook.sheet_by_name("_MailLinks").unwrap();
        assert!(links.hidden && links.display((0, 2)) == format!("mailbox_id={id}") && links.display((0, 3)) == "date_from=2023-01-01");
        assert_eq!((1..4).map(|c| links.display((2, c))).collect::<Vec<_>>(), ["inv-b", "thread-inv-b", "att-0"]);
        assert_eq!((links.display((3, 0)), links.display((3, 1)), links.display((3, 7))), ("3".to_owned(), "inv-a".to_owned(), "an invoice with a PDF".to_owned()));
        assert!(std::path::Path::new(&links.display((3, 5))).is_file(), "the row points at the cached PDF");
        // The UI got the same workbook as plain data, with its links.
        let (sent, sent_links) = rig.last_workbook().unwrap();
        assert_eq!((sent.sheets.len(), sent_links.len(), sent_links[1].msg_key.as_str(), sent_links[1].row_1based), (2, 2, "inv-a", 3));
        assert_eq!(scanner.store_mut().get_mailbox(&id).unwrap().unwrap().extracted_rows, 2);
    }

    #[test]
    fn tool_unsupported_and_max_rounds_fail_safely() {
        // A node whose model fails the hub's tool check: nothing is marked a non-match.
        let rig = Rig::new("ai-scan-unsupported", vec![invoice_mail("inv-a", "2023-05-14", "Hetzner Online GmbH", "INV-1", "100.00", "21.00", "121.00")]);
        rig.set_agent(|_| MockToolAgent::new("gpu-0", |_, _| Err(AgentError::ToolsUnsupported("qwen3.8-9b did not pass the tool check: no tool call".into()))));
        let mut scanner = rig.scanner(1);
        let id = rig.create(&mut scanner, QueryTemplateId::Invoices, "all of 2023", true);
        run_until_idle(&mut scanner);
        let summary = &rig.mailboxes(&mut scanner)[0];
        assert_eq!(summary.status, ScanRunStatus::Paused);
        assert!(summary.status_detail.contains("tool check") && summary.status_detail.contains("qwen3.8-27b"), "{}", summary.status_detail);
        assert_eq!((summary.progress.need_extract, summary.progress.not_matched, summary.progress.errors), (1, 0, 0), "the invoice still waits for a model that can use tools");

        // A model that never finishes: six rounds, then the email is retried and at last set aside.
        let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = rounds.clone();
        rig.set_agent(move |_| {
            let counter = counter.clone();
            MockToolAgent::new("gpu-0", move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                Ok(AgentTurnOutcome::ToolCalls(vec![call("sheet_summary", &[])]))
            })
        });
        drop(scanner);
        let mut scanner = rig.scanner(1);
        scanner.handle_request(crate::ai_scanner::AiScanRequest::StartOrContinue { mailbox_id: id.clone() });
        run_until_idle(&mut scanner);
        let summary = &rig.mailboxes(&mut scanner)[0];
        assert_eq!((summary.status, summary.progress.errors, summary.progress.need_extract, summary.progress.matched), (ScanRunStatus::Completed, 1, 0, 0));
        assert_eq!(rounds.load(Ordering::Relaxed), MAX_TOOL_ROUNDS * crate::ai_scanner::fleet_pool::MAX_EMAIL_ATTEMPTS as usize, "each try stops after six rounds");
        let item = scanner.store_mut().item(&id, "inv-a").unwrap().unwrap();
        assert!(item.disposition == ItemDisposition::Error && item.reason.contains("6 tool rounds"), "{item:?}");

        // The call budget holds within one turn too, and a model that only talks is not a result.
        let mail = crate::ai_scanner::engine::testkit::MockMail::new(vec![plain_mail("m1", "2023-01-01", "a@b.example", "s")]);
        let dir = crate::gmail::testutil::TempDir::new("ai-scan-rounds");
        let cache = crate::attachment_cache::AttachmentCache::at_dir(dir.path().join("a"));
        struct Port(usize);
        impl crate::ai_scanner::tools::CoordPort for Port {
            fn call(&mut self, _: crate::ai_scanner::fleet_pool::CoordToolOp) -> (String, bool) {
                self.0 += 1;
                ("ok".into(), false)
            }
            fn envelope_fetched(&mut self, _: &ScanEnvelope) {}
        }
        let specs = crate::ai_scanner::tools::extractor_tool_specs();
        let system = crate::ai_scanner::templates::compose_stage2_system_prompt("", "q", Default::default(), &[], false);
        let cancel = AtomicBool::new(false);
        let env = crate::ai_scanner::engine::ScanMailSource::fetch_envelope(&mail, "m1").unwrap();
        let mut port = Port(0);
        let mut tools = ToolDispatcher::new(env.clone(), &mail, &cache, &mut port);
        let mut greedy = MockToolAgent::new("gpu-0", |_, _| Ok(AgentTurnOutcome::ToolCalls((0..20).map(|_| call("sheet_summary", &[])).collect())));
        let failure = run_stage2_email(&mut greedy, "m", &system, &specs, &stage2_user_prompt(&env), &mut tools, &cancel).unwrap_err();
        assert_eq!(failure, WorkerFailure::MalformedOutput("no result after 1 tool rounds and 12 tool calls".into()));
        drop(tools);
        assert_eq!(port.0, MAX_TOOL_CALLS_PER_EMAIL);
        let mut tools = ToolDispatcher::new(env.clone(), &mail, &cache, &mut port);
        let mut talker = MockToolAgent::new("gpu-0", |_, _| Ok(AgentTurnOutcome::Finished { final_text: "This is not an invoice.".into() }));
        assert!(matches!(run_stage2_email(&mut talker, "m", &system, &specs, &stage2_user_prompt(&env), &mut tools, &cancel), Err(WorkerFailure::MalformedOutput(_))));
        // Reading first and then answering in words is a "no", with the model's words as the reason.
        let mut step = 0;
        let mut reader = MockToolAgent::new("gpu-0", move |_, _| {
            step += 1;
            Ok(if step == 1 { AgentTurnOutcome::ToolCalls(vec![call("read_email_body", &[("message_id", "m1")])]) } else { AgentTurnOutcome::Finished { final_text: "Not an\ninvoice.".into() } })
        });
        let run = run_stage2_email(&mut reader, "m", &system, &specs, &stage2_user_prompt(&env), &mut tools, &cancel).unwrap();
        assert_eq!((run.matched, run.reason.as_str(), run.rounds, run.tool_calls, run.route_label.as_str()), (false, "Not an invoice.", 1, 1, "gpu-0"));
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(run_stage2_email(&mut reader, "m", &system, &specs, &stage2_user_prompt(&env), &mut tools, &cancel), Err(WorkerFailure::Cancelled));
    }
}
