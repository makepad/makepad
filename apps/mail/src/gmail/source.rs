//! Gmail as a mail source: a capped backfill of the newest messages, then
//! incremental sync from the history position kept in the cursor.
use super::{
    client::GmailClient,
    encoding::base64url_encode_nopad,
    parse::{self, has_unknown_labels, is_system_label_id, resolve_labels, HistoryEvent, LabelMap},
    GmailError,
};
use crate::source::*;
use makepad_strict_json::{obj, parse as parse_json, Value};
use makepad_widgets::makepad_platform::thread::{Class, TaskHandle, TaskPool};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// Messages listed by the first sync; "Load older" adds this many again.
pub const INITIAL_BACKFILL_CAP: usize = 500;
/// The revision of a message's list metadata. Opening a message keeps it,
/// so a later listing of the same id reuses the cached row and its body.
pub const METADATA_REVISION: &str = "gmail-meta-2";
/// Reads in flight at once, whatever the size of the worker pool.
pub const MAX_CONCURRENT_READS: usize = 4;
pub const POLL_INTERVAL: Duration = Duration::from_secs(60);
const LABEL_REFRESH: Duration = Duration::from_secs(15 * 60);
/// A reader that meets an unknown label reloads the names at most this often.
const LABEL_RETRY: Duration = Duration::from_secs(60);

/// What the index keeps between syncs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncCursor {
    /// Where the next incremental sync starts.
    pub history_id: String,
    /// The position taken before the backfill began.
    pub baseline_history_id: String,
    /// The next older page, while the server has one.
    pub backfill_page_token: Option<String>,
    pub backfill_fetched: usize,
    pub backfill_cap: usize,
    pub backfill_done: bool,
}

impl SyncCursor {
    pub fn to_json(&self) -> String {
        obj(vec![
            ("version", Value::Int(1)),
            ("history_id", Value::Str(self.history_id.clone())),
            ("baseline_history_id", Value::Str(self.baseline_history_id.clone())),
            ("backfill_page_token", self.backfill_page_token.clone().map_or(Value::Null, Value::Str)),
            ("backfill_fetched", Value::Int(self.backfill_fetched as i64)),
            ("backfill_cap", Value::Int(self.backfill_cap as i64)),
            ("backfill_done", Value::Bool(self.backfill_done)),
        ])
        .to_json()
    }
    /// `None` for anything but a version 1 cursor: the sync then starts over.
    pub fn from_json(text: &str) -> Option<Self> {
        let value = parse_json(text.as_bytes()).ok()?;
        if value.get("version").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        let string = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        let count = |key: &str| value.get(key).and_then(Value::as_u64).map(|n| n as usize);
        Some(Self {
            history_id: string("history_id").filter(|id| !id.is_empty())?,
            baseline_history_id: string("baseline_history_id")?,
            backfill_page_token: string("backfill_page_token"),
            backfill_fetched: count("backfill_fetched")?,
            backfill_cap: count("backfill_cap")?,
            backfill_done: value.get("backfill_done").and_then(Value::as_bool)?,
        })
    }
}

/// What the source, its readers and its mutator share.
struct Shared {
    labels: Mutex<(Arc<LabelMap>, Option<Instant>)>,
    load_older: AtomicBool,
    has_more_older: AtomicBool,
}

impl Shared {
    fn labels(&self) -> Arc<LabelMap> {
        self.labels.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).0.clone()
    }
    /// Load the label names unless they were loaded within `max_age`.
    fn load_labels(&self, client: &GmailClient, max_age: Duration) -> Result<Arc<LabelMap>, GmailError> {
        let (map, loaded) = self.labels.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        if loaded.is_some_and(|at| at.elapsed() < max_age) {
            return Ok(map);
        }
        // The lock is not held over the request.
        let map = Arc::new(client.list_labels()?);
        *self.labels.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = (map.clone(), Some(Instant::now()));
        Ok(map)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    /// First sync: the profile's history position, then the labels.
    Init,
    /// The saved history position expired: start over, keeping cached rows.
    Resync,
    /// One page of message ids.
    Backfill,
    /// One page of changes, by its page token.
    History(Option<String>),
    Done,
}

struct Step {
    phase: Phase,
    cursor: Option<SyncCursor>,
    /// History events of the pages read so far in this sync.
    events: Vec<HistoryEvent>,
    cap: usize,
}

struct StepResult {
    phase: Phase,
    cursor: SyncCursor,
    events: Vec<HistoryEvent>,
    batch: SourceBatch,
}

/// One network step of a sync. Runs on a pool task so the index worker
/// keeps answering searches while Gmail is slow or backing off.
fn run_step(client: &GmailClient, shared: &Shared, step: Step) -> Result<StepResult, GmailError> {
    let mut batch = SourceBatch::default();
    match step.phase {
        Phase::Init | Phase::Resync => {
            // The position is taken before any listing, so nothing that
            // arrives during the backfill is missed.
            let profile = client.get_profile()?;
            shared.load_labels(client, Duration::ZERO)?;
            let cursor = SyncCursor {
                history_id: profile.history_id.clone(),
                baseline_history_id: profile.history_id,
                backfill_cap: step.cap,
                ..Default::default()
            };
            Ok(StepResult { phase: Phase::Backfill, cursor, events: Vec::new(), batch })
        }
        Phase::Backfill => {
            let mut cursor = step.cursor.ok_or_else(|| GmailError::Protocol("backfill without a cursor".into()))?;
            let (ids, next) = client.list_messages(cursor.backfill_page_token.as_deref())?;
            // Whole pages only: a page cut short would lose its tail for good.
            cursor.backfill_fetched += ids.len();
            cursor.backfill_page_token = next;
            cursor.backfill_done =
                cursor.backfill_fetched >= cursor.backfill_cap || cursor.backfill_page_token.is_none();
            batch.entries =
                ids.into_iter().map(|key| SourceEntry { key, revision: METADATA_REVISION.into() }).collect();
            let phase = if cursor.backfill_done { Phase::History(None) } else { Phase::Backfill };
            Ok(StepResult { phase, cursor, events: Vec::new(), batch })
        }
        Phase::History(page_token) => {
            let mut cursor = step.cursor.ok_or_else(|| GmailError::Protocol("history without a cursor".into()))?;
            shared.load_labels(client, LABEL_REFRESH)?;
            let page = client.list_history(&cursor.history_id, page_token.as_deref())?;
            let mut events = step.events;
            events.extend(page.events);
            if let Some(next) = page.next_page_token {
                return Ok(StepResult { phase: Phase::History(Some(next)), cursor, events, batch });
            }
            if let Some(id) = page.history_id {
                cursor.history_id = id;
            }
            coalesce(client, shared, events, &mut batch)?;
            Ok(StepResult { phase: Phase::Done, cursor, events: Vec::new(), batch })
        }
        Phase::Done => Err(GmailError::Protocol("no sync step to run".into())),
    }
}

struct LabelChange {
    id: String,
    add: Vec<String>,
    remove: Vec<String>,
    /// The message's labels after the last change, when known.
    current: Option<Vec<String>>,
}

/// Fold a sync's history into what the index has to do: new messages to
/// fetch, messages to drop, and label changes to apply in place.
fn coalesce(
    client: &GmailClient,
    shared: &Shared,
    events: Vec<HistoryEvent>,
    batch: &mut SourceBatch,
) -> Result<(), GmailError> {
    let mut added: Vec<String> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    let mut changes: Vec<LabelChange> = Vec::new();
    for event in events {
        match event {
            HistoryEvent::Added { id } => {
                removed.retain(|gone| *gone != id);
                if !added.contains(&id) {
                    added.push(id);
                }
            }
            HistoryEvent::Deleted { id } => {
                added.retain(|new| *new != id);
                changes.retain(|change| change.id != id);
                if !removed.contains(&id) {
                    removed.push(id);
                }
            }
            HistoryEvent::Labels { id, added: plus, removed: minus, current } => {
                let at = match changes.iter().position(|change| change.id == id) {
                    Some(at) => at,
                    None => {
                        changes.push(LabelChange { id, add: Vec::new(), remove: Vec::new(), current: None });
                        changes.len() - 1
                    }
                };
                let change = &mut changes[at];
                for label in &plus {
                    change.remove.retain(|have| have != label);
                    if !change.add.contains(label) {
                        change.add.push(label.clone());
                    }
                }
                for label in &minus {
                    change.add.retain(|have| have != label);
                    if !change.remove.contains(label) {
                        change.remove.push(label.clone());
                    }
                }
                change.current = match (current, change.current.take()) {
                    (Some(now), _) => Some(now),
                    // An event without the label list updates the last known one.
                    (None, Some(mut known)) => {
                        known.retain(|label| !minus.contains(label));
                        known.extend(plus.into_iter().filter(|label| !known.contains(label)).collect::<Vec<_>>());
                        Some(known)
                    }
                    (None, None) => None,
                };
            }
        }
    }
    batch.removed = removed;
    batch.entries = added.into_iter().map(|key| SourceEntry { key, revision: METADATA_REVISION.into() }).collect();
    let mut map = shared.labels();
    for change in changes {
        let system_only = change.add.iter().chain(&change.remove).all(|id| is_system_label_id(id))
            && !change.remove.iter().any(|id| matches!(id.as_str(), "TRASH" | "SPAM"));
        let current = match change.current {
            Some(current) => Some(current),
            // The index derives the place from system labels alone.
            None if system_only => None,
            // Rare: a user label changed and Gmail did not say what remains.
            None => match client.get_label_ids(&change.id) {
                Ok(ids) => Some(ids),
                Err(GmailError::NotFound) => continue,
                Err(error) => return Err(error),
            },
        };
        let flag = |id: &str| {
            if change.add.iter().any(|label| label == id) {
                Some(true)
            } else if change.remove.iter().any(|label| label == id) {
                Some(false)
            } else {
                None
            }
        };
        let mut delta = LabelDelta {
            key: change.id.clone(),
            unread: flag("UNREAD"),
            starred: flag("STARRED"),
            add_labels: change.add.clone(),
            remove_labels: change.remove.clone(),
            ..Default::default()
        };
        if let Some(current) = current {
            if has_unknown_labels(&current, &map) {
                map = shared.load_labels(client, LABEL_RETRY)?;
            }
            let resolved = resolve_labels(&current, &map);
            delta.current_ids = Some(current);
            delta.resolved_mailboxes = resolved.mailboxes;
            delta.resolved_labels = resolved.labels;
            delta.unread = Some(resolved.unread);
            delta.starred = Some(resolved.starred);
        }
        batch.label_updates.push(delta);
    }
    Ok(())
}

pub struct GmailSource {
    id: String,
    client: Arc<GmailClient>,
    shared: Arc<Shared>,
    cursor: Option<SyncCursor>,
    phase: Phase,
    events: Vec<HistoryEvent>,
    /// The first sync's cap, and how much "Load older" adds to it.
    initial_cap: usize,
    /// This sync already started over once.
    resynced: bool,
    pool: Option<TaskPool>,
    job: Option<TaskHandle<Result<StepResult, GmailError>>>,
}

impl GmailSource {
    pub fn new(client: Arc<GmailClient>) -> Self {
        Self::with_backfill_cap(client, INITIAL_BACKFILL_CAP)
    }
    /// The account's client, with its sign-in, quota and backoff, for whoever
    /// else reads this account (the AI scanner).
    pub fn client(&self) -> Arc<GmailClient> {
        self.client.clone()
    }
    pub fn with_backfill_cap(client: Arc<GmailClient>, initial_cap: usize) -> Self {
        Self {
            id: format!("gmail:{}", client.tokens().email().trim().to_lowercase()),
            client,
            shared: Arc::new(Shared {
                labels: Mutex::new((Arc::new(LabelMap::new()), None)),
                load_older: AtomicBool::new(false),
                has_more_older: AtomicBool::new(false),
            }),
            cursor: None,
            phase: Phase::Done,
            events: Vec::new(),
            initial_cap,
            resynced: false,
            pool: None,
            job: None,
        }
    }

    /// Take one finished step into the source's state and the batch it yields.
    fn apply(&mut self, result: Result<StepResult, GmailError>) -> SourceBatch {
        let mut batch = match result {
            Ok(done) => {
                self.shared.has_more_older.store(done.cursor.backfill_page_token.is_some(), Ordering::Release);
                let listing = self.phase == Phase::Backfill;
                self.phase = done.phase;
                self.events = done.events;
                let mut batch = done.batch;
                batch.before_history = listing && done.cursor.backfill_done;
                if listing && self.resynced {
                    batch.resync_page = Some(if !done.cursor.backfill_done { ResyncPage::More }
                        else if done.cursor.backfill_page_token.is_some() { ResyncPage::Capped }
                        else { ResyncPage::Exhausted });
                }
                if self.phase == Phase::Done {
                    // Only a sync that ran to its end moves the saved position.
                    batch.cursor = Some(done.cursor.to_json());
                }
                self.cursor = Some(done.cursor);
                batch
            }
            // Once per sync: a position that is refused again right after
            // a fresh one was taken ends the sync instead of looping.
            Err(GmailError::HistoryExpired) if !self.resynced => {
                makepad_widgets::log!("mail: Gmail's history position expired; listing the newest messages again");
                self.resynced = true;
                self.phase = Phase::Resync;
                self.events.clear();
                SourceBatch::default()
            }
            Err(error) => {
                self.phase = Phase::Done;
                self.events.clear();
                let notice = match &error {
                    GmailError::Cancelled => None,
                    GmailError::Unavailable(_) => Some("Gmail is unreachable. Mail will try again.".to_owned()),
                    other => Some(other.to_string()),
                };
                SourceBatch { notice, ..Default::default() }
            }
        };
        batch.complete = self.phase == Phase::Done;
        batch
    }
}

impl MailSource for GmailSource {
    fn id(&self) -> &str {
        &self.id
    }
    /// No request is made here: cached mail opens without the network.
    fn begin_sync(&mut self, cursor: Option<&str>) -> Result<(), String> {
        self.job = None;
        self.events.clear();
        self.resynced = false;
        self.cursor = cursor.and_then(SyncCursor::from_json);
        let load_older = self.shared.load_older.swap(false, Ordering::AcqRel);
        self.phase = match &mut self.cursor {
            None => Phase::Init,
            Some(cursor) => {
                if load_older && cursor.backfill_page_token.is_some() {
                    cursor.backfill_cap = cursor.backfill_fetched.max(cursor.backfill_cap) + self.initial_cap;
                    cursor.backfill_done = false;
                }
                self.shared.has_more_older.store(cursor.backfill_page_token.is_some(), Ordering::Release);
                if !cursor.backfill_done && cursor.backfill_page_token.is_some() {
                    Phase::Backfill
                } else {
                    Phase::History(None)
                }
            }
        };
        Ok(())
    }
    fn configure_workers(&mut self, pool: TaskPool) {
        self.pool = Some(pool);
    }
    fn next_batch(&mut self, _budget: usize) -> Result<SourceBatch, String> {
        if self.phase == Phase::Done || self.client.tokens().is_reauth_required() {
            self.phase = Phase::Done;
            self.job = None;
            return Ok(SourceBatch { complete: true, ..Default::default() });
        }
        if let Some(job) = &mut self.job {
            let Some(result) = job.try_take() else {
                return Ok(SourceBatch::default());
            };
            self.job = None;
            let result = result.unwrap_or_else(|_| Err(GmailError::Unavailable("the sync task stopped".into())));
            return Ok(self.apply(result));
        }
        let step = Step {
            phase: self.phase.clone(),
            cursor: self.cursor.clone(),
            events: std::mem::take(&mut self.events),
            cap: self.initial_cap,
        };
        let (client, shared) = (self.client.clone(), self.shared.clone());
        match &self.pool {
            Some(pool) => {
                self.job = Some(
                    pool.submit_named(Class::Visible, "mail-gmail-sync", move || run_step(&client, &shared, step))
                        .map_err(|error| error.to_string())?,
                );
                Ok(SourceBatch::default())
            }
            // Without a pool (tests) the step runs here.
            None => Ok(self.apply(run_step(&client, &shared, step))),
        }
    }
    fn metadata_revision(&self) -> Option<&str> {
        Some(METADATA_REVISION)
    }
    fn reader(&self) -> Arc<dyn MailReader> {
        Arc::new(GmailReader { client: self.client.clone(), shared: self.shared.clone() })
    }
    fn max_concurrent_reads(&self, _pool_workers: usize) -> usize {
        MAX_CONCURRENT_READS
    }
    fn poll_interval(&self) -> Duration {
        POLL_INTERVAL
    }
    fn mutator(&self) -> Option<Arc<dyn MailMutator>> {
        Some(Arc::new(GmailMutator { client: self.client.clone(), shared: self.shared.clone() }))
    }
    fn has_more_older(&self) -> bool {
        self.shared.has_more_older.load(Ordering::Acquire)
    }
    fn is_auth_required(&self) -> Option<String> {
        self.client.tokens().reauth_reason()
    }
}

struct GmailReader {
    client: Arc<GmailClient>,
    shared: Arc<Shared>,
}

impl GmailReader {
    /// Parse with the label names at hand; reload them once if the message
    /// carries a label made since.
    fn parsed(
        &self,
        json: &[u8],
        parse: fn(&[u8], &LabelMap) -> Result<MailMessage, String>,
    ) -> Result<MailMessage, String> {
        let message = parse(json, &self.shared.labels())?;
        if has_unknown_labels(&message.label_ids, &self.shared.labels()) {
            if let Ok(map) = self.shared.load_labels(&self.client, LABEL_RETRY) {
                return parse(json, &map);
            }
        }
        Ok(message)
    }
}

impl MailReader for GmailReader {
    fn read(&self, entry: &SourceEntry) -> Result<MailMessage, String> {
        let json = match self.client.get_list_message(&entry.key) {
            Ok(json) => json,
            // Deleted between the listing and this read.
            Err(GmailError::NotFound) => return Err(READ_GONE.into()),
            // An answer this client cannot take in is not worth asking for
            // again on every sync: keep a row that says so.
            Err(GmailError::Protocol(_)) => return Ok(unreadable()),
            Err(error) => return Err(error.to_string()),
        };
        Ok(self.parsed(&json, parse::parse_list_message).unwrap_or_else(|_| unreadable()))
    }
    fn read_labels(&self, key: &str) -> Result<Option<LabelDelta>, String> {
        let ids = match self.client.get_label_ids(key) {
            Ok(ids) => ids,
            Err(GmailError::NotFound) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let mut map = self.shared.labels();
        if has_unknown_labels(&ids, &map) {
            map = self.shared.load_labels(&self.client, LABEL_RETRY).map_err(|e| e.to_string())?;
        }
        let labels = resolve_labels(&ids, &map);
        Ok(Some(LabelDelta {
            key: key.to_owned(), current_ids: Some(ids), resolved_mailboxes: labels.mailboxes,
            resolved_labels: labels.labels, unread: Some(labels.unread), starred: Some(labels.starred),
            ..Default::default()
        }))
    }
    fn fetch_full(&self, entry: &SourceEntry) -> Result<MailMessage, String> {
        let json = self.client.get_full(&entry.key).map_err(|error| match error {
            GmailError::NotFound => READ_GONE.to_owned(),
            other => other.to_string(),
        })?;
        self.parsed(&json, parse::parse_full_message)
    }
    fn attachment_by_ref(&self, entry: &SourceEntry, att: &AttachmentRef, index: usize) -> Result<MailAttachment, String> {
        let bytes = if att.remote_id.is_empty() {
            // A small part Gmail sent along with the message itself.
            let json = self.client.get_full(&entry.key).map_err(|error| error.to_string())?;
            parse::parse_inline_attachment(&json, index)?.ok_or("Gmail has no data for this attachment")?
        } else {
            self.client.get_attachment(&entry.key, &att.remote_id).map_err(|error| error.to_string())?
        };
        Ok(MailAttachment { name: att.name.clone(), bytes })
    }
}

fn unreadable() -> MailMessage {
    MailMessage {
        subject: "(This message could not be read)".into(),
        mailboxes: vec!["All Mail".into()],
        incomplete: true,
        ..Default::default()
    }
}

struct GmailMutator {
    client: Arc<GmailClient>,
    shared: Arc<Shared>,
}

impl MailMutator for GmailMutator {
    fn modify(&self, key: &str, op: MailMutation) -> Result<(), String> {
        let result = match op {
            MailMutation::Trash => self.client.trash(key),
            op => {
                let (add, remove) = op.label_ids();
                self.client.modify(key, add, remove)
            }
        };
        result.map_err(|error| error.to_string())
    }
    fn send(&self, draft: &OutgoingMessage) -> Result<String, String> {
        let mut draft = draft.clone();
        if draft.from.trim().is_empty() {
            draft.from = self.client.tokens().email().to_owned();
        }
        let raw = crate::mime::build_rfc5322_message(&draft)?;
        self.client
            .send(&base64url_encode_nopad(&raw), draft.thread_id.as_deref())
            .map_err(|error| error.to_string())
    }
    fn request_load_older(&self) {
        self.shared.load_older.store(true, Ordering::Release);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::gmail::client::tests::{test_client, token_grant, API};
    use crate::gmail::testutil::{MockRequest, MockResponse, MockServer, TempDir};
    use crate::mail_index::{MailIndex, MessageSummary, PreparedMessage};
    use crate::mail_worker::{MailWorker, Reply, Request};

    /// A scripted mailbox behind the mock server.
    pub(crate) struct Mailbox {
        /// Newest first: (id, label ids).
        messages: Vec<(String, Vec<String>)>,
        history_id: u64,
        /// The answer to `history.list`.
        history: String,
        /// Positions before this one answer 404, as Gmail does after about a week.
        expired_before: u64,
        page_size: usize,
    }

    fn quoted(labels: &[String]) -> String {
        labels.iter().map(|label| format!("\"{label}\"")).collect::<Vec<_>>().join(",")
    }

    const HEADERS: &str = r#"{"name":"From","value":"Ann <ann@example.test>"},{"name":"To","value":"user@gmail.com"}"#;

    fn message_date(id: &str) -> i64 {
        1_733_300_000_000 - 1000 * id.trim_start_matches('m').parse::<i64>().unwrap_or(0)
    }

    fn metadata(id: &str, labels: &[String], attachments: bool) -> String {
        let parts = if attachments {
            format!(r#","mimeType":"multipart/mixed","parts":[{{"filename":"plan.pdf","mimeType":"application/pdf","body":{{"size":3,"attachmentId":"att-{id}"}}}}]"#)
        } else { String::new() };

        format!(
            r#"{{"id":"{id}","threadId":"t-{id}","labelIds":[{}],"snippet":"Snippet of {id}","internalDate":"{}",
            "payload":{{"headers":[{HEADERS},{{"name":"Subject","value":"Subject {id}"}},{{"name":"Message-ID","value":"<{id}@example.test>"}}]{parts}}}}}"#,
            quoted(labels), message_date(id)
        )
    }

    fn full(id: &str, labels: &[String]) -> String {
        let text = base64url_encode_nopad(format!("The zeppelin of {id} has landed.").as_bytes());
        format!(
            r#"{{"id":"{id}","threadId":"t-{id}","labelIds":[{}],"snippet":"Snippet of {id}","internalDate":"{}",
            "payload":{{"mimeType":"multipart/mixed","filename":"","headers":[{HEADERS},{{"name":"Subject","value":"Subject {id}"}},{{"name":"Message-ID","value":"<{id}@example.test>"}}],"body":{{"size":0}},"parts":[
              {{"mimeType":"text/plain","filename":"","body":{{"size":30,"data":"{text}"}}}},
              {{"mimeType":"application/pdf","filename":"plan.pdf","body":{{"attachmentId":"att-{id}","size":3}}}}]}}}}"#,
            quoted(labels), message_date(id)
        )
    }

    fn serve(mailbox: &Mutex<Mailbox>, request: &MockRequest) -> MockResponse {
        let mailbox = mailbox.lock().unwrap();
        let path = request.path().strip_prefix(API).unwrap_or(request.path()).to_owned();
        let not_found = || MockResponse::json(404, r#"{"error":{"code":404,"message":"Requested entity was not found."}}"#);
        match (request.method.as_str(), path.as_str()) {
            ("POST", "/token") => token_grant("at-2"),
            ("GET", "/profile") => MockResponse::json(
                200,
                &format!(r#"{{"emailAddress":"user@gmail.com","historyId":"{}"}}"#, mailbox.history_id),
            ),
            ("GET", "/labels") => MockResponse::json(
                200,
                r#"{"labels":[{"id":"INBOX","name":"INBOX","type":"system"},{"id":"Label_1","name":"Work/Plans","type":"user"}]}"#,
            ),
            ("GET", "/messages") => {
                // As at Gmail, a label keeps the list to the messages that carry it.
                let label = request.field("labelIds");
                let listed: Vec<&String> = mailbox
                    .messages
                    .iter()
                    .filter(|(_, labels)| !labels.iter().any(|id| matches!(id.as_str(), "TRASH" | "SPAM")))
                    .filter(|(_, labels)| label.as_ref().is_none_or(|label| labels.contains(label)))
                    .map(|(id, _)| id)
                    .collect();
                let start: usize = request.field("pageToken").and_then(|token| token.parse().ok()).unwrap_or(0);
                let end = (start + mailbox.page_size).min(listed.len());
                let ids: Vec<String> = listed[start.min(end)..end].iter().map(|id| format!(r#"{{"id":"{id}","threadId":"t-{id}"}}"#)).collect();
                let next = if end < listed.len() { format!(r#","nextPageToken":"{end}""#) } else { String::new() };
                MockResponse::json(200, &format!(r#"{{"messages":[{}]{next}}}"#, ids.join(",")))
            }
            ("GET", "/history") => {
                let start: u64 = request.field("startHistoryId").and_then(|id| id.parse().ok()).unwrap_or(0);
                if start < mailbox.expired_before { not_found() } else { MockResponse::json(200, &mailbox.history) }
            }
            ("GET", path) if path.contains("/attachments/") => MockResponse::json(200, r#"{"size":3,"data":"-__-"}"#),
            ("GET", path) if path.starts_with("/messages/") => {
                let id = &path["/messages/".len()..];
                match mailbox.messages.iter().find(|(have, _)| have == id) {
                    Some((_, labels)) if request.field("format").as_deref() == Some("minimal") =>
                        MockResponse::json(200, &format!(r#"{{"id":"{id}","labelIds":[{}]}}"#, quoted(labels))),
                    Some((_, labels)) if request.field("fields").is_some() => {
                        let fields = request.field("fields").unwrap();
                        assert!(fields.contains("parts(mimeType,filename,body(size,attachmentId)") && !fields.contains("data"));
                        MockResponse::json(200, &metadata(id, labels, true))
                    }
                    Some((_, labels)) if request.field("format").as_deref() == Some("full") => MockResponse::json(200, &full(id, labels)),
                    Some((_, labels)) => MockResponse::json(200, &metadata(id, labels, false)),
                    None => not_found(),
                }
            }
            ("POST", "/messages/send") => MockResponse::json(200, r#"{"id":"sent-1","threadId":"t-m001","labelIds":["SENT"]}"#),
            ("POST", "/messages/m003/modify") if request.body_text().contains("STARRED") =>
                MockResponse::json(200, "{}"),
            // m003 refuses read changes.
            ("POST", path) if path.starts_with("/messages/m003/") => {
                MockResponse::json(400, r#"{"error":{"code":400,"message":"Invalid label","errors":[{"reason":"invalidArgument"}]}}"#)
            }
            ("POST", path) if path.ends_with("/modify") || path.ends_with("/trash") => MockResponse::json(200, "{}"),
            _ => MockResponse::json(400, "{}"),
        }
    }

    pub(crate) fn mailbox(count: usize, page_size: usize) -> (Arc<Mutex<Mailbox>>, MockServer) {
        let state = Arc::new(Mutex::new(Mailbox {
            messages: (1..=count).map(|n| (format!("m{n:03}"), vec!["INBOX".to_owned(), "UNREAD".to_owned()])).collect(),
            history_id: 100,
            history: r#"{"historyId":"100"}"#.into(),
            expired_before: 0,
            page_size,
        }));
        let served = state.clone();
        (state, MockServer::start(move |request| serve(&served, request)))
    }

    /// One whole sync, the way the worker runs it but one read at a time:
    /// tombstones, label changes, reads of what is new, then the position.
    fn sync(source: &mut GmailSource, index: &mut MailIndex) -> (usize, Option<String>) {
        let cursor = index.load_cursor().unwrap();
        source.begin_sync(cursor.as_deref()).unwrap();
        let reader = source.reader();
        let (mut fetched, mut notice) = (0, None);
        let mut window = crate::mail_worker::ResyncWindow::default();
        loop {
            let batch = source.next_batch(64).unwrap();
            index.begin().unwrap();
            for key in &batch.removed {
                index.remove(key).unwrap();
            }
            for delta in &batch.label_updates {
                index.update_labels(delta).unwrap();
            }
            if let Some(page) = batch.resync_page { window.page(index, &batch.entries, page); }
            for entry in &batch.entries {
                if index.keys.get(&entry.key).is_some_and(|(_, revision)| *revision == entry.revision) {
                    continue;
                }
                index.upsert(&entry.key, &entry.revision, PreparedMessage::new(reader.read(entry).unwrap())).unwrap();
                fetched += 1;
            }
            if matches!(batch.resync_page, Some(ResyncPage::Capped | ResyncPage::Exhausted)) {
                for key in std::mem::take(&mut window).probes(index) {
                    match reader.read_labels(&key).unwrap() {
                        Some(delta) => { index.update_labels(&delta).unwrap(); }
                        None => index.remove(&key).unwrap(),
                    }
                }
            }
            if let Some(cursor) = &batch.cursor {
                index.save_cursor(cursor).unwrap();
            }
            index.commit().unwrap();
            notice = batch.notice.or(notice);
            if batch.complete {
                return (fetched, notice);
            }
        }
    }

    fn subjects(index: &mut MailIndex, query: &str) -> Vec<String> {
        let mut subjects: Vec<String> =
            index.search(query, usize::MAX, || false).unwrap().hits.iter().map(|hit| hit.subject.clone()).collect();
        subjects.sort();
        subjects
    }

    fn saved_cursor(index: &mut MailIndex) -> SyncCursor {
        SyncCursor::from_json(&index.load_cursor().unwrap().unwrap()).unwrap()
    }

    #[test]
    fn backfill_cap_incremental_history_and_404_recovery() {
        let (state, server) = mailbox(120, 25);
        let dir = TempDir::new("gmail-sync");
        let mut source = GmailSource::with_backfill_cap(test_client(&server.url, "at-1"), 50);
        let mut index = MailIndex::open(&dir.path().join("cache.sqlite3"), source.id()).unwrap();
        assert_eq!(source.id(), "gmail:user@gmail.com");
        let message_gets = || server.count("GET", &format!("{API}/messages/"));
        let list_pages = || server.count("GET", &format!("{API}/messages?"));

        // Phase 1: the newest 50 of 120, the position taken before the listing.
        assert_eq!(sync(&mut source, &mut index), (50, None));
        let order: Vec<String> = server.requests().iter().take(3).map(|r| r.path().to_owned()).collect();
        assert_eq!(order, [format!("{API}/profile"), format!("{API}/labels"), format!("{API}/messages")], "the position comes first");
        let first_list = server.requests().into_iter().find(|r| r.path().ends_with("/messages")).unwrap();
        assert_eq!(first_list.field("maxResults").as_deref(), Some("100"));
        assert_eq!(first_list.field("includeSpamTrash").as_deref(), Some("false"));
        assert_eq!((index.records.len(), list_pages(), message_gets()), (50, 2, 50), "two pages, one read each, nothing past the cap");
        assert!(index.keys.contains_key("m001") && index.keys.contains_key("m050") && !index.keys.contains_key("m051"));
        assert_eq!(
            saved_cursor(&mut index),
            SyncCursor {
                history_id: "100".into(),
                baseline_history_id: "100".into(),
                backfill_page_token: Some("50".into()),
                backfill_fetched: 50,
                backfill_cap: 50,
                backfill_done: true,
            }
        );
        assert!(source.has_more_older());
        assert_eq!(server.count("GET", &format!("{API}/history")), 1, "changes made during the backfill are picked up at once");
        assert_eq!(subjects(&mut index, "is:unread").len(), 50);
        assert_eq!((source.max_concurrent_reads(64), source.poll_interval()), (4, Duration::from_secs(60)));

        // Open m002, so that it has a full body to keep.
        let reader = source.reader();
        let opened_id = index.keys["m002"].0;
        let opened = reader.fetch_full(&SourceEntry { key: "m002".into(), revision: METADATA_REVISION.into() }).unwrap();
        index.begin().unwrap();
        index.update_full_body(opened_id, opened).unwrap();
        index.commit().unwrap();
        assert_eq!(subjects(&mut index, "zeppelin"), ["Subject m002"]);

        // Phase 2: one new message, one read, one starred under a user label, one deleted.
        {
            let mut mailbox = state.lock().unwrap();
            mailbox.messages.insert(0, ("m000".into(), vec!["INBOX".into(), "UNREAD".into()]));
            mailbox.messages.retain(|(id, _)| id != "m003");
            mailbox.history_id = 105;
            mailbox.history = r#"{"history":[
                {"id":"101","messagesAdded":[{"message":{"id":"m000","threadId":"t","labelIds":["INBOX","UNREAD"]}}]},
                {"id":"101","messagesAdded":[{"message":{"id":"m002"}}]},
                {"id":"102","labelsRemoved":[{"message":{"id":"m002","threadId":"t","labelIds":["INBOX"]},"labelIds":["UNREAD"]}]},
                {"id":"103","labelsAdded":[{"message":{"id":"m004","threadId":"t","labelIds":["INBOX","UNREAD","STARRED","Label_1"]},"labelIds":["STARRED","Label_1"]}]},
                {"id":"104","messagesDeleted":[{"message":{"id":"m003","threadId":"t"}}]},
                {"id":"105","labelsAdded":[{"message":{"id":"m999","threadId":"t","labelIds":["STARRED"]},"labelIds":["STARRED"]}]}
            ],"historyId":"105"}"#.into();
        }
        let (gets, pages) = (message_gets(), list_pages());
        assert_eq!(sync(&mut source, &mut index), (1, None), "only the new message is fetched");
        assert_eq!((message_gets() - gets, list_pages() - pages), (1, 0), "label changes cost no message request and nothing is listed again");
        let history = server.requests().into_iter().rev().find(|r| r.path().ends_with("/history")).unwrap();
        assert_eq!(history.field("startHistoryId").as_deref(), Some("100"));
        assert!(history.target.contains("historyTypes=messageAdded&historyTypes=messageDeleted&historyTypes=labelAdded&historyTypes=labelRemoved"));
        assert!(index.keys.contains_key("m000") && !index.keys.contains_key("m003"), "added and deleted");
        assert_eq!(index.records.len(), 50);
        assert_eq!(subjects(&mut index, "is:unread").len(), 49, "m002 read, m003 gone, m000 new");
        assert_eq!(subjects(&mut index, "is:starred"), ["Subject m004"]);
        assert_eq!(subjects(&mut index, "folder:\"Work / Plans\""), ["Subject m004"], "the user label is named");
        assert_eq!(subjects(&mut index, "zeppelin"), ["Subject m002"], "the full body survives a label change");
        assert!(index.is_body_fetched(opened_id));
        assert_eq!(saved_cursor(&mut index).history_id, "105");

        // A sync that fails leaves the saved position alone and says why.
        state.lock().unwrap().history = "not json".into();
        let (fetched, notice) = sync(&mut source, &mut index);
        assert!(fetched == 0 && notice.is_some(), "the failure reaches the status line");
        assert_eq!(saved_cursor(&mut index).history_id, "105");

        // Phase 3: the position expired. A bounded listing again; rows and full bodies stay.
        {
            let mut mailbox = state.lock().unwrap();
            mailbox.messages.insert(0, ("m-new".into(), vec!["INBOX".into()]));
            mailbox.history_id = 900;
            mailbox.expired_before = 500;
            mailbox.history = r#"{"historyId":"900"}"#.into();
        }
        let pages = list_pages();
        assert_eq!(sync(&mut source, &mut index), (1, None), "only the row the cache lacks is fetched");
        assert_eq!(list_pages() - pages, 2, "the cap holds for the new listing");
        let cursor = saved_cursor(&mut index);
        assert_eq!((cursor.history_id.as_str(), cursor.backfill_fetched, cursor.backfill_done), ("900", 50, true));
        assert_eq!(subjects(&mut index, "zeppelin"), ["Subject m002"], "cached full bodies are kept");
        assert!(index.keys.contains_key("m-new"));
        assert_eq!(index.records.len(), 51);

        // Load older: one more step of pages, then the history as usual.
        source.mutator().unwrap().request_load_older();
        assert_eq!(sync(&mut source, &mut index).0, 49, "the next 50 listed, one of them cached already");
        assert!(index.keys.contains_key("m099") && !index.keys.contains_key("m100"));
        let cursor = saved_cursor(&mut index);
        assert_eq!((cursor.backfill_cap, cursor.backfill_fetched, cursor.history_id.as_str()), (100, 100, "900"));
        assert!(source.has_more_older(), "m100 and older are still on the server");
        // History expires again while m002 is archived and starred, m004
        // is deleted, and m005 moves to Trash (absent from messages.list).
        {
            let mut mailbox = state.lock().unwrap();
            mailbox.messages.retain(|(id, _)| id != "m004");
            for (id, labels) in &mut mailbox.messages {
                match id.as_str() {
                    "m002" => *labels = vec!["STARRED".into(), "Label_1".into()],
                    "m005" => *labels = vec!["TRASH".into(), "Label_1".into()],
                    "m007" => *labels = vec!["SPAM".into(), "Label_1".into()],
                    _ => {}
                }
            }
            mailbox.expired_before = 999;
            mailbox.history_id = 1000;
            mailbox.history = r#"{"historyId":"1000"}"#.into();
        }
        drop(index);
        let mut cx = makepad_widgets::Cx::new(Box::new(|_, _| {}));
        let worker = MailWorker::spawn_source(&mut cx, Box::new(source), dir.path().join("cache.sqlite3")).unwrap();
        wait_for(&worker, "history recovery", |reply| matches!(reply, Reply::ScanDone(_)).then_some(()));
        assert_eq!(results(&worker, 1, "subject:m004").total, 0);
        assert_eq!(results(&worker, 2, "kind:trash").hits[0].subject, "Subject m005");
        let matches = results(&worker, 3, "folder:\"Work / Plans\" is:starred zeppelin");
        assert_eq!(matches.total, 1);
        let opened = &matches.hits[0];
        assert_eq!((opened.id, opened.subject.as_str(), opened.body_fetched), (opened_id, "Subject m002", true));
        assert_eq!(opened.label_ids, ["STARRED", "Label_1"]);
        assert_eq!(server.count("GET", &format!("{API}/messages/m080?format=minimal")), 0, "outside the window");
        // Gmail can omit the complete label set on a restore.
        {
            let mut mailbox = state.lock().unwrap();
            for (id, labels) in &mut mailbox.messages {
                if matches!(id.as_str(), "m005" | "m007") { *labels = vec!["Label_1".into()]; }
            }
            mailbox.history = r#"{"historyId":"1001","history":[{"labelsRemoved":[
                {"message":{"id":"m005"},"labelIds":["TRASH"]},{"message":{"id":"m007"},"labelIds":["SPAM"]}]}]}"#.into();
        }
        send(&worker, Request::Refresh);
        wait_for(&worker, "restored labels", |reply| matches!(reply, Reply::ScanDone(_)).then_some(()));
        let restored = results(&worker, 4, "folder:\"Work / Plans\" subject:m005");
        assert_eq!(restored.total, 1);
        assert_eq!(restored.hits[0].label_ids, ["Label_1"]);
        assert_eq!(results(&worker, 5, "folder:\"Work / Plans\" subject:m007").total, 1);
    }

    fn wait_for<T>(worker: &MailWorker, what: &str, mut pick: impl FnMut(Reply) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match worker.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Reply::Error(error)) => panic!("the worker failed while the test waited for {what}: {error}"),
                Ok(reply) => {
                    if let Some(found) = pick(reply) {
                        return found;
                    }
                }
                Err(_) => panic!("the worker sent no {what}"),
            }
        }
    }

    fn send(worker: &MailWorker, mut request: Request) {
        for _ in 0..5000 {
            match worker.send(request) {
                Ok(()) => return,
                Err(back) => request = back,
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the worker's queue stayed full");
    }

    fn results(worker: &MailWorker, generation: u64, query: &str) -> Arc<crate::mail_index::SearchPage> {
        worker.generation.store(generation, Ordering::Release);
        send(worker, Request::Search { generation, text: query.into(), limit: usize::MAX });
        wait_for(worker, "search results", |reply| match reply {
            Reply::Results { generation: got, page } if got == generation => Some(page),
            _ => None,
        })
    }

    /// Ask for a change; returns every state the list showed and how it ended.
    fn modify(worker: &MailWorker, id: u64, op: MailMutation) -> (Vec<Arc<MessageSummary>>, Result<(), String>) {
        send(worker, Request::Modify { id, op });
        let mut shown = Vec::new();
        let outcome = wait_for(worker, "answer to a change", |reply| match reply {
            Reply::MessageUpdated(summary) if summary.id == id => {
                shown.push(summary);
                None
            }
            Reply::ActionOk => Some(Ok(())),
            Reply::ActionError(error) => Some(Err(error)),
            _ => None,
        });
        (shown, outcome)
    }

    #[test]
    fn deleted_during_decode_stays_deleted() {
        use std::sync::mpsc;
        struct Delayed(Mutex<mpsc::Receiver<()>>);
        impl MailReader for Delayed {
            fn read(&self, _: &SourceEntry) -> Result<MailMessage, String> {
                self.0.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(MailMessage { subject: "Deleted during decoding".into(), ..Default::default() })
            }
        }
        struct Listing {
            listed: bool,
            reader: Arc<Delayed>,
            release: mpsc::Sender<()>,
        }
        impl MailSource for Listing {
            fn id(&self) -> &str { "delayed" }
            fn begin_sync(&mut self, _: Option<&str>) -> Result<(), String> { Ok(()) }
            fn reader(&self) -> Arc<dyn MailReader> { self.reader.clone() }
            fn next_batch(&mut self, _: usize) -> Result<SourceBatch, String> {
                if self.listed {
                    self.release.send(()).unwrap();
                    return Ok(SourceBatch { removed: vec!["gone".into()], complete: true, ..Default::default() });
                }
                self.listed = true;
                Ok(SourceBatch {
                    entries: vec![SourceEntry { key: "gone".into(), revision: "1".into() }],
                    ..Default::default()
                })
            }
        }
        let dir = TempDir::new("late-decode");
        let (release, rx) = mpsc::channel();
        let source = Listing { listed: false, reader: Arc::new(Delayed(Mutex::new(rx))), release };
        let mut cx = makepad_widgets::Cx::new(Box::new(|_, _| {}));
        let worker = MailWorker::spawn_source(&mut cx, Box::new(source), dir.path().join("index.sqlite3")).unwrap();
        wait_for(&worker, "scan", |reply| matches!(reply, Reply::ScanDone(_)).then_some(()));
        assert_eq!(results(&worker, 1, "").total, 0, "a late decode cannot resurrect the row");
    }

    #[test]
    fn lazy_full_fetch_attachment_and_mutations() {
        let (_state, server) = mailbox(3, 100);
        let dir = TempDir::new("gmail-worker");
        let mut cx = makepad_widgets::Cx::new(Box::new(|_, _| {}));
        let source = GmailSource::new(test_client(&server.url, "at-1"));
        let cache = dir.path().join("cache/gmail.sqlite3");
        let mut legacy = MailIndex::open(&cache, source.id()).unwrap();
        let old_json = metadata("m001", &["INBOX".into(), "UNREAD".into()], false);
        let old = parse::parse_metadata_message(old_json.as_bytes(), &LabelMap::new()).unwrap();
        legacy.upsert("m001", "gmail-meta-1", PreparedMessage::new(old)).unwrap();
        drop(legacy);
        let worker = MailWorker::spawn_source(&mut cx, Box::new(source), cache).unwrap();
        wait_for(&worker, "end of the first sync", |reply| matches!(reply, Reply::ScanDone(_)).then_some(()));
        let page = results(&worker, 1, "");
        assert_eq!(page.total, 3);
        let message = page.hits.iter().find(|hit| hit.subject == "Subject m001").unwrap().clone();
        let refused = page.hits.iter().find(|hit| hit.subject == "Subject m003").unwrap().id;
        assert!(message.unread && !message.body_fetched && message.has_attachment, "the envelope marks attachments");
        assert_eq!(message.attachments, ["plan.pdf"]);
        assert_eq!(results(&worker, 2, "has:attachment").total, 3, "the smart mailbox works before opening");
        assert_eq!((message.preview.as_str(), message.thread_id.as_str()), ("Snippet of m001", "t-m001"));
        assert_eq!(results(&worker, 2, "zeppelin").total, 0, "the body is not known yet");
        let full_gets = || server.count("GET", &format!("{API}/messages/m001?format=full"));
        assert_eq!(full_gets(), 0, "nothing is fetched in full before it is opened");

        // Opening the message shows the snippet at once, then the whole text.
        send(&worker, Request::Read(message.id));
        let mut bodies = Vec::new();
        let updated = wait_for(&worker, "full message", |reply| match reply {
            Reply::Body { id, text } if id == message.id => {
                bodies.push(text);
                None
            }
            Reply::MessageUpdated(summary) if summary.id == message.id => Some(summary),
            _ => None,
        });
        let full_text = wait_for(&worker, "full body", |reply| match reply {
            Reply::Body { id, text } if id == message.id => Some(text),
            _ => None,
        });
        assert!(bodies.first().is_some_and(|text| text.contains("Snippet of m001")), "the cached snippet shows first");
        assert!(full_text.contains("The zeppelin of m001 has landed."), "{full_text}");
        assert!(updated.body_fetched && updated.unread, "the text arrived; the flags are the list's own");
        assert_eq!(updated.attachments, ["plan.pdf"]);
        assert_eq!((updated.attachment_refs[0].remote_id.as_str(), updated.attachment_refs[0].size_bytes), ("att-m001", 3));
        let found = results(&worker, 3, "zeppelin");
        assert_eq!(found.hits.iter().map(|hit| hit.subject.as_str()).collect::<Vec<_>>(), ["Subject m001"], "the body is searchable");
        send(&worker, Request::Read(message.id));
        wait_for(&worker, "cached body", |reply| matches!(reply, Reply::Body { id, .. } if id == message.id).then_some(()));
        assert_eq!(full_gets(), 1, "the second opening is served from the cache");

        // The attachment is fetched on the click and written for the system to open.
        let attachment_gets = || server.count("GET", &format!("{API}/messages/m001/attachments/att-m001"));
        assert_eq!(attachment_gets(), 0);
        send(&worker, Request::Attachment { id: message.id, index: 0 });
        let path = wait_for(&worker, "attachment", |reply| match reply {
            Reply::Attachment { path, .. } => Some(path),
            Reply::AttachmentError { message, .. } => panic!("{message}"),
            _ => None,
        });
        assert_eq!(std::fs::read(&path).unwrap(), [0xfb, 0xff, 0xfe]);
        assert_eq!(path.file_name().unwrap(), "plan.pdf");
        assert!(path.starts_with(crate::mail_worker::attachment_dir(&dir.path().join("cache/gmail.sqlite3"))));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            for parent in path.ancestors().skip(1).take(3) {
                assert_eq!(parent.metadata().unwrap().permissions().mode() & 0o777, 0o700);
            }
        }
        #[cfg(target_os = "macos")]
        {
            use std::{ffi::{c_char, c_void, CString}, os::unix::ffi::OsStrExt};
            extern "C" { fn getxattr(path: *const c_char, name: *const c_char, value: *mut c_void,
                                    size: usize, position: u32, options: i32) -> isize; }
            let name = CString::new(path.as_os_str().as_bytes()).unwrap();
            let mut value = [0u8; 128];
            let n = unsafe { getxattr(name.as_ptr(), c"com.apple.quarantine".as_ptr(), value.as_mut_ptr().cast(), value.len(), 0, 0) };
            assert!(n > 0 && value.starts_with(b"0083;"), "the document carries download quarantine");
        }
        #[cfg(windows)]
        {
            let mut stream = path.as_os_str().to_owned();
            stream.push(":Zone.Identifier");
            assert!(std::fs::read_to_string(stream).unwrap().contains("ZoneId=3"));
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(attachment_gets(), 1);

        // Mark read, star, archive, trash: the list changes at once and Gmail is told.
        let last = |(shown, outcome): (Vec<Arc<MessageSummary>>, Result<(), String>)| {
            outcome.unwrap();
            shown.last().cloned().expect("the list changes before Gmail answers")
        };
        assert!(!last(modify(&worker, message.id, MailMutation::SetUnread(false))).unread);
        assert!(last(modify(&worker, message.id, MailMutation::SetStarred(true))).starred);
        let archived = last(modify(&worker, message.id, MailMutation::Archive));
        assert_eq!((archived.mailboxes.clone(), archived.label_ids.clone()), (vec!["All Mail".to_string()], vec!["STARRED".to_string()]));
        let trashed = last(modify(&worker, message.id, MailMutation::Trash));
        assert_eq!(trashed.mailboxes, ["Trash"]);
        let posts: Vec<(String, String)> = server
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path().contains("/messages/m001/"))
            .map(|r| (r.path()[API.len()..].to_owned(), r.body_text()))
            .collect();
        let expected = [
            ("/messages/m001/modify", r#"{"addLabelIds":[],"removeLabelIds":["UNREAD"]}"#),
            ("/messages/m001/modify", r#"{"addLabelIds":["STARRED"],"removeLabelIds":[]}"#),
            ("/messages/m001/modify", r#"{"addLabelIds":[],"removeLabelIds":["INBOX"]}"#),
            ("/messages/m001/trash", "{}"),
        ];
        assert_eq!(posts.iter().map(|(path, body)| (path.as_str(), body.as_str())).collect::<Vec<_>>(), expected);
        // A change the server refuses is taken back in the list.
        let (shown, outcome) = modify(&worker, refused, MailMutation::SetUnread(false));
        assert!(outcome.is_err_and(|error| error.contains("Invalid label")));
        assert_eq!(shown.iter().map(|row| row.unread).collect::<Vec<_>>(), [false, true], "optimistic, then reverted");
        // A failed mark-read and a successful star on the same row. The second
        // optimistic snapshot must follow the first rollback.
        send(&worker, Request::Modify { id: refused, op: MailMutation::SetUnread(false) });
        send(&worker, Request::Modify { id: refused, op: MailMutation::SetStarred(true) });
        let mut flags = Vec::new();
        let mut outcomes = Vec::new();
        wait_for(&worker, "both changes", |reply| {
            match reply {
                Reply::MessageUpdated(row) if row.id == refused => flags.push((row.unread, row.starred)),
                Reply::ActionError(_) => outcomes.push(false),
                Reply::ActionOk => outcomes.push(true),
                _ => {}
            }
            (outcomes.len() == 2).then_some(())
        });
        assert_eq!(outcomes, [false, true]);
        assert_eq!(flags, [(false, false), (true, false), (true, true)]);
        let page = results(&worker, 4, "zeppelin");
        assert_eq!(page.hits.iter().map(|hit| (hit.mailboxes.join("/"), hit.unread)).collect::<Vec<_>>(), [("Trash".to_string(), false)], "the text and every change are in the cache");

        // A reply goes out as RFC 5322 in unpadded base64url, on its conversation.
        let message = Box::new(OutgoingMessage {
            to: "ann@example.test".into(),
            subject: "Re: Subject m001".into(),
            body_plain: "Thanks, Ann.".into(),
            thread_id: Some("t-m001".into()),
            in_reply_to: Some("<m001@example.test>".into()),
            references: Some("<m001@example.test>".into()),
            ..Default::default()
        });
        send(&worker, Request::Send { draft_id: Some("draft-1".into()), message });
        let sent = wait_for(&worker, "answer to the send", |reply| match reply {
            Reply::Sent { draft_id, key } => Some((draft_id, key)),
            Reply::SendError { message, .. } => panic!("{message}"),
            _ => None,
        });
        assert_eq!(sent, (Some("draft-1".to_owned()), "sent-1".to_owned()), "the answer names its draft");
        let sent = server.requests().into_iter().find(|r| r.path().ends_with("/messages/send")).unwrap();
        let body = makepad_strict_json::parse(&sent.body).unwrap();
        assert_eq!(body.get("threadId").and_then(Value::as_str), Some("t-m001"));
        let raw = body.get("raw").and_then(Value::as_str).unwrap();
        assert!(!raw.contains(['=', '+', '/']), "unpadded base64url");
        let mail = crate::mime::parse(&crate::gmail::encoding::base64url_decode(raw).unwrap()).unwrap();
        assert_eq!((mail.from.as_str(), mail.to.as_str(), mail.subject.as_str()), ("user@gmail.com", "ann@example.test", "Re: Subject m001"));
        assert_eq!(mail.body.trim(), "Thanks, Ann.");
        for request in server.requests() {
            assert_eq!(request.header("user-agent"), Some("MakepadMail/0.1"), "{} {}", request.method, request.target);
            assert_eq!(request.header("authorization"), Some("Bearer at-1"), "{} {}", request.method, request.target);
        }
        drop(worker);
    }
}
