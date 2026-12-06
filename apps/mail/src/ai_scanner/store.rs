//! The scanner's state on disk, one SQLite file per account: the virtual
//! mailboxes with their listing cursor, the envelope cache shared by all of
//! them, each mailbox's work queue, and the skip rules. Every write of more
//! than one row is one transaction, so a kill at any point leaves a queue
//! that resumes without losing or repeating a message.
use super::{
    date_range::ScanDateRange,
    now_unix,
    rules::{FastRule, RuleField, RuleOrigin, RuleSample, RuleScope, RuleState},
    templates::QueryTemplateId,
    ItemDisposition, ScanEnvelope, ScanProgress, ScanRunStatus, ScanScope, SmartMailboxConfig, SmartMailboxSummary, SmartMatchRow, MAX_RULE_SAMPLES,
};
use crate::source::{AttachmentRef, MailListHeaders};
use makepad_sqlite::{Connection, Value as Sql};
use makepad_strict_json::{obj, s as json_str, Value as Json};
use std::{path::Path, time::Duration};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ai_schema_meta_v1 (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS ai_mailboxes_v1 (
    id                    TEXT PRIMARY KEY,
    name                  TEXT NOT NULL,
    prompt                TEXT NOT NULL,
    scope                 TEXT NOT NULL,
    model_id              TEXT NOT NULL,
    use_shared_list_rules INTEGER NOT NULL,
    status                TEXT NOT NULL,
    status_detail         TEXT NOT NULL,
    quota_resume_unix     INTEGER NOT NULL,
    enum_page_token       TEXT NOT NULL,
    enum_done             INTEGER NOT NULL,
    server_total_estimate INTEGER NOT NULL,
    next_seq              INTEGER NOT NULL,
    priority_seq          INTEGER NOT NULL,
    created_at_unix       INTEGER NOT NULL,
    updated_at_unix       INTEGER NOT NULL,
    last_completed_unix   INTEGER NOT NULL,
    date_from             TEXT NOT NULL,
    date_to               TEXT NOT NULL,
    date_label            TEXT NOT NULL,
    xlsx_path             TEXT NOT NULL,
    extracted_rows        INTEGER NOT NULL,
    template_id           TEXT NOT NULL,
    system_prompt         TEXT NOT NULL,
    parallel_gpus         INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS scan_envelopes_v1 (
    msg_key          TEXT PRIMARY KEY,
    thread_id        TEXT NOT NULL,
    message_id       TEXT NOT NULL,
    date_unix        INTEGER NOT NULL,
    from_addr        TEXT NOT NULL,
    to_addr          TEXT NOT NULL,
    reply_to         TEXT NOT NULL,
    sender           TEXT NOT NULL,
    return_path      TEXT NOT NULL,
    list_id          TEXT NOT NULL,
    list_unsubscribe TEXT NOT NULL,
    precedence       TEXT NOT NULL,
    auto_submitted   TEXT NOT NULL,
    subject          TEXT NOT NULL,
    snippet          TEXT NOT NULL,
    label_ids_json   TEXT NOT NULL,
    attachments_json TEXT NOT NULL,
    body_text        TEXT NOT NULL,
    presentation     TEXT NOT NULL,
    body_fetched     INTEGER NOT NULL,
    fetched_at_unix  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS ai_scan_items_v1 (
    mailbox_id       TEXT NOT NULL,
    msg_key          TEXT NOT NULL,
    seq              INTEGER NOT NULL,
    disposition      TEXT NOT NULL,
    confidence_bp    INTEGER NOT NULL,
    reason           TEXT NOT NULL,
    rule_id          TEXT NOT NULL,
    attempts         INTEGER NOT NULL,
    updated_at_unix  INTEGER NOT NULL,
    PRIMARY KEY (mailbox_id, msg_key)
);
CREATE INDEX IF NOT EXISTS idx_ai_scan_items_queue ON ai_scan_items_v1 (mailbox_id, disposition, seq);
CREATE INDEX IF NOT EXISTS idx_ai_scan_items_rule ON ai_scan_items_v1 (mailbox_id, rule_id);
CREATE TABLE IF NOT EXISTS ai_fast_rules_v1 (
    id                TEXT PRIMARY KEY,
    scope             TEXT NOT NULL,
    mailbox_id        TEXT NOT NULL,
    field             TEXT NOT NULL,
    pattern           TEXT NOT NULL,
    reason            TEXT NOT NULL,
    origin            TEXT NOT NULL,
    state             TEXT NOT NULL,
    skipped_count     INTEGER NOT NULL,
    samples_json      TEXT NOT NULL,
    created_at_unix   INTEGER NOT NULL,
    UNIQUE(scope, mailbox_id, field, pattern)
);
CREATE INDEX IF NOT EXISTS idx_ai_fast_rules_lookup ON ai_fast_rules_v1 (mailbox_id, state);
INSERT OR IGNORE INTO ai_schema_meta_v1 (key, value) VALUES ('schema_version', '1');
";

const MAILBOX_COLUMNS: &str = "id, name, prompt, scope, model_id, use_shared_list_rules, status, status_detail, quota_resume_unix, enum_page_token, enum_done, \
     server_total_estimate, next_seq, priority_seq, last_completed_unix, date_from, date_to, date_label, xlsx_path, extracted_rows, template_id, system_prompt, parallel_gpus";
const ENVELOPE_COLUMNS: &str = "msg_key, thread_id, message_id, date_unix, from_addr, to_addr, reply_to, sender, return_path, list_id, list_unsubscribe, precedence, \
     auto_submitted, subject, snippet, label_ids_json, attachments_json, body_text, presentation, body_fetched";
const RULE_COLUMNS: &str = "id, scope, mailbox_id, field, pattern, reason, origin, state, skipped_count, samples_json, created_at_unix";

fn err(error: impl std::fmt::Display) -> String {
    format!("AI scan store: {error}")
}
fn text(row: &[Sql], index: usize) -> String {
    row.get(index).and_then(Sql::as_text).unwrap_or("").to_owned()
}
fn int(row: &[Sql], index: usize) -> i64 {
    row.get(index).and_then(Sql::as_integer).unwrap_or(0)
}

/// A mailbox with its listing cursor.
#[derive(Clone, Debug)]
pub struct MailboxRow {
    pub config: SmartMailboxConfig,
    pub status: ScanRunStatus,
    pub status_detail: String,
    pub quota_resume_unix: i64,
    pub enum_page_token: String,
    pub enum_done: bool,
    pub server_total_estimate: u64,
    pub extracted_rows: u64,
    pub last_completed_unix: i64,
}

/// The outcome of one queued message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemCommit {
    pub msg_key: String,
    pub disposition: ItemDisposition,
    /// 0..=10000
    pub confidence_bp: u32,
    pub reason: String,
    /// Set only for [`ItemDisposition::SkippedByRule`].
    pub rule_id: String,
}

impl ItemCommit {
    pub fn new(msg_key: &str, disposition: ItemDisposition, reason: &str) -> Self {
        Self { msg_key: msg_key.to_owned(), disposition, confidence_bp: 0, reason: reason.to_owned(), rule_id: String::new() }
    }
}

/// One queued message as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemRow {
    pub disposition: ItemDisposition,
    pub reason: String,
    pub rule_id: String,
    pub attempts: u32,
    pub seq: i64,
}

pub struct AiScannerStore {
    db: Connection,
}

impl AiScannerStore {
    /// Open (and create) the file, private to the person and kept out of backups.
    pub fn open(path: &Path) -> Result<Self, String> {
        // The folder is a real directory of this user's alone, whether it was there or not.
        crate::credentials::private_dir(path.parent().ok_or("Invalid AI scan store path")?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(path).map_err(err)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(err)?;
        }
        Self::with_connection(Connection::open(path, Duration::from_millis(500)).map_err(err)?)
    }
    pub fn open_memory() -> Result<Self, String> {
        Self::with_connection(Connection::open_memory().map_err(err)?)
    }
    fn with_connection(mut db: Connection) -> Result<Self, String> {
        db.execute_batch(SCHEMA).map_err(err)?;
        Ok(Self { db })
    }
    /// Delete the file and its sidecars (on Sign Out).
    pub fn remove_db(path: &Path) -> Result<(), String> {
        crate::mail_index::MailIndex::remove_cache(path)
    }

    fn transaction<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        self.db.execute("BEGIN IMMEDIATE", &[]).map_err(err)?;
        let result = work(self).and_then(|value| self.db.execute("COMMIT", &[]).map(|_| value).map_err(err));
        if result.is_err() {
            let _ = self.db.execute("ROLLBACK", &[]);
        }
        result
    }
    fn run(&mut self, sql: &str, params: &[Sql]) -> Result<u64, String> {
        self.db.execute(sql, params).map_err(err)
    }
    fn rows(&mut self, sql: &str, params: &[Sql]) -> Result<Vec<Vec<Sql>>, String> {
        Ok(self.db.query(sql, params).map_err(err)?.rows)
    }

    // --- mailboxes ---

    pub fn create_mailbox(&mut self, config: &SmartMailboxConfig) -> Result<(), String> {
        let now = now_unix();
        let (date_from, date_to) = config.date_range.to_iso_strings();
        self.run(
            "INSERT INTO ai_mailboxes_v1 (id, name, prompt, scope, model_id, use_shared_list_rules, status, status_detail, quota_resume_unix, enum_page_token, enum_done, \
             server_total_estimate, next_seq, priority_seq, created_at_unix, updated_at_unix, last_completed_unix, date_from, date_to, date_label, xlsx_path, extracted_rows, \
             template_id, system_prompt, parallel_gpus) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'idle', '', 0, '', 0, 0, 1, 0, ?7, ?7, 0, ?8, ?9, ?10, ?11, 0, ?12, ?13, ?14)",
            &[
                Sql::text(&config.id),
                Sql::text(&config.name),
                Sql::text(&config.prompt),
                Sql::text(config.scope.as_str()),
                Sql::text(&config.model_id),
                Sql::Integer(config.use_shared_list_rules as i64),
                Sql::Integer(now),
                Sql::text(date_from),
                Sql::text(date_to),
                Sql::text(&config.date_label),
                Sql::text(config.xlsx_path.to_string_lossy()),
                Sql::text(config.template_id.as_str()),
                Sql::text(&config.system_prompt),
                Sql::Integer(config.parallel_gpus as i64),
            ],
        )?;
        Ok(())
    }

    /// Store a changed definition. The queue, the cursor and the rows stay.
    pub fn update_mailbox(&mut self, config: &SmartMailboxConfig) -> Result<(), String> {
        let (date_from, date_to) = config.date_range.to_iso_strings();
        self.run(
            "UPDATE ai_mailboxes_v1 SET name = ?2, prompt = ?3, scope = ?4, model_id = ?5, use_shared_list_rules = ?6, date_from = ?7, date_to = ?8, date_label = ?9, \
             xlsx_path = ?10, template_id = ?11, system_prompt = ?12, parallel_gpus = ?13, updated_at_unix = ?14 WHERE id = ?1",
            &[
                Sql::text(&config.id),
                Sql::text(&config.name),
                Sql::text(&config.prompt),
                Sql::text(config.scope.as_str()),
                Sql::text(&config.model_id),
                Sql::Integer(config.use_shared_list_rules as i64),
                Sql::text(date_from),
                Sql::text(date_to),
                Sql::text(&config.date_label),
                Sql::text(config.xlsx_path.to_string_lossy()),
                Sql::text(config.template_id.as_str()),
                Sql::text(&config.system_prompt),
                Sql::Integer(config.parallel_gpus as i64),
                Sql::Integer(now_unix()),
            ],
        )?;
        Ok(())
    }

    pub fn delete_mailbox(&mut self, id: &str) -> Result<(), String> {
        self.transaction(|store| {
            store.run("DELETE FROM ai_scan_items_v1 WHERE mailbox_id = ?1", &[Sql::text(id)])?;
            store.run("DELETE FROM ai_fast_rules_v1 WHERE mailbox_id = ?1", &[Sql::text(id)])?;
            store.run("DELETE FROM ai_mailboxes_v1 WHERE id = ?1", &[Sql::text(id)])?;
            Ok(())
        })
    }

    fn mailbox_of(row: &[Sql]) -> MailboxRow {
        let date_range = ScanDateRange::from_iso_bounds(&text(row, 15), &text(row, 16)).unwrap_or(ScanDateRange::ALL_TIME);
        MailboxRow {
            config: SmartMailboxConfig {
                id: text(row, 0),
                name: text(row, 1),
                prompt: text(row, 2),
                scope: ScanScope::from_str_lossy(&text(row, 3)),
                model_id: text(row, 4),
                use_shared_list_rules: int(row, 5) != 0,
                date_range,
                date_label: text(row, 17),
                xlsx_path: text(row, 18).into(),
                template_id: QueryTemplateId::from_str_lossy(&text(row, 20)),
                system_prompt: text(row, 21),
                parallel_gpus: int(row, 22) != 0,
            },
            status: ScanRunStatus::from_str_lossy(&text(row, 6)),
            status_detail: text(row, 7),
            quota_resume_unix: int(row, 8),
            enum_page_token: text(row, 9),
            enum_done: int(row, 10) != 0,
            server_total_estimate: int(row, 11).max(0) as u64,
            extracted_rows: int(row, 19).max(0) as u64,
            last_completed_unix: int(row, 14),
        }
    }

    pub fn get_mailbox(&mut self, id: &str) -> Result<Option<MailboxRow>, String> {
        let rows = self.rows(&format!("SELECT {MAILBOX_COLUMNS} FROM ai_mailboxes_v1 WHERE id = ?1"), &[Sql::text(id)])?;
        Ok(rows.first().map(|row| Self::mailbox_of(row)))
    }

    pub fn list_mailbox_rows(&mut self) -> Result<Vec<MailboxRow>, String> {
        let rows = self.rows(&format!("SELECT {MAILBOX_COLUMNS} FROM ai_mailboxes_v1 ORDER BY created_at_unix, id"), &[])?;
        Ok(rows.iter().map(|row| Self::mailbox_of(row)).collect())
    }

    pub fn list_mailboxes(&mut self) -> Result<Vec<SmartMailboxSummary>, String> {
        let mut out = Vec::new();
        for row in self.list_mailbox_rows()? {
            let progress = self.progress(&row.config.id)?;
            out.push(SmartMailboxSummary { config: row.config, status: row.status, status_detail: row.status_detail, quota_resume_unix: row.quota_resume_unix, progress });
        }
        Ok(out)
    }

    pub fn set_mailbox_status(&mut self, id: &str, status: ScanRunStatus, detail: &str, quota_resume_unix: i64) -> Result<(), String> {
        let now = now_unix();
        let completed = if status == ScanRunStatus::Completed { ", last_completed_unix = ?5" } else { "" };
        self.run(
            &format!("UPDATE ai_mailboxes_v1 SET status = ?2, status_detail = ?3, quota_resume_unix = ?4, updated_at_unix = ?5{completed} WHERE id = ?1"),
            &[Sql::text(id), Sql::text(status.as_str()), Sql::text(detail), Sql::Integer(quota_resume_unix), Sql::Integer(now)],
        )?;
        Ok(())
    }

    pub fn set_server_total(&mut self, id: &str, total: u64) -> Result<(), String> {
        self.run("UPDATE ai_mailboxes_v1 SET server_total_estimate = ?2 WHERE id = ?1", &[Sql::text(id), Sql::Integer(total as i64)])?;
        Ok(())
    }

    pub fn set_extracted_rows(&mut self, id: &str, rows: u64) -> Result<(), String> {
        self.run("UPDATE ai_mailboxes_v1 SET extracted_rows = ?2, updated_at_unix = ?3 WHERE id = ?1", &[Sql::text(id), Sql::Integer(rows as i64), Sql::Integer(now_unix())])?;
        Ok(())
    }

    /// Start the listing over (a changed date range or scope): messages
    /// outside the old range are looked at again, everything else stays.
    pub fn reset_enumeration(&mut self, id: &str) -> Result<(), String> {
        self.transaction(|store| {
            store.run("UPDATE ai_mailboxes_v1 SET enum_page_token = '', enum_done = 0 WHERE id = ?1", &[Sql::text(id)])?;
            store.run("UPDATE ai_scan_items_v1 SET disposition = 'pending' WHERE mailbox_id = ?1 AND disposition = 'out_of_range'", &[Sql::text(id)])?;
            Ok(())
        })
    }

    // --- queue ---

    fn insert_item(&mut self, mailbox_id: &str, msg_key: &str, seq: i64, now: i64) -> Result<bool, String> {
        let inserted = self.run(
            "INSERT OR IGNORE INTO ai_scan_items_v1 (mailbox_id, msg_key, seq, disposition, confidence_bp, reason, rule_id, attempts, updated_at_unix) \
             VALUES (?1, ?2, ?3, 'pending', 0, '', '', 0, ?4)",
            &[Sql::text(mailbox_id), Sql::text(msg_key), Sql::Integer(seq), Sql::Integer(now)],
        )?;
        Ok(inserted > 0)
    }

    /// Queue one listed page and move the cursor past it, in one
    /// transaction. Returns how many ids were new.
    pub fn append_enumerated_ids(&mut self, mailbox_id: &str, ids: &[String], next_page_token: Option<&str>) -> Result<u64, String> {
        self.transaction(|store| {
            let rows = store.rows("SELECT next_seq FROM ai_mailboxes_v1 WHERE id = ?1", &[Sql::text(mailbox_id)])?;
            let mut next_seq = rows.first().map(|row| int(row, 0)).ok_or("The mailbox is gone")?;
            let (now, mut added) = (now_unix(), 0);
            for id in ids {
                if store.insert_item(mailbox_id, id, next_seq, now)? {
                    next_seq += 1;
                    added += 1;
                }
            }
            store.run(
                "UPDATE ai_mailboxes_v1 SET enum_page_token = ?2, enum_done = ?3, next_seq = ?4, updated_at_unix = ?5 WHERE id = ?1",
                &[Sql::text(mailbox_id), Sql::text(next_page_token.unwrap_or("")), Sql::Integer(next_page_token.is_none() as i64), Sql::Integer(next_seq), Sql::Integer(now)],
            )?;
            Ok(added)
        })
    }

    /// Queue newly arrived mail ahead of everything else, the newest first.
    /// Ids already queued are left alone. Returns how many were new.
    pub fn prepend_new_ids(&mut self, mailbox_id: &str, ids_newest_first: &[String]) -> Result<u64, String> {
        self.transaction(|store| {
            let rows = store.rows("SELECT priority_seq FROM ai_mailboxes_v1 WHERE id = ?1", &[Sql::text(mailbox_id)])?;
            let mut priority = rows.first().map(|row| int(row, 0)).ok_or("The mailbox is gone")?;
            let (now, mut added) = (now_unix(), 0);
            for id in ids_newest_first.iter().rev() {
                if store.insert_item(mailbox_id, id, priority - 1, now)? {
                    priority -= 1;
                    added += 1;
                }
            }
            store.run("UPDATE ai_mailboxes_v1 SET priority_seq = ?2, updated_at_unix = ?3 WHERE id = ?1", &[Sql::text(mailbox_id), Sql::Integer(priority), Sql::Integer(now)])?;
            Ok(added)
        })
    }

    fn next_with(&mut self, mailbox_id: &str, disposition: ItemDisposition, limit: usize) -> Result<Vec<String>, String> {
        let rows = self.rows(
            &format!("SELECT msg_key FROM ai_scan_items_v1 WHERE mailbox_id = ?1 AND disposition = ?2 ORDER BY seq LIMIT {limit}"),
            &[Sql::text(mailbox_id), Sql::text(disposition.as_str())],
        )?;
        Ok(rows.iter().map(|row| text(row, 0)).collect())
    }
    /// The next messages to screen, in queue order.
    pub fn next_pending(&mut self, mailbox_id: &str, limit: usize) -> Result<Vec<String>, String> {
        self.next_with(mailbox_id, ItemDisposition::Pending, limit)
    }
    /// The next messages to read and extract, in queue order.
    pub fn next_need_extract(&mut self, mailbox_id: &str, limit: usize) -> Result<Vec<String>, String> {
        self.next_with(mailbox_id, ItemDisposition::NeedExtract, limit)
    }

    pub fn item(&mut self, mailbox_id: &str, msg_key: &str) -> Result<Option<ItemRow>, String> {
        let rows = self.rows(
            "SELECT disposition, reason, rule_id, attempts, seq FROM ai_scan_items_v1 WHERE mailbox_id = ?1 AND msg_key = ?2",
            &[Sql::text(mailbox_id), Sql::text(msg_key)],
        )?;
        Ok(rows.first().map(|row| ItemRow {
            disposition: ItemDisposition::from_str_lossy(&text(row, 0)),
            reason: text(row, 1),
            rule_id: text(row, 2),
            attempts: int(row, 3).max(0) as u32,
            seq: int(row, 4),
        }))
    }

    fn write_item(&mut self, mailbox_id: &str, item: &ItemCommit, now: i64) -> Result<(), String> {
        self.run(
            "UPDATE ai_scan_items_v1 SET disposition = ?3, confidence_bp = ?4, reason = ?5, rule_id = ?6, updated_at_unix = ?7 WHERE mailbox_id = ?1 AND msg_key = ?2",
            &[
                Sql::text(mailbox_id),
                Sql::text(&item.msg_key),
                Sql::text(item.disposition.as_str()),
                Sql::Integer(item.confidence_bp.min(10_000) as i64),
                Sql::text(&item.reason),
                Sql::text(&item.rule_id),
                Sql::Integer(now),
            ],
        )?;
        Ok(())
    }

    /// Commit outcomes, newly accepted rules and what each rule skipped, all or nothing.
    pub fn record_decisions_and_rules(&mut self, mailbox_id: &str, items: &[ItemCommit], new_rules: &[FastRule], rule_hits: &[(String, RuleSample)]) -> Result<(), String> {
        if items.is_empty() && new_rules.is_empty() && rule_hits.is_empty() {
            return Ok(());
        }
        self.transaction(|store| {
            let now = now_unix();
            for rule in new_rules {
                store.insert_rule_row(rule)?;
            }
            for item in items {
                store.write_item(mailbox_id, item, now)?;
            }
            for (rule_id, sample) in rule_hits {
                store.count_rule_hit(rule_id, sample)?;
            }
            Ok(())
        })
    }

    /// Commit what Stage 2 decided for one message together with the row count of its sheet.
    pub fn commit_extraction(&mut self, mailbox_id: &str, item: &ItemCommit, extracted_rows: u64) -> Result<(), String> {
        self.transaction(|store| {
            let now = now_unix();
            store.write_item(mailbox_id, item, now)?;
            store.run("UPDATE ai_mailboxes_v1 SET extracted_rows = ?2, updated_at_unix = ?3 WHERE id = ?1", &[Sql::text(mailbox_id), Sql::Integer(extracted_rows as i64), Sql::Integer(now)])?;
            Ok(())
        })
    }

    /// Count one failed try of a message; returns its tries so far.
    pub fn bump_attempts(&mut self, mailbox_id: &str, msg_key: &str) -> Result<u32, String> {
        self.run("UPDATE ai_scan_items_v1 SET attempts = attempts + 1 WHERE mailbox_id = ?1 AND msg_key = ?2", &[Sql::text(mailbox_id), Sql::text(msg_key)])?;
        Ok(self.item(mailbox_id, msg_key)?.map_or(0, |item| item.attempts))
    }

    /// Put failed messages back in the queue with their tries cleared.
    pub fn requeue_errors(&mut self, mailbox_id: &str) -> Result<u64, String> {
        self.run(
            "UPDATE ai_scan_items_v1 SET disposition = 'pending', attempts = 0, reason = '' WHERE mailbox_id = ?1 AND disposition = 'error'",
            &[Sql::text(mailbox_id)],
        )
    }

    /// The counters of a mailbox, from indexed counts; never a scan of its queue.
    pub fn progress(&mut self, mailbox_id: &str) -> Result<ScanProgress, String> {
        let mut progress = ScanProgress::default();
        let Some(mailbox) = self.get_mailbox(mailbox_id)? else {
            return Ok(progress);
        };
        let rows = self.rows("SELECT disposition, COUNT(*) FROM ai_scan_items_v1 WHERE mailbox_id = ?1 GROUP BY disposition", &[Sql::text(mailbox_id)])?;
        for row in &rows {
            let count = int(row, 1).max(0) as u64;
            progress.enumerated += count;
            match ItemDisposition::from_str_lossy(&text(row, 0)) {
                ItemDisposition::Pending => {}
                ItemDisposition::NeedExtract => progress.need_extract = count,
                ItemDisposition::Matched => progress.matched = count,
                ItemDisposition::NotMatched => progress.not_matched = count,
                ItemDisposition::SkippedByRule => progress.skipped_by_rule = count,
                ItemDisposition::OutOfRange => progress.out_of_range = count,
                ItemDisposition::Gone => progress.gone = count,
                ItemDisposition::Error => progress.errors = count,
            }
        }
        progress.scanned = progress.matched + progress.not_matched + progress.skipped_by_rule + progress.gone;
        progress.server_total_estimate = mailbox.server_total_estimate;
        progress.enum_done = mailbox.enum_done;
        progress.extracted_rows = mailbox.extracted_rows;
        progress.active_rules = self.list_rules_for_mailbox(mailbox_id, mailbox.config.use_shared_list_rules)?.iter().filter(|rule| rule.state == RuleState::Enabled).count() as u64;
        Ok(progress)
    }

    /// How many messages still wait for screening.
    pub fn pending_count(&mut self, mailbox_id: &str) -> Result<u64, String> {
        let rows = self.rows("SELECT COUNT(*) FROM ai_scan_items_v1 WHERE mailbox_id = ?1 AND disposition = 'pending'", &[Sql::text(mailbox_id)])?;
        Ok(rows.first().map_or(0, |row| int(row, 0).max(0) as u64))
    }

    // --- envelopes ---

    fn envelope_of(row: &[Sql]) -> ScanEnvelope {
        let strings = |json: &str| -> Vec<String> {
            makepad_strict_json::parse(json.as_bytes()).ok().and_then(|value| value.as_arr().map(|items| items.iter().filter_map(Json::as_str).map(str::to_owned).collect())).unwrap_or_default()
        };
        let attachments = makepad_strict_json::parse(text(row, 16).as_bytes())
            .ok()
            .and_then(|value| {
                value.as_arr().map(|items| {
                    items
                        .iter()
                        .map(|item| {
                            let field = |key: &str| item.get(key).and_then(Json::as_str).unwrap_or("").to_owned();
                            AttachmentRef { name: field("name"), mime_type: field("mime_type"), size_bytes: item.get("size_bytes").and_then(Json::as_u64).unwrap_or(0), remote_id: field("remote_id") }
                        })
                        .collect()
                })
            })
            .unwrap_or_default();
        ScanEnvelope {
            msg_key: text(row, 0),
            thread_id: text(row, 1),
            message_id: text(row, 2),
            date_unix: int(row, 3),
            from: text(row, 4),
            to: text(row, 5),
            list_headers: MailListHeaders {
                reply_to: text(row, 6),
                sender: text(row, 7),
                return_path: text(row, 8),
                list_id: text(row, 9),
                list_unsubscribe: text(row, 10),
                precedence: text(row, 11),
                auto_submitted: text(row, 12),
            },
            subject: text(row, 13),
            snippet: text(row, 14),
            label_ids: strings(&text(row, 15)),
            attachments,
            body_text: text(row, 17),
            presentation: text(row, 18),
            body_fetched: int(row, 19) != 0,
        }
    }

    pub fn get_envelope(&mut self, msg_key: &str) -> Result<Option<ScanEnvelope>, String> {
        let rows = self.rows(&format!("SELECT {ENVELOPE_COLUMNS} FROM scan_envelopes_v1 WHERE msg_key = ?1"), &[Sql::text(msg_key)])?;
        Ok(rows.first().map(|row| Self::envelope_of(row)))
    }

    /// Cache an envelope. One read in full is never replaced by its metadata.
    pub fn upsert_envelope(&mut self, env: &ScanEnvelope) -> Result<(), String> {
        if !env.body_fetched {
            let rows = self.rows("SELECT body_fetched FROM scan_envelopes_v1 WHERE msg_key = ?1", &[Sql::text(&env.msg_key)])?;
            if rows.first().is_some_and(|row| int(row, 0) != 0) {
                return Ok(());
            }
        }
        let labels = Json::Arr(env.label_ids.iter().map(json_str).collect()).to_json();
        let attachments = Json::Arr(
            env.attachments
                .iter()
                .map(|att| obj(vec![("name", json_str(&att.name)), ("mime_type", json_str(&att.mime_type)), ("size_bytes", Json::Int(att.size_bytes as i64)), ("remote_id", json_str(&att.remote_id))]))
                .collect(),
        )
        .to_json();
        let h = &env.list_headers;
        self.run(
            &format!("INSERT OR REPLACE INTO scan_envelopes_v1 ({ENVELOPE_COLUMNS}, fetched_at_unix) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)"),
            &[
                Sql::text(&env.msg_key),
                Sql::text(&env.thread_id),
                Sql::text(&env.message_id),
                Sql::Integer(env.date_unix),
                Sql::text(&env.from),
                Sql::text(&env.to),
                Sql::text(&h.reply_to),
                Sql::text(&h.sender),
                Sql::text(&h.return_path),
                Sql::text(&h.list_id),
                Sql::text(&h.list_unsubscribe),
                Sql::text(&h.precedence),
                Sql::text(&h.auto_submitted),
                Sql::text(&env.subject),
                Sql::text(&env.snippet),
                Sql::text(labels),
                Sql::text(attachments),
                Sql::text(&env.body_text),
                Sql::text(&env.presentation),
                Sql::Integer(env.body_fetched as i64),
                Sql::Integer(now_unix()),
            ],
        )?;
        Ok(())
    }

    /// The messages a scan kept or is about to read, without their bodies:
    /// no skip rule may match any of them. With `include_shared_subscribers`
    /// those of every mailbox that uses the shared rules are included.
    pub fn load_positive_match_envelopes(&mut self, mailbox_id: &str, include_shared_subscribers: bool) -> Result<Vec<ScanEnvelope>, String> {
        let mut mailboxes = vec![mailbox_id.to_owned()];
        if include_shared_subscribers {
            for row in self.list_mailbox_rows()? {
                if row.config.use_shared_list_rules && row.config.id != mailbox_id {
                    mailboxes.push(row.config.id);
                }
            }
        }
        // One query for a mailbox, and no stored text read: a batch that proposes a rule costs no query per kept message.
        let sql = format!(
            "SELECT {} FROM ai_scan_items_v1 i JOIN scan_envelopes_v1 e ON e.msg_key = i.msg_key \
             WHERE i.mailbox_id = ?1 AND i.disposition IN ('matched', 'need_extract') ORDER BY i.seq",
            Self::envelope_columns("e", false)
        );
        let (mut keys, mut out) = (std::collections::HashSet::new(), Vec::new());
        for id in mailboxes {
            for row in self.rows(&sql, &[Sql::text(id)])? {
                let env = Self::envelope_of(&row);
                if keys.insert(env.msg_key.clone()) {
                    out.push(env);
                }
            }
        }
        Ok(out)
    }

    /// The envelope columns of the table named `alias`, in the order
    /// `envelope_of` reads them; without the stored text when only the
    /// headers are wanted.
    fn envelope_columns(alias: &str, with_text: bool) -> String {
        let column = |name: &str| if !with_text && matches!(name, "body_text" | "presentation") { "''".to_owned() } else { format!("{alias}.{name}") };
        ENVELOPE_COLUMNS.split(',').map(|name| column(name.trim())).collect::<Vec<_>>().join(", ")
    }

    /// The matched messages whose sender, subject or snippet contains
    /// `filter_query`, in queue order, and how many there are before `limit`.
    pub fn list_matches(&mut self, mailbox_id: &str, filter_query: &str, limit: usize) -> Result<(Vec<SmartMatchRow>, usize), String> {
        const MATCHED: &str = "FROM ai_scan_items_v1 i JOIN scan_envelopes_v1 e ON e.msg_key = i.msg_key WHERE i.mailbox_id = ?1 AND i.disposition = 'matched'";
        let select = format!("SELECT i.confidence_bp, i.reason, {} {MATCHED} ORDER BY i.seq", Self::envelope_columns("e", false));
        let row_of = |row: &[Sql]| {
            let env = Self::envelope_of(&row[2..]);
            SmartMatchRow {
                msg_key: env.msg_key,
                thread_id: env.thread_id,
                message_id: env.message_id,
                from: env.from,
                to: env.to,
                subject: env.subject,
                snippet: env.snippet,
                date_unix: env.date_unix,
                attachments: env.attachments,
                body_fetched: env.body_fetched,
                confidence: int(row, 0) as f32 / 10_000.0,
                reason: text(row, 1),
            }
        };
        let needle = filter_query.trim().to_lowercase();
        if needle.is_empty() {
            // Nothing to filter by: the store counts, and only the rows that are shown are read.
            let total = self.rows(&format!("SELECT COUNT(*) {MATCHED}"), &[Sql::text(mailbox_id)])?.first().map_or(0, |row| int(row, 0).max(0) as usize);
            let rows = self.rows(&format!("{select} LIMIT ?2"), &[Sql::text(mailbox_id), Sql::Integer(limit as i64)])?;
            return Ok((rows.iter().map(|row| row_of(row)).collect(), total));
        }
        let (mut out, mut total) = (Vec::new(), 0);
        for row in self.rows(&select, &[Sql::text(mailbox_id)])? {
            let found = (2..).zip(ENVELOPE_COLUMNS.split(',')).any(|(at, name)| matches!(name.trim(), "from_addr" | "subject" | "snippet") && text(&row, at).to_lowercase().contains(&needle));
            if !found {
                continue;
            }
            total += 1;
            if out.len() < limit {
                out.push(row_of(&row));
            }
        }
        Ok((out, total))
    }

    // --- rules ---

    fn samples_of(json: &str) -> Vec<RuleSample> {
        let field = |item: &Json, key: &str| item.get(key).and_then(Json::as_str).unwrap_or("").to_owned();
        makepad_strict_json::parse(json.as_bytes())
            .ok()
            .and_then(|value| value.as_arr().map(|items| items.iter().map(|item| RuleSample { from: field(item, "from"), subject: field(item, "subject") }).collect()))
            .unwrap_or_default()
    }

    fn rule_of(row: &[Sql]) -> Option<FastRule> {
        let samples = Self::samples_of(&text(row, 9));
        Some(FastRule {
            id: text(row, 0),
            scope: RuleScope::parse(&text(row, 1))?,
            mailbox_id: text(row, 2),
            field: RuleField::parse(&text(row, 3))?,
            pattern: text(row, 4),
            reason: text(row, 5),
            origin: if text(row, 6) == "user" { RuleOrigin::User } else { RuleOrigin::Ai },
            state: RuleState::from_str_lossy(&text(row, 7)),
            skipped_count: int(row, 8).max(0) as u64,
            samples,
            created_at_unix: int(row, 10),
        })
    }

    fn samples_json(samples: &[RuleSample]) -> String {
        Json::Arr(samples.iter().map(|sample| obj(vec![("from", json_str(&sample.from)), ("subject", json_str(&sample.subject))])).collect()).to_json()
    }

    fn insert_rule_row(&mut self, rule: &FastRule) -> Result<(), String> {
        self.run(
            &format!("INSERT OR IGNORE INTO ai_fast_rules_v1 ({RULE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"),
            &[
                Sql::text(&rule.id),
                Sql::text(rule.scope.as_str()),
                Sql::text(&rule.mailbox_id),
                Sql::text(rule.field.as_str()),
                Sql::text(&rule.pattern),
                Sql::text(&rule.reason),
                Sql::text(if rule.origin == RuleOrigin::User { "user" } else { "ai" }),
                Sql::text(rule.state.as_str()),
                Sql::Integer(rule.skipped_count as i64),
                Sql::text(Self::samples_json(&rule.samples)),
                Sql::Integer(rule.created_at_unix),
            ],
        )?;
        Ok(())
    }

    /// Keep a rule. One the person writes takes the place of a rule of the
    /// same scope, field and pattern that they removed earlier: left there,
    /// that tombstone would turn the insert into nothing, without a word.
    /// It goes on standing in the way of the AI, which never gets this far.
    pub fn insert_rule(&mut self, rule: &FastRule) -> Result<(), String> {
        if rule.origin != RuleOrigin::User {
            return self.insert_rule_row(rule);
        }
        self.transaction(|store| {
            store.run(
                "DELETE FROM ai_fast_rules_v1 WHERE scope = ?1 AND mailbox_id = ?2 AND field = ?3 AND pattern = ?4 AND state = 'dismissed'",
                &[Sql::text(rule.scope.as_str()), Sql::text(&rule.mailbox_id), Sql::text(rule.field.as_str()), Sql::text(&rule.pattern)],
            )?;
            store.insert_rule_row(rule)
        })
    }

    fn count_rule_hit(&mut self, rule_id: &str, sample: &RuleSample) -> Result<(), String> {
        let rows = self.rows("SELECT samples_json FROM ai_fast_rules_v1 WHERE id = ?1", &[Sql::text(rule_id)])?;
        let Some(row) = rows.first() else {
            return Ok(());
        };
        let mut samples = Self::samples_of(&text(row, 0));
        if samples.len() < MAX_RULE_SAMPLES && !samples.contains(sample) {
            samples.push(sample.clone());
        }
        self.run("UPDATE ai_fast_rules_v1 SET skipped_count = skipped_count + 1, samples_json = ?2 WHERE id = ?1", &[Sql::text(rule_id), Sql::text(Self::samples_json(&samples))])?;
        Ok(())
    }

    /// The mailbox's own rules and, with `include_shared`, the shared ones; every state.
    pub fn list_rules_for_mailbox(&mut self, mailbox_id: &str, include_shared: bool) -> Result<Vec<FastRule>, String> {
        let mut rows = self.rows(&format!("SELECT {RULE_COLUMNS} FROM ai_fast_rules_v1 WHERE mailbox_id = ?1 AND scope = 'mailbox' ORDER BY created_at_unix, id"), &[Sql::text(mailbox_id)])?;
        if include_shared {
            rows.extend(self.rows(&format!("SELECT {RULE_COLUMNS} FROM ai_fast_rules_v1 WHERE scope = 'shared_list' ORDER BY created_at_unix, id"), &[])?);
        }
        Ok(rows.iter().filter_map(|row| Self::rule_of(row)).collect())
    }

    pub fn get_rule(&mut self, rule_id: &str) -> Result<Option<FastRule>, String> {
        let rows = self.rows(&format!("SELECT {RULE_COLUMNS} FROM ai_fast_rules_v1 WHERE id = ?1"), &[Sql::text(rule_id)])?;
        Ok(rows.first().and_then(|row| Self::rule_of(row)))
    }

    pub fn set_rule_state(&mut self, rule_id: &str, state: RuleState) -> Result<(), String> {
        self.run("UPDATE ai_fast_rules_v1 SET state = ?2 WHERE id = ?1", &[Sql::text(rule_id), Sql::text(state.as_str())])?;
        Ok(())
    }

    /// Remove a rule. One the AI wrote stays as a tombstone, so that the AI
    /// cannot add the same pattern again.
    pub fn delete_or_dismiss_rule(&mut self, rule_id: &str) -> Result<(), String> {
        match self.get_rule(rule_id)? {
            Some(rule) if rule.origin == RuleOrigin::Ai => self.set_rule_state(rule_id, RuleState::Dismissed),
            Some(_) => self.run("DELETE FROM ai_fast_rules_v1 WHERE id = ?1", &[Sql::text(rule_id)]).map(|_| ()),
            None => Ok(()),
        }
    }

    /// Queue again what `rule_id` skipped in `mailbox_id`. Returns how many.
    pub fn requeue_items_skipped_by_rule(&mut self, mailbox_id: &str, rule_id: &str) -> Result<u64, String> {
        self.run(
            "UPDATE ai_scan_items_v1 SET disposition = 'pending', rule_id = '', reason = '' WHERE mailbox_id = ?1 AND rule_id = ?2 AND disposition = 'skipped_rule'",
            &[Sql::text(mailbox_id), Sql::text(rule_id)],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::testutil::TempDir;

    pub(crate) fn config(id: &str) -> SmartMailboxConfig {
        SmartMailboxConfig {
            id: id.into(),
            name: "Invoices".into(),
            prompt: "all invoices".into(),
            scope: ScanScope::AllMail,
            model_id: String::new(),
            use_shared_list_rules: true,
            date_range: ScanDateRange::from_iso_bounds("2023-01-01", "2023-12-31").unwrap(),
            date_label: "all of 2023".into(),
            xlsx_path: "/tmp/does-not-matter/invoices-2023.xlsx".into(),
            template_id: QueryTemplateId::Invoices,
            system_prompt: "GOAL: invoices\nAlso exclude invoices under 10 EUR".into(),
            parallel_gpus: false,
        }
    }

    #[test]
    fn atomic_resume_and_requeue_skipped_round_trip() {
        let dir = TempDir::new("ai-scan-store");
        let path = dir.path().join("cache").join("ai-scan-test.sqlite3");
        let ids: Vec<String> = (0..20).map(|i| format!("m{i:02}")).collect();
        let rule = FastRule {
            id: "rule-1".into(),
            scope: RuleScope::Mailbox,
            mailbox_id: "mb-1".into(),
            field: RuleField::ListId,
            pattern: r"news\.vendor\.example".into(),
            reason: "newsletter".into(),
            origin: RuleOrigin::Ai,
            state: RuleState::Enabled,
            skipped_count: 0,
            samples: Vec::new(),
            created_at_unix: 7,
        };
        {
            let mut store = AiScannerStore::open(&path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
                assert_eq!(path.parent().unwrap().metadata().unwrap().permissions().mode() & 0o777, 0o700);
            }
            store.create_mailbox(&config("mb-1")).unwrap();
            store.set_server_total("mb-1", 4100).unwrap();
            assert_eq!(store.append_enumerated_ids("mb-1", &ids[..12], Some("page-2")).unwrap(), 12);
            // A page listed twice (a crash before its answer was used) queues nothing twice.
            assert_eq!(store.append_enumerated_ids("mb-1", &ids[6..], Some("page-3")).unwrap(), 8);
            for (i, id) in ids.iter().enumerate() {
                let mut env = ScanEnvelope { msg_key: id.clone(), from: format!("sender{i}@vendor.example"), subject: format!("Subject {i}"), date_unix: 1_680_000_000 + i as i64, ..Default::default() };
                env.attachments = vec![AttachmentRef { name: "invoice \"A\".pdf".into(), mime_type: "application/pdf".into(), size_bytes: 1234, remote_id: "att-1".into() }];
                env.label_ids = vec!["INBOX".into(), "Label_7".into()];
                env.list_headers.list_id = "<news.vendor.example>".into();
                store.upsert_envelope(&env).unwrap();
            }
            let skipped: Vec<ItemCommit> = ids[..8].iter().map(|id| ItemCommit { rule_id: "rule-1".into(), ..ItemCommit::new(id, ItemDisposition::SkippedByRule, "") }).collect();
            let hits: Vec<(String, RuleSample)> = (0..8).map(|i| ("rule-1".to_owned(), RuleSample { from: format!("sender{i}@vendor.example"), subject: format!("Subject {i}") })).collect();
            store.record_decisions_and_rules("mb-1", &skipped, std::slice::from_ref(&rule), &hits).unwrap();
            let matched = [ItemCommit { confidence_bp: 9420, ..ItemCommit::new("m08", ItemDisposition::Matched, "an invoice") }, ItemCommit::new("m09", ItemDisposition::Matched, "a bill")];
            store.record_decisions_and_rules("mb-1", &matched, &[], &[]).unwrap();
            store.commit_extraction("mb-1", &ItemCommit::new("m10", ItemDisposition::NeedExtract, "has a PDF"), 2).unwrap();
            store.set_mailbox_status("mb-1", ScanRunStatus::Paused, "Paused", 0).unwrap();
            // A full read is kept when the metadata arrives again.
            let mut full = store.get_envelope("m08").unwrap().unwrap();
            full.body_text = "Total 121.00".into();
            full.body_fetched = true;
            store.upsert_envelope(&full).unwrap();
            store.upsert_envelope(&ScanEnvelope { msg_key: "m08".into(), ..Default::default() }).unwrap();
        }
        let mut store = AiScannerStore::open(&path).unwrap();
        let mailbox = store.get_mailbox("mb-1").unwrap().unwrap();
        assert_eq!(mailbox.config, config("mb-1"), "the definition survives, template, instructions and GPU choice included");
        assert_eq!((mailbox.status, mailbox.enum_page_token.as_str(), mailbox.enum_done, mailbox.extracted_rows), (ScanRunStatus::Paused, "page-3", false, 2));
        let progress = store.progress("mb-1").unwrap();
        assert_eq!((progress.enumerated, progress.skipped_by_rule, progress.matched, progress.need_extract, progress.scanned), (20, 8, 2, 1, 10));
        assert_eq!((progress.server_total_estimate, progress.active_rules, progress.extracted_rows), (4100, 1, 2));
        assert_eq!(store.next_pending("mb-1", 64).unwrap(), ids[11..].to_vec(), "the queue resumes in listing order");
        assert_eq!(store.next_need_extract("mb-1", 4).unwrap(), ["m10"]);
        assert_eq!(store.pending_count("mb-1").unwrap(), 9);
        let env = store.get_envelope("m08").unwrap().unwrap();
        assert!(env.body_fetched && env.body_text == "Total 121.00" && env.from == "sender8@vendor.example");
        assert_eq!((env.attachments[0].name.as_str(), env.attachments[0].size_bytes, env.label_ids.len()), ("invoice \"A\".pdf", 1234, 2));
        let rules = store.list_rules_for_mailbox("mb-1", true).unwrap();
        assert_eq!((rules.len(), rules[0].skipped_count, rules[0].samples.len()), (1, 8, MAX_RULE_SAMPLES));
        let positives = store.load_positive_match_envelopes("mb-1", true).unwrap();
        assert_eq!(positives.iter().map(|env| env.msg_key.as_str()).collect::<Vec<_>>(), ["m08", "m09", "m10"]);
        assert!(positives[0].body_text.is_empty(), "positives are compared by their headers only");
        let (rows, total) = store.list_matches("mb-1", "sender9", 10).unwrap();
        assert_eq!((rows.len(), total, rows[0].reason.as_str()), (1, 1, "a bill"));
        // Without a filter only the rows that are shown are read; the count is still of all.
        let (all, _) = store.list_matches("mb-1", "", 10).unwrap();
        let (rows, total) = store.list_matches("mb-1", "", 1).unwrap();
        assert_eq!((rows.len(), total, all.len(), rows[0].msg_key == all[0].msg_key), (1, 2, 2, true));
        assert_eq!(store.list_matches("mb-1", "SENDER", 10).unwrap().1, 2, "the filter reads no letter case");

        // Scan New goes ahead of the queue, the newest first, and counts tries per message.
        assert_eq!(store.prepend_new_ids("mb-1", &["new-b".into(), "new-a".into(), "m19".into()]).unwrap(), 2);
        assert_eq!(store.next_pending("mb-1", 3).unwrap(), ["new-b", "new-a", "m11"]);
        assert!(store.item("mb-1", "new-b").unwrap().unwrap().seq < 0);
        assert_eq!((store.bump_attempts("mb-1", "m11").unwrap(), store.bump_attempts("mb-1", "m11").unwrap()), (1, 2));

        // Turning a rule off gives back exactly what it skipped.
        assert_eq!(store.requeue_items_skipped_by_rule("mb-1", "rule-1").unwrap(), 8);
        let progress = store.progress("mb-1").unwrap();
        assert_eq!((progress.skipped_by_rule, progress.matched, store.pending_count("mb-1").unwrap()), (0, 2, 19));
        store.delete_or_dismiss_rule("rule-1").unwrap();
        assert_eq!(store.get_rule("rule-1").unwrap().unwrap().state, RuleState::Dismissed, "an AI rule leaves a tombstone");

        // A changed date range lists again and looks again at what was outside.
        store.record_decisions_and_rules("mb-1", &[ItemCommit::new("m12", ItemDisposition::OutOfRange, "")], &[], &[]).unwrap();
        store.reset_enumeration("mb-1").unwrap();
        let mailbox = store.get_mailbox("mb-1").unwrap().unwrap();
        assert_eq!((mailbox.enum_page_token.as_str(), store.item("mb-1", "m12").unwrap().unwrap().disposition), ("", ItemDisposition::Pending));

        store.delete_mailbox("mb-1").unwrap();
        assert!(store.get_mailbox("mb-1").unwrap().is_none() && store.progress("mb-1").unwrap().enumerated == 0);
        drop(store);
        AiScannerStore::remove_db(&path).unwrap();
        assert!(!path.exists());
    }
}
