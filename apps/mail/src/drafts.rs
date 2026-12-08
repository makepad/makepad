//! Drafts that never leave this computer, and the store they share with the
//! contact index: one SQLite file per account. Nothing here is written back
//! to the mail server; a draft goes away when it is discarded or sent.
use crate::{
    contacts::{self, ContactEntry, ContactIndex, ContactObservation, ParsedAddress},
    source::OutgoingMessage,
};
use makepad_sqlite::{Connection, Value as Sql};
use makepad_strict_json::{obj, parse, Value};
use std::{collections::HashSet, path::Path, time::Duration};

pub const LOCAL_DRAFT_MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
/// How much of the answered message a draft keeps for the writing assistant.
pub const REPLY_CONTEXT_MAX_BODY_CHARS: usize = 6_000;
pub const REPLY_QUOTE_MAX_BODY_CHARS: usize = 8_000;
pub const FORWARD_QUOTE_MAX_BODY_CHARS: usize = 12_000;
/// A draft is saved this long after the last keystroke.
pub const AUTOSAVE_DEBOUNCE_MS: u64 = 500;

/// The line that starts a forwarded message in a draft's text.
pub const FORWARD_DIVIDER: &str = "---------- Forwarded message ----------";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DraftKind {
    #[default]
    New,
    Reply,
    ReplyAll,
    Forward,
}

impl DraftKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DraftKind::New => "new",
            DraftKind::Reply => "reply",
            DraftKind::ReplyAll => "reply_all",
            DraftKind::Forward => "forward",
        }
    }
    /// Anything unknown is a new message.
    pub fn from_str(s: &str) -> Self {
        match s {
            "reply" => DraftKind::Reply,
            "reply_all" => DraftKind::ReplyAll,
            "forward" => DraftKind::Forward,
            _ => DraftKind::New,
        }
    }
}

/// The message a draft answers or forwards, kept with the draft so that
/// quoting and the assistant's "Draft Reply" work after a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplyContext {
    pub orig_from: String,
    pub orig_to: String,
    pub orig_cc: String,
    pub orig_date_unix: i64,
    pub orig_subject: String,
    /// Plain text, at most `REPLY_CONTEXT_MAX_BODY_CHARS`.
    pub orig_body_excerpt: String,
}

impl ReplyContext {
    pub fn to_json(&self) -> String {
        obj(vec![
            ("from", Value::Str(self.orig_from.clone())),
            ("to", Value::Str(self.orig_to.clone())),
            ("cc", Value::Str(self.orig_cc.clone())),
            ("date", Value::Int(self.orig_date_unix)),
            ("subject", Value::Str(self.orig_subject.clone())),
            ("body", Value::Str(self.orig_body_excerpt.clone())),
        ])
        .to_json()
    }
    pub fn from_json(raw: &str) -> Option<Self> {
        let value = parse(raw.as_bytes()).ok()?;
        let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("").to_owned();
        Some(Self {
            orig_from: text("from"),
            orig_to: text("to"),
            orig_cc: text("cc"),
            orig_date_unix: value.get("date").and_then(Value::as_i64)?,
            orig_subject: text("subject"),
            orig_body_excerpt: text("body"),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalDraft {
    /// `draft-<16 hex digits>`.
    pub id: String,
    pub kind: DraftKind,
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub body_plain: String,
    /// The conversation a reply joins; empty otherwise.
    pub thread_id: String,
    pub in_reply_to: String,
    pub references: String,
    pub reply_context: Option<ReplyContext>,
    pub created_at_unix: i64,
    pub updated_at_unix: i64,
}

fn new_draft_id() -> Result<String, String> {
    let mut random = [0u8; 8];
    makepad_network::os_random(&mut random).map_err(|_| "The system gave no random numbers".to_string())?;
    Ok(format!("draft-{}", random.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

/// Plain text without carriage returns or control characters.
fn plain_text(text: &str) -> String {
    text.replace("\r\n", "\n").chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

/// `text` cut to `max_chars`, saying so when it was longer.
fn bounded(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        out.push_str("\n[…]");
    }
    out
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn quote_date(secs: i64) -> String {
    let t = makepad_civil_time::local_or_utc(secs);
    let name = makepad_civil_time::weekday_name(makepad_civil_time::weekday(t.day_number()));
    format!("{}, {} {} {}", &name[..3], t.day, &makepad_civil_time::month_name(t.month)[..3], t.year)
}

fn format_list(addresses: &[ParsedAddress]) -> String {
    addresses.iter().map(|a| contacts::format_recipient(&a.display_name, &a.email)).collect::<Vec<_>>().join(", ")
}

impl LocalDraft {
    /// An empty draft with a fresh id.
    pub fn new_blank(now_unix: i64) -> Result<Self, String> {
        Ok(Self { id: new_draft_id()?, created_at_unix: now_unix, updated_at_unix: now_unix, ..Default::default() })
    }

    /// A reply to, a reply to everyone of, or a forward of a message. The
    /// original is quoted under where the person writes.
    /// - `Reply` goes to the `Reply-To`, else the sender; a reply to one's
    ///   own message goes to its recipients.
    /// - `ReplyAll` adds everyone else of `To` and `Cc` as `Cc`, without the
    ///   account's own address.
    /// - `Forward` has no recipients and starts a conversation of its own.
    #[allow(clippy::too_many_arguments)]
    pub fn from_message(
        kind: DraftKind,
        account_email: &str,
        orig_from: &str,
        orig_reply_to: &str,
        orig_to: &str,
        orig_cc: &str,
        orig_subject: &str,
        orig_date_unix: i64,
        orig_thread_id: &str,
        orig_message_id: &str,
        orig_references: &str,
        orig_plain_body: &str,
        now_unix: i64,
    ) -> Result<Self, String> {
        let own = account_email.trim().to_ascii_lowercase();
        let others = |raw: &str| -> Vec<ParsedAddress> {
            contacts::parse_address_list(raw).into_iter().filter(|a| a.email != own).collect()
        };
        let subject = Some(orig_subject.trim()).filter(|subject| *subject != "(No subject)").unwrap_or("");
        let body = plain_text(orig_plain_body);
        let mut draft = Self { kind, ..Self::new_blank(now_unix)? };
        draft.reply_context = Some(ReplyContext {
            orig_from: one_line(orig_from),
            orig_to: one_line(orig_to),
            orig_cc: one_line(orig_cc),
            orig_date_unix,
            orig_subject: one_line(subject),
            orig_body_excerpt: bounded(body.trim(), REPLY_CONTEXT_MAX_BODY_CHARS),
        });
        if kind == DraftKind::Forward {
            draft.subject = ensure_subject_prefix(subject, "Fwd:");
            let mut text = format!("\n\n{FORWARD_DIVIDER}\nFrom: {}\nDate: {}\nSubject: {}\nTo: {}\n", one_line(orig_from), quote_date(orig_date_unix), one_line(subject), one_line(orig_to));
            if !orig_cc.trim().is_empty() {
                text.push_str(&format!("Cc: {}\n", one_line(orig_cc)));
            }
            text.push('\n');
            text.push_str(&bounded(body.trim(), FORWARD_QUOTE_MAX_BODY_CHARS));
            draft.body_plain = text;
            return Ok(draft);
        }
        let from = contacts::parse_address_list(orig_from);
        let from_own = !own.is_empty() && from.iter().any(|a| a.email == own);
        let mut to = if from_own { Vec::new() } else { contacts::parse_address_list(orig_reply_to) };
        if to.is_empty() && !from_own {
            to = from;
        }
        if to.is_empty() {
            // One's own message: the reply goes where the message went.
            to = others(orig_to);
        }
        draft.to = if to.is_empty() { one_line(orig_from) } else { format_list(&to) };
        if kind == DraftKind::ReplyAll {
            let mut cc = others(&format!("{orig_to}, {orig_cc}"));
            cc.retain(|a| !to.iter().any(|have| have.email == a.email));
            draft.cc = format_list(&cc);
        }
        draft.subject = ensure_subject_prefix(subject, "Re:");
        draft.thread_id = orig_thread_id.trim().to_owned();
        draft.in_reply_to = message_ids(orig_message_id).into_iter().next().unwrap_or_default();
        draft.references = build_references_header(orig_references, &draft.in_reply_to);
        let mut text = format!("\n\nOn {}, {} wrote:\n", quote_date(orig_date_unix), one_line(orig_from));
        let quoted = bounded(body.trim(), REPLY_QUOTE_MAX_BODY_CHARS);
        if quoted.is_empty() {
            text.push('>');
        }
        for (i, line) in quoted.lines().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            text.push_str(if line.is_empty() { ">" } else { "> " });
            text.push_str(line);
        }
        draft.body_plain = text;
        Ok(draft)
    }

    pub fn summary(&self) -> LocalDraftSummary {
        let recipients = contacts::parse_address_list(&self.to);
        let recipient_display = if !recipients.is_empty() {
            recipients
                .iter()
                .map(|a| if a.display_name.is_empty() { a.email.as_str() } else { a.display_name.as_str() })
                .collect::<Vec<_>>()
                .join(", ")
        } else if self.to.trim().is_empty() {
            "(No recipient)".to_owned()
        } else {
            one_line(&self.to)
        };
        let written: String = split_quoted_tail(&self.body_plain).0.split_whitespace().collect::<Vec<_>>().join(" ");
        LocalDraftSummary {
            id: self.id.clone(),
            kind: self.kind,
            recipient_display,
            subject_display: Some(one_line(&self.subject)).filter(|s| !s.is_empty()).unwrap_or_else(|| "(No subject)".into()),
            snippet: if written.is_empty() { "Empty draft".into() } else { written.chars().take(200).collect() },
            updated_at_unix: self.updated_at_unix,
            to_raw: self.to.clone(),
            cc_raw: self.cc.clone(),
        }
    }

    /// The message to send, or what about the draft cannot be sent.
    pub fn to_outgoing(&self, from_email: &str) -> Result<OutgoingMessage, String> {
        let to = contacts::validate_recipient_list("To", &self.to, true)?;
        let cc = contacts::validate_recipient_list("Cc", &self.cc, false)?;
        if self.subject.chars().any(|c| c.is_control()) {
            return Err("Subject cannot contain line breaks or control characters".into());
        }
        if self.body_plain.len() > LOCAL_DRAFT_MAX_BODY_BYTES {
            return Err("The message text is larger than 10 MB".into());
        }
        let some = |text: &str| Some(text.trim().to_owned()).filter(|text| !text.is_empty());
        Ok(OutgoingMessage {
            from: from_email.trim().to_owned(),
            to: format_list(&to),
            cc: format_list(&cc),
            subject: self.subject.trim().to_owned(),
            body_plain: self.body_plain.clone(),
            thread_id: some(&self.thread_id),
            in_reply_to: some(&self.in_reply_to),
            references: some(&self.references),
        })
    }

    /// Nothing of the person's own is in it: a new message with every field
    /// blank, or a reply or forward with nothing written above the quote.
    pub fn is_effectively_empty(&self) -> bool {
        let written = split_quoted_tail(&self.body_plain).0.trim().is_empty();
        match self.kind {
            DraftKind::New => written && self.to.trim().is_empty() && self.cc.trim().is_empty() && self.subject.trim().is_empty(),
            _ => written,
        }
    }
}

/// One row of the Drafts list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalDraftSummary {
    pub id: String,
    pub kind: DraftKind,
    /// Names or addresses, or "(No recipient)".
    pub recipient_display: String,
    /// The subject, or "(No subject)".
    pub subject_display: String,
    /// The start of what the person wrote, or "Empty draft".
    pub snippet: String,
    pub updated_at_unix: i64,
    pub to_raw: String,
    pub cc_raw: String,
}

/// A draft's text as (what the person wrote, the quoted original below it).
/// The second part starts at the blank lines before `On … wrote:` followed
/// by a quote, or before the forwarded-message line; it is empty when the
/// draft quotes nothing.
pub fn split_quoted_tail(body: &str) -> (&str, &str) {
    let mut offset = 0;
    let mut lines = body.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let text = line.trim_end();
        let divides = text == FORWARD_DIVIDER
            || (text.starts_with("On ") && text.ends_with(" wrote:") && lines.peek().is_some_and(|next| next.starts_with('>')));
        if divides {
            let top = body[..offset].trim_end_matches(['\n', '\r']);
            return (top, &body[top.len()..]);
        }
        offset += line.len();
    }
    (body, "")
}

/// `subject` with `prefix` ("Re:", "Fwd:") in front, once.
pub fn ensure_subject_prefix(subject: &str, prefix: &str) -> String {
    let subject = subject.trim();
    let has = subject.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix));
    if has {
        subject.to_owned()
    } else {
        format!("{prefix} {subject}").trim_end().to_owned()
    }
}

/// The `<…>` message ids in a header value.
fn message_ids(header: &str) -> Vec<String> {
    header
        .split_whitespace()
        .filter(|id| id.len() > 2 && id.starts_with('<') && id.ends_with('>') && id.is_ascii() && !id.chars().any(|c| c.is_control()))
        .map(str::to_owned)
        .collect()
}

/// The `References` of a reply: the original's chain and then the original
/// itself. A long chain keeps its first id and its most recent ones, so the
/// header stays within one message line's limit.
pub fn build_references_header(existing_refs: &str, in_reply_to: &str) -> String {
    let mut ids = message_ids(existing_refs);
    for id in message_ids(in_reply_to) {
        ids.retain(|have| *have != id);
        ids.push(id);
    }
    const MAX_BYTES: usize = 900;
    while ids.len() > 2 && ids.iter().map(|id| id.len() + 1).sum::<usize>() > MAX_BYTES {
        ids.remove(1);
    }
    ids.join(" ")
}

/// The owner of an account's `local-<hash>.sqlite3`: its drafts and its
/// contact index. The connection cannot move between threads, so the store
/// lives on the UI thread; network threads send it what they observed.
pub struct LocalComposeStore {
    db: Connection,
    contacts: ContactIndex,
    /// Messages whose addresses were counted already.
    seen_msgs: HashSet<String>,
    sent_seed_done: bool,
    cap_reported: bool,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS local_meta_v1(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS local_drafts_v1(id TEXT PRIMARY KEY, kind TEXT NOT NULL, to_field TEXT NOT NULL, cc_field TEXT NOT NULL, subject TEXT NOT NULL, body_plain TEXT NOT NULL, thread_id TEXT NOT NULL, in_reply_to TEXT NOT NULL, references_hdr TEXT NOT NULL, reply_context_json TEXT NOT NULL, created_at_unix INTEGER NOT NULL, updated_at_unix INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_local_drafts_updated ON local_drafts_v1(updated_at_unix DESC);
CREATE TABLE IF NOT EXISTS contacts_v1(email TEXT PRIMARY KEY, display_name TEXT NOT NULL, sent_count INTEGER NOT NULL, last_sent_at INTEGER NOT NULL, received_count INTEGER NOT NULL, last_received_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS contact_seen_messages_v1(msg_key TEXT PRIMARY KEY);
";
const DRAFT_COLUMNS: &str = "id,kind,to_field,cc_field,subject,body_plain,thread_id,in_reply_to,references_hdr,reply_context_json,created_at_unix,updated_at_unix";

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn draft_from_row(row: Vec<Sql>) -> Result<LocalDraft, String> {
    let text = |at: usize| row.get(at).and_then(Sql::as_text).map(str::to_owned).ok_or("Invalid draft record");
    let number = |at: usize| row.get(at).and_then(Sql::as_integer).ok_or("Invalid draft record");
    Ok(LocalDraft {
        id: text(0)?,
        kind: DraftKind::from_str(&text(1)?),
        to: text(2)?,
        cc: text(3)?,
        subject: text(4)?,
        body_plain: text(5)?,
        thread_id: text(6)?,
        in_reply_to: text(7)?,
        references: text(8)?,
        reply_context: ReplyContext::from_json(&text(9)?),
        created_at_unix: number(10)?,
        updated_at_unix: number(11)?,
    })
}

impl LocalComposeStore {
    /// Open (and create) the file, private to the person and kept out of
    /// backups like the search cache beside it.
    pub fn open(path: &Path) -> Result<Self, String> {
        let parent = path.parent().ok_or("Invalid local store path")?;
        let new_parent = !parent.exists();
        std::fs::create_dir_all(parent).map_err(err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            if new_parent {
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).map_err(err)?;
            }
            std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(path).map_err(err)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(err)?;
        }
        if new_parent {
            let _ = makepad_network::at_rest::exclude_from_backups(parent);
        }
        Self::with_connection(Connection::open(path, Duration::from_millis(500)).map_err(err)?)
    }
    pub fn open_memory() -> Result<Self, String> {
        Self::with_connection(Connection::open_memory().map_err(err)?)
    }
    fn with_connection(mut db: Connection) -> Result<Self, String> {
        db.execute_batch(SCHEMA).map_err(err)?;
        let mut store = Self { db, contacts: ContactIndex::default(), seen_msgs: HashSet::new(), sent_seed_done: false, cap_reported: false };
        store.load_index()?;
        Ok(store)
    }
    /// Delete the file and its journal sidecars. Call after dropping `Self`.
    pub fn remove_db(path: &Path) -> Result<(), String> {
        crate::mail_index::MailIndex::remove_cache(path)
    }

    /// Read the contacts and the counted message keys into memory, a page
    /// at a time so that no query nears the engine's row limit.
    fn load_index(&mut self) -> Result<(), String> {
        let mut contacts = ContactIndex::default();
        let mut after = String::new();
        loop {
            let rows = self
                .db
                .query(
                    "SELECT email,display_name,sent_count,last_sent_at,received_count,last_received_at FROM contacts_v1 WHERE email>? ORDER BY email LIMIT 500",
                    &[Sql::text(after.as_str())],
                )
                .map_err(err)?
                .rows;
            let count = rows.len();
            for row in rows {
                let fields: [Sql; 6] = row.try_into().map_err(|_| "Invalid contact record")?;
                let [Sql::Text(email), Sql::Text(name), Sql::Integer(sent), Sql::Integer(last_sent), Sql::Integer(received), Sql::Integer(last_received)] = fields else {
                    return Err("Invalid contact record".into());
                };
                contacts.insert_loaded(ContactEntry::new(&email, &name, sent.max(0) as u64, last_sent, received.max(0) as u64, last_received));
                after = email;
            }
            if count < 500 {
                break;
            }
        }
        let mut seen = HashSet::new();
        let mut after = String::new();
        loop {
            let rows = self
                .db
                .query("SELECT msg_key FROM contact_seen_messages_v1 WHERE msg_key>? ORDER BY msg_key LIMIT 2000", &[Sql::text(after.as_str())])
                .map_err(err)?
                .rows;
            let count = rows.len();
            for row in rows {
                let Some(key) = row.first().and_then(Sql::as_text) else { return Err("Invalid contact record".into()) };
                after = key.to_owned();
                seen.insert(key.to_owned());
            }
            if count < 2000 {
                break;
            }
        }
        self.sent_seed_done = self
            .db
            .query("SELECT value FROM local_meta_v1 WHERE key='sent_seed_done'", &[])
            .map_err(err)?
            .rows
            .first()
            .is_some_and(|row| row[0].as_text() == Some("1"));
        self.contacts = contacts;
        self.seen_msgs = seen;
        Ok(())
    }

    /// Run `work` as one transaction. When it fails nothing is written, and
    /// the contacts in memory are read back from what the file holds.
    fn transaction<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        self.db.execute("BEGIN IMMEDIATE", &[]).map_err(err)?;
        let result = work(self).and_then(|value| self.db.execute("COMMIT", &[]).map(|_| value).map_err(err));
        if result.is_err() {
            let _ = self.db.execute("ROLLBACK", &[]);
            let _ = self.load_index();
        }
        result
    }

    /// The drafts, the last changed first.
    pub fn list_drafts(&mut self) -> Result<Vec<LocalDraftSummary>, String> {
        let rows = self
            .db
            .query(&format!("SELECT {DRAFT_COLUMNS} FROM local_drafts_v1 ORDER BY updated_at_unix DESC, id"), &[])
            .map_err(err)?
            .rows;
        rows.into_iter().map(|row| draft_from_row(row).map(|draft| draft.summary())).collect()
    }
    pub fn draft_count(&mut self) -> Result<usize, String> {
        let rows = self.db.query("SELECT COUNT(*) FROM local_drafts_v1", &[]).map_err(err)?.rows;
        Ok(rows.first().and_then(|row| row.first()).and_then(Sql::as_integer).unwrap_or(0).max(0) as usize)
    }
    pub fn get_draft(&mut self, id: &str) -> Result<Option<LocalDraft>, String> {
        let rows = self
            .db
            .query(&format!("SELECT {DRAFT_COLUMNS} FROM local_drafts_v1 WHERE id=?"), &[Sql::text(id)])
            .map_err(err)?
            .rows;
        rows.into_iter().next().map(draft_from_row).transpose()
    }
    pub fn save_draft(&mut self, draft: &LocalDraft) -> Result<(), String> {
        if draft.body_plain.len() > LOCAL_DRAFT_MAX_BODY_BYTES {
            return Err("The message text is larger than 10 MB and cannot be kept as a draft".into());
        }
        self.db
            .execute(
                &format!("INSERT OR REPLACE INTO local_drafts_v1({DRAFT_COLUMNS}) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)"),
                &[
                    Sql::text(draft.id.as_str()),
                    Sql::text(draft.kind.as_str()),
                    Sql::text(draft.to.as_str()),
                    Sql::text(draft.cc.as_str()),
                    Sql::text(draft.subject.as_str()),
                    Sql::text(draft.body_plain.as_str()),
                    Sql::text(draft.thread_id.as_str()),
                    Sql::text(draft.in_reply_to.as_str()),
                    Sql::text(draft.references.as_str()),
                    Sql::text(draft.reply_context.as_ref().map(ReplyContext::to_json).unwrap_or_default()),
                    Sql::Integer(draft.created_at_unix),
                    Sql::Integer(draft.updated_at_unix),
                ],
            )
            .map(|_| ())
            .map_err(err)
    }
    pub fn delete_draft(&mut self, id: &str) -> Result<(), String> {
        self.db.execute("DELETE FROM local_drafts_v1 WHERE id=?", &[Sql::text(id)]).map(|_| ()).map_err(err)
    }

    /// Count `addresses` in memory; `touched` collects whose rows changed.
    fn count(&mut self, addresses: &[ParsedAddress], outgoing: bool, ts_unix: i64, touched: &mut Vec<String>) {
        for address in addresses {
            if outgoing {
                self.contacts.upsert_outgoing(address, ts_unix);
            } else {
                // People the person writes to are always kept; senders are
                // kept until the index is full.
                if self.contacts.get(&address.email).is_none() && self.contacts.len() >= contacts::MAX_STORED_CONTACTS {
                    if !self.cap_reported {
                        self.cap_reported = true;
                        makepad_widgets::log!("mail: the contact index is full; new senders are not added");
                    }
                    continue;
                }
                self.contacts.upsert_incoming(address, ts_unix);
            }
            if !touched.contains(&address.email) {
                touched.push(address.email.clone());
            }
        }
    }
    fn write_contacts(&mut self, touched: &[String]) -> Result<(), String> {
        for email in touched {
            let Some(entry) = self.contacts.get(email) else { continue };
            let row = [
                Sql::text(entry.email.as_str()),
                Sql::text(entry.display_name.as_str()),
                Sql::Integer(entry.sent_count as i64),
                Sql::Integer(entry.last_sent_at),
                Sql::Integer(entry.received_count as i64),
                Sql::Integer(entry.last_received_at),
            ];
            self.db
                .execute(
                    "INSERT OR REPLACE INTO contacts_v1(email,display_name,sent_count,last_sent_at,received_count,last_received_at) VALUES(?,?,?,?,?,?)",
                    &row,
                )
                .map_err(err)?;
        }
        Ok(())
    }
    fn mark_seen(&mut self, msg_key: &str) -> Result<(), String> {
        self.db
            .execute("INSERT OR IGNORE INTO contact_seen_messages_v1(msg_key) VALUES(?)", &[Sql::text(msg_key)])
            .map_err(err)?;
        self.seen_msgs.insert(msg_key.to_owned());
        Ok(())
    }

    /// The mail server accepted the draft as message `sent_msg_key`. In one
    /// transaction: the draft goes, the message is marked as counted, and
    /// every recipient becomes (or stays) someone the person writes to.
    pub fn finalize_sent_draft(
        &mut self,
        draft_id: &str,
        sent_msg_key: &str,
        to_header: &str,
        cc_header: &str,
        now_unix: i64,
    ) -> Result<(), String> {
        let recipients = contacts::parse_address_list(&format!("{to_header}, {cc_header}"));
        self.transaction(|store| {
            store.delete_draft(draft_id)?;
            if store.seen_msgs.contains(sent_msg_key) {
                return Ok(());
            }
            store.mark_seen(sent_msg_key)?;
            let mut touched = Vec::new();
            store.count(&recipients, true, now_unix, &mut touched);
            store.write_contacts(&touched)
        })
    }

    pub fn contacts(&self) -> &ContactIndex {
        &self.contacts
    }
    /// Count the addresses of messages not counted before; returns how many
    /// of `batch` were new. A batch of known messages touches no disk.
    pub fn ingest_observations(&mut self, batch: &[ContactObservation]) -> Result<usize, String> {
        let mut fresh: Vec<&ContactObservation> = Vec::new();
        for obs in batch {
            if !self.seen_msgs.contains(&obs.msg_key) && !fresh.iter().any(|have| have.msg_key == obs.msg_key) {
                fresh.push(obs);
            }
        }
        if fresh.is_empty() {
            return Ok(0);
        }
        self.transaction(|store| {
            let mut touched = Vec::new();
            for obs in &fresh {
                store.mark_seen(&obs.msg_key)?;
                let addresses = if obs.is_sent {
                    contacts::parse_address_list(&format!("{}, {}", obs.to, obs.cc))
                } else {
                    contacts::parse_address_list(&format!("{}, {}", obs.from, obs.reply_to))
                };
                store.count(&addresses, obs.is_sent, obs.date_unix, &mut touched);
            }
            store.write_contacts(&touched)?;
            Ok(fresh.len())
        })
    }
    /// Whether the recipients of the account's sent mail were read once.
    pub fn sent_seed_done(&self) -> bool {
        self.sent_seed_done
    }
    pub fn mark_sent_seed_done(&mut self, fetched_count: usize) -> Result<(), String> {
        self.transaction(|store| {
            for (key, value) in [("sent_seed_done", "1".to_owned()), ("sent_seed_fetched", fetched_count.to_string())] {
                store
                    .db
                    .execute("INSERT OR REPLACE INTO local_meta_v1(key,value) VALUES(?,?)", &[Sql::text(key), Sql::text(value)])
                    .map_err(err)?;
            }
            Ok(())
        })?;
        self.sent_seed_done = true;
        Ok(())
    }
    pub fn seen_message_keys_snapshot(&self) -> HashSet<String> {
        self.seen_msgs.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contacts::ContactTier;
    use crate::gmail::testutil::TempDir;

    const NOW: i64 = 1_800_000_000;

    fn reply_to(kind: DraftKind, from: &str, reply_to: &str, subject: &str) -> LocalDraft {
        LocalDraft::from_message(
            kind,
            "User@Gmail.com",
            from,
            reply_to,
            "user@gmail.com, Sam Poe <sam@example.test>, \"Doe, Jane\" <jane@example.test>",
            "Ann Lee <ann@example.test>, kim@example.test, sam@example.test",
            subject,
            1_733_300_000,
            "thread-1",
            "<m3@example.test>",
            "<m1@example.test> <m2@example.test>",
            "Hello,\r\n\r\nSee you Friday.\r\n",
            NOW,
        )
        .unwrap()
    }

    #[test]
    fn acid_persistence_finalize_sent_and_idempotent_ingestion() {
        let dir = TempDir::new("local-store");
        let path = dir.path().join("cache").join("local-0123456789abcdef.sqlite3");
        let reply = LocalDraft { body_plain: format!("Thanks!{}", reply_to(DraftKind::Reply, "Ann Lee <ann@example.test>", "", "Plans").body_plain), updated_at_unix: NOW + 5, ..reply_to(DraftKind::Reply, "Ann Lee <ann@example.test>", "", "Plans") };
        let note = LocalDraft { to: "Bob <bob@example.test>, \"Doe, Jane\" <jane@example.test>".into(), cc: "cy@example.test".into(), subject: "Lunch".into(), body_plain: "Noon?".into(), ..LocalDraft::new_blank(NOW + 9).unwrap() };
        assert!(reply.id.starts_with("draft-") && reply.id.len() == 22 && reply.id != note.id, "{}", reply.id);
        {
            let mut store = LocalComposeStore::open(&path).unwrap();
            assert!(store.list_drafts().unwrap().is_empty() && store.contacts().is_empty() && !store.sent_seed_done());
            store.save_draft(&reply).unwrap();
            store.save_draft(&note).unwrap();
            // Saving again replaces the draft.
            store.save_draft(&LocalDraft { subject: "Lunch?".into(), ..note.clone() }).unwrap();
            assert_eq!(store.draft_count().unwrap(), 2);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700), "private to the person");
        }

        // A new store over the same file reads everything back.
        let mut store = LocalComposeStore::open(&path).unwrap();
        let list = store.list_drafts().unwrap();
        assert_eq!(list.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), [note.id.as_str(), reply.id.as_str()], "the last changed first");
        assert_eq!((list[0].recipient_display.as_str(), list[0].subject_display.as_str(), list[0].snippet.as_str()), ("Bob, Doe, Jane", "Lunch?", "Noon?"));
        assert_eq!((list[1].kind, list[1].snippet.as_str(), list[1].to_raw.as_str()), (DraftKind::Reply, "Thanks!", "Ann Lee <ann@example.test>"));
        let loaded = store.get_draft(&reply.id).unwrap().unwrap();
        assert_eq!(loaded, reply, "every field survives the file");
        let context = loaded.reply_context.as_ref().unwrap();
        assert_eq!((context.orig_from.as_str(), context.orig_body_excerpt.as_str(), context.orig_date_unix), ("Ann Lee <ann@example.test>", "Hello,\n\nSee you Friday.", 1_733_300_000));
        assert_eq!((loaded.thread_id.as_str(), loaded.in_reply_to.as_str(), loaded.references.as_str()), ("thread-1", "<m3@example.test>", "<m1@example.test> <m2@example.test> <m3@example.test>"));
        assert_eq!(store.get_draft("draft-missing").unwrap(), None);

        // Sent: the draft goes and its recipients are people the person writes to.
        store.finalize_sent_draft(&note.id, "sent-9", &note.to, &note.cc, NOW + 20).unwrap();
        assert_eq!(store.list_drafts().unwrap().iter().map(|row| row.id.clone()).collect::<Vec<_>>(), [reply.id.clone()], "only the sent draft is deleted");
        for email in ["bob@example.test", "jane@example.test", "cy@example.test"] {
            let entry = store.contacts().get(email).unwrap();
            assert_eq!((entry.sent_count, entry.last_sent_at, entry.tier()), (1, NOW + 20, ContactTier::Outgoing), "{email}");
        }
        assert_eq!(store.contacts().get("jane@example.test").unwrap().display_name, "Doe, Jane");
        // The sent copy arrives with the next sync, and again at every start: counted once.
        let sent_copy = ContactObservation { msg_key: "sent-9".into(), is_sent: true, date_unix: NOW + 21, from: "user@gmail.com".into(), reply_to: String::new(), to: note.to.clone(), cc: note.cc.clone() };
        let incoming = ContactObservation { msg_key: "in-1".into(), is_sent: false, date_unix: NOW - 50, from: "Bob B <bob@example.test>".into(), reply_to: "Desk <desk@example.test>".into(), to: "user@gmail.com".into(), cc: "kim@example.test".into() };
        assert_eq!(store.ingest_observations(&[sent_copy.clone(), incoming.clone(), incoming.clone()]).unwrap(), 1, "only the unseen message");
        assert_eq!(store.ingest_observations(&[sent_copy.clone(), incoming.clone()]).unwrap(), 0);
        let bob = store.contacts().get("bob@example.test").unwrap().clone();
        assert_eq!((bob.sent_count, bob.received_count, bob.last_received_at, bob.display_name.as_str()), (1, 1, NOW - 50, "Bob"), "no double counting");
        assert_eq!(store.contacts().get("desk@example.test").unwrap().tier(), ContactTier::IncomingHuman, "a Reply-To is a correspondent");
        assert!(store.contacts().get("kim@example.test").is_none() && store.contacts().get("user@gmail.com").is_none(), "a fellow recipient is not");
        assert_eq!(store.contacts().suggest("b", &HashSet::new(), false, NOW + 30, 8)[0].email, "bob@example.test");
        store.mark_sent_seed_done(2).unwrap();
        assert_eq!(store.seen_message_keys_snapshot(), HashSet::from(["sent-9".to_owned(), "in-1".to_owned()]));
        drop(store);

        // Contacts, counted messages and the seeding mark are durable too.
        let mut store = LocalComposeStore::open(&path).unwrap();
        assert!(store.sent_seed_done() && store.contacts().len() == 4);
        assert_eq!(store.contacts().get("bob@example.test"), Some(&bob));
        assert_eq!(store.ingest_observations(&[sent_copy, incoming]).unwrap(), 0, "still counted after a restart");
        store.delete_draft(&reply.id).unwrap();
        assert_eq!(store.draft_count().unwrap(), 0);
        drop(store);
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            std::fs::write(&name, b"x").unwrap();
        }
        LocalComposeStore::remove_db(&path).unwrap();
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert!(left.is_empty(), "the file and its sidecars are gone: {left:?}");
        LocalComposeStore::remove_db(&path).unwrap();
        assert!(LocalComposeStore::open_memory().unwrap().list_drafts().unwrap().is_empty());
    }

    #[test]
    fn reply_reply_all_and_forward_prefill_invariants() {
        // Reply: to the Reply-To when there is one, else to the sender; threaded.
        let reply = reply_to(DraftKind::Reply, "Ann Lee <ann@example.test>", "Ann's desk <desk@example.test>", "Plans");
        assert_eq!((reply.to.as_str(), reply.cc.as_str(), reply.subject.as_str()), ("Ann's desk <desk@example.test>", "", "Re: Plans"));
        assert_eq!((reply.thread_id.as_str(), reply.in_reply_to.as_str()), ("thread-1", "<m3@example.test>"));
        assert_eq!(reply.references, "<m1@example.test> <m2@example.test> <m3@example.test>");
        let (written, quote) = split_quoted_tail(&reply.body_plain);
        assert_eq!(written, "");
        assert!(quote.starts_with("\n\nOn ") && quote.ends_with(", Ann Lee <ann@example.test> wrote:\n> Hello,\n>\n> See you Friday."), "{quote:?}");
        assert!(reply.is_effectively_empty() && reply.kind == DraftKind::Reply);
        let plain = reply_to(DraftKind::Reply, "Ann Lee <ann@example.test>", "", "RE: Plans");
        assert_eq!((plain.to.as_str(), plain.subject.as_str()), ("Ann Lee <ann@example.test>", "RE: Plans"), "no second Re:");
        // One's own message: the reply goes to its recipients.
        let own = reply_to(DraftKind::Reply, "Me <user@gmail.com>", "", "Plans");
        assert_eq!(own.to, "Sam Poe <sam@example.test>, \"Doe, Jane\" <jane@example.test>");

        // Reply All: everyone else once, without the account itself.
        let all = reply_to(DraftKind::ReplyAll, "Ann Lee <ann@example.test>", "", "Re: Plans");
        assert_eq!(all.to, "Ann Lee <ann@example.test>");
        assert_eq!(all.cc, "Sam Poe <sam@example.test>, \"Doe, Jane\" <jane@example.test>, kim@example.test");
        assert_eq!((all.subject.as_str(), all.thread_id.as_str()), ("Re: Plans", "thread-1"));
        assert_eq!(contacts::validate_recipient_list("Cc", &all.cc, false).unwrap().len(), 3, "what is prefilled can be sent");

        // Forward: nobody yet, a conversation of its own, the original below.
        let forward = reply_to(DraftKind::Forward, "Ann Lee <ann@example.test>", "", "Fwd: Plans");
        assert_eq!((forward.to.as_str(), forward.cc.as_str(), forward.subject.as_str()), ("", "", "Fwd: Plans"));
        assert_eq!((forward.thread_id.as_str(), forward.in_reply_to.as_str(), forward.references.as_str()), ("", "", ""));
        let (written, original) = split_quoted_tail(&forward.body_plain);
        assert!(written.is_empty() && original.starts_with("\n\n---------- Forwarded message ----------\nFrom: Ann Lee <ann@example.test>\nDate: "), "{original:?}");
        assert!(original.contains("\nSubject: Fwd: Plans\nTo: user@gmail.com, Sam Poe") && original.contains("\nCc: Ann Lee") && original.ends_with("\n\nHello,\n\nSee you Friday."), "{original:?}");
        assert!(forward.reply_context.is_some() && forward.is_effectively_empty());
        assert_eq!(reply_to(DraftKind::Forward, "ann@example.test", "", "Plans").subject, "Fwd: Plans");

        assert_eq!(ensure_subject_prefix("  re: hi ", "Re:"), "re: hi");
        assert_eq!(ensure_subject_prefix("", "Re:"), "Re:");
        assert_eq!(ensure_subject_prefix("Ré: hi", "Re:"), "Re: Ré: hi", "a prefix is compared as ASCII, never cut inside a letter");
        assert_eq!(reply_to(DraftKind::Reply, "ann@example.test", "", "(No subject)").subject, "Re:");
        assert_eq!(build_references_header("<a@x> junk <b@x>\r\nBcc: evil", "<b@x>"), "<a@x> <b@x>");
        let long: String = (0..200).map(|n| format!("<id-{n:03}@example.test> ")).collect();
        let kept = build_references_header(&long, "<last@example.test>");
        assert!(kept.len() <= 900 && kept.starts_with("<id-000@example.test> ") && kept.ends_with(" <id-199@example.test> <last@example.test>"), "{kept}");

        // What is written above a quote is the draft; sending needs a recipient that is one.
        let mut written = LocalDraft { body_plain: format!("See you there.{}", reply.body_plain), ..reply.clone() };
        assert!(!written.is_effectively_empty());
        assert_eq!(split_quoted_tail(&written.body_plain).0, "See you there.");
        assert_eq!(split_quoted_tail("On Monday she wrote:\nnothing quoted"), ("On Monday she wrote:\nnothing quoted", ""));
        let outgoing = written.to_outgoing(" user@gmail.com ").unwrap();
        assert_eq!((outgoing.from.as_str(), outgoing.to.as_str(), outgoing.thread_id.as_deref()), ("user@gmail.com", "Ann's desk <desk@example.test>", Some("thread-1")));
        assert_eq!((outgoing.in_reply_to.as_deref(), outgoing.references.as_deref()), (Some("<m3@example.test>"), Some("<m1@example.test> <m2@example.test> <m3@example.test>")));
        assert_eq!(forward.to_outgoing("user@gmail.com").unwrap_err(), "Add at least one recipient");
        written.cc = "kim@example.test, not an address".into();
        assert!(written.to_outgoing("user@gmail.com").unwrap_err().contains("not an address"));
        let blank = LocalDraft::new_blank(NOW).unwrap();
        assert!(blank.is_effectively_empty() && !LocalDraft { subject: "Hi".into(), ..blank.clone() }.is_effectively_empty());
        assert_eq!((blank.summary().recipient_display.as_str(), blank.summary().subject_display.as_str(), blank.summary().snippet.as_str()), ("(No recipient)", "(No subject)", "Empty draft"));
        for kind in [DraftKind::New, DraftKind::Reply, DraftKind::ReplyAll, DraftKind::Forward] {
            assert_eq!(DraftKind::from_str(kind.as_str()), kind);
        }
    }
}
