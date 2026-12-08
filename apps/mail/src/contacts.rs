//! Who the person writes to. Addresses are parsed from mail headers and kept
//! in a small in-memory index that suggests recipients while a `To` or `Cc`
//! field is typed: people the person has sent mail to always come first.
use crate::gmail::{client::GmailClient, parse, GmailError};
use makepad_network::blocking_http::CancelToken;
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
};

pub const DEFAULT_SUGGEST_LIMIT: usize = 8;
/// Sent messages whose recipients seed the index on an account's first start.
pub const SENT_SEED_MAX_MESSAGES: usize = 250;
pub const SENT_SEED_CHUNK_SIZE: usize = 25;
/// Addresses the person only ever received mail from are kept up to this
/// many; anyone they write to is always kept.
pub const MAX_STORED_CONTACTS: usize = 20_000;

const MAX_DISPLAY_NAME_CHARS: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAddress {
    pub display_name: String,
    /// Lower-case ASCII.
    pub email: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContactTier {
    /// The person has sent mail to this address. Always ranks first.
    Outgoing = 0,
    /// A person who wrote to them.
    IncomingHuman = 1,
    /// A sender that is a machine (`noreply@`, bounces, newsletters).
    IncomingAutomated = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContactEntry {
    pub email: String,
    pub display_name: String,
    pub sent_count: u64,
    pub last_sent_at: i64,
    pub received_count: u64,
    pub last_received_at: i64,
    // Folded once, so a query allocates nothing per entry.
    folded_name: String,
    folded_email: String,
    local_part_len: usize,
    automated: bool,
}

impl ContactEntry {
    pub fn new(
        email: &str,
        display_name: &str,
        sent_count: u64,
        last_sent_at: i64,
        received_count: u64,
        last_received_at: i64,
    ) -> Self {
        let email = email.trim().to_ascii_lowercase();
        Self {
            folded_name: makepad_search::fold(display_name),
            folded_email: email.clone(),
            local_part_len: email.find('@').unwrap_or(email.len()),
            automated: is_automated_address(&email),
            display_name: display_name.to_owned(),
            email,
            sent_count,
            last_sent_at,
            received_count,
            last_received_at,
        }
    }
    pub fn tier(&self) -> ContactTier {
        if self.sent_count > 0 {
            ContactTier::Outgoing
        } else if self.automated {
            ContactTier::IncomingAutomated
        } else {
            ContactTier::IncomingHuman
        }
    }
    /// `Display Name <email>`, the name quoted where RFC 5322 asks for it.
    pub fn format_recipient(&self) -> String {
        format_recipient(&self.display_name, &self.email)
    }
    fn last_ts(&self) -> i64 {
        if self.sent_count > 0 {
            self.last_sent_at
        } else {
            self.last_received_at
        }
    }
    /// How often and how lately, within the entry's tier: the count on a
    /// log scale, weighted down to 35% as the last mail ages (half of the
    /// recency weight is gone after 90 days).
    fn score(&self, now_unix: i64) -> u64 {
        let count = if self.sent_count > 0 { self.sent_count } else { self.received_count };
        let age_days = (now_unix.saturating_sub(self.last_ts()).max(0) as f64) / 86_400.0;
        let recency = 1.0 / (1.0 + age_days / 90.0);
        (((count as f64) + 1.0).ln() * 1000.0 * (0.35 + 0.65 * recency)).round() as u64
    }
    fn set_name(&mut self, name: &str) {
        self.display_name = name.to_owned();
        self.folded_name = makepad_search::fold(name);
    }
    /// 0 exact, 1 prefix of the name or the local part, 2 prefix of a word
    /// (or every word of a several-word query), 3 anywhere. `query` is folded.
    fn match_quality(&self, query: &str) -> Option<u8> {
        let (name, email) = (self.folded_name.as_str(), self.folded_email.as_str());
        let local = &email[..self.local_part_len];
        if query.is_empty() || email == query || (!name.is_empty() && name == query) {
            return Some(0);
        }
        if (!name.is_empty() && name.starts_with(query)) || local.starts_with(query) {
            return Some(1);
        }
        if words(name).chain(words(local)).any(|word| word.starts_with(query)) {
            return Some(2);
        }
        if query.contains(char::is_whitespace)
            && query.split_whitespace().all(|part| words(name).chain(words(email)).any(|word| word.starts_with(part)))
        {
            return Some(2);
        }
        (name.contains(query) || email.contains(query)).then_some(3)
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty())
}

/// `Display Name <email>`, or the bare address without a name.
pub fn format_recipient(display_name: &str, email: &str) -> String {
    let name = display_name.trim();
    if name.is_empty() {
        return email.to_owned();
    }
    if needs_quoting(name) {
        format!("\"{}\" <{email}>", name.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        format!("{name} <{email}>")
    }
}

/// Whether a display name holds a character RFC 5322 reserves.
pub(crate) fn needs_quoting(name: &str) -> bool {
    name.chars().any(|c| matches!(c, '(' | ')' | '<' | '>' | '[' | ']' | ':' | ';' | '@' | '\\' | ',' | '.' | '"'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContactSuggestion {
    pub email: String,
    pub display_name: String,
    pub formatted: String,
    pub tier: ContactTier,
    pub sent_count: u64,
    pub received_count: u64,
}

/// What one message says about who the person corresponds with. The mail
/// worker and the sent-mail seeder send these to the store's thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContactObservation {
    /// The message's key at its source: each is counted once.
    pub msg_key: String,
    pub is_sent: bool,
    pub date_unix: i64,
    pub from: String,
    pub reply_to: String,
    pub to: String,
    pub cc: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveRecipientToken<'a> {
    /// The field up to and including its last top-level `,` or `;`.
    pub committed_prefix: &'a str,
    /// What is being typed after it, trimmed.
    pub query: &'a str,
    /// The addresses already in `committed_prefix`.
    pub already_present: HashSet<String>,
}

/// The contacts in memory. A query reads no disk and allocates only its
/// few results.
#[derive(Default)]
pub struct ContactIndex {
    by_email: HashMap<String, usize>,
    entries: Vec<ContactEntry>,
}

impl ContactIndex {
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn get(&self, email_lower: &str) -> Option<&ContactEntry> {
        self.by_email.get(email_lower).map(|at| &self.entries[*at])
    }
    fn entry_mut(&mut self, addr: &ParsedAddress) -> &mut ContactEntry {
        let at = match self.by_email.get(&addr.email) {
            Some(at) => *at,
            None => {
                self.entries.push(ContactEntry::new(&addr.email, "", 0, 0, 0, 0));
                self.by_email.insert(addr.email.clone(), self.entries.len() - 1);
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[at];
        // The first name seen stays: a later header cannot rename a contact.
        if entry.display_name.is_empty() && !addr.display_name.is_empty() {
            entry.set_name(&addr.display_name);
        }
        entry
    }
    /// The person sent a message to `addr` at `ts_unix`.
    pub fn upsert_outgoing(&mut self, addr: &ParsedAddress, ts_unix: i64) -> ContactEntry {
        let entry = self.entry_mut(addr);
        entry.sent_count += 1;
        entry.last_sent_at = entry.last_sent_at.max(ts_unix);
        entry.clone()
    }
    /// `addr` sent the person a message at `ts_unix`.
    pub fn upsert_incoming(&mut self, addr: &ParsedAddress, ts_unix: i64) -> ContactEntry {
        let entry = self.entry_mut(addr);
        entry.received_count += 1;
        entry.last_received_at = entry.last_received_at.max(ts_unix);
        entry.clone()
    }
    /// An entry read back from the store; replaces one with the same address.
    pub fn insert_loaded(&mut self, entry: ContactEntry) {
        match self.by_email.get(&entry.email) {
            Some(at) => self.entries[*at] = entry,
            None => {
                self.by_email.insert(entry.email.clone(), self.entries.len());
                self.entries.push(entry);
            }
        }
    }

    /// Suggestions for what is being typed at the end of a `To` or `Cc`
    /// field, without the addresses the field already has.
    pub fn suggest_for_field(
        &self,
        field_text: &str,
        allow_empty_query: bool,
        now_unix: i64,
        limit: usize,
    ) -> Vec<ContactSuggestion> {
        let token = extract_active_token(field_text);
        self.suggest(token.query, &token.already_present, allow_empty_query, now_unix, limit)
    }

    /// The best `limit` matches of `raw_query`. Order: tier (sent-to first),
    /// then how well the query matches, then frequency weighted by recency,
    /// then the latest mail, then the address.
    pub fn suggest(
        &self,
        raw_query: &str,
        exclude_emails: &HashSet<String>,
        allow_empty_query: bool,
        now_unix: i64,
        limit: usize,
    ) -> Vec<ContactSuggestion> {
        let query = makepad_search::fold(raw_query.trim());
        let limit = if limit == 0 { DEFAULT_SUGGEST_LIMIT } else { limit };
        if query.is_empty() && !allow_empty_query {
            return Vec::new();
        }
        let mut top: Vec<(_, &ContactEntry)> = Vec::with_capacity(limit + 1);
        for entry in &self.entries {
            if exclude_emails.contains(&entry.email) {
                continue;
            }
            let Some(quality) = entry.match_quality(&query) else { continue };
            let key = (entry.tier(), quality, Reverse(entry.score(now_unix)), Reverse(entry.last_ts()), entry.email.as_str());
            if top.len() == limit && key >= top[limit - 1].0 {
                continue;
            }
            let at = top.partition_point(|(have, _)| *have <= key);
            top.insert(at, (key, entry));
            top.truncate(limit);
        }
        top.into_iter()
            .map(|(_, entry)| ContactSuggestion {
                email: entry.email.clone(),
                display_name: entry.display_name.clone(),
                formatted: entry.format_recipient(),
                tier: entry.tier(),
                sent_count: entry.sent_count,
                received_count: entry.received_count,
            })
            .collect()
    }
}

/// One address as it was written: the name unquoted, the addr-spec in the
/// case it was typed in.
pub(crate) struct WrittenAddress {
    pub display: String,
    pub spec: String,
}

/// The pieces of an address list between its top-level `,` and `;`: a
/// separator inside quotes or angle brackets belongs to its address. Each
/// piece comes with the offset just past its separator.
fn split_entries(raw: &str) -> Vec<(&str, usize)> {
    let mut entries = Vec::new();
    let (mut quoted, mut escaped, mut angle) = (false, false, false);
    let mut start = 0;
    for (at, c) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' | ';' if !quoted && !angle => {
                entries.push((&raw[start..at], at + 1));
                start = at + 1;
            }
            _ => {}
        }
    }
    entries.push((&raw[start..], raw.len()));
    entries
}

/// The first `<…>` outside quotes: where it opens and closes.
fn find_angle(text: &str) -> Option<(usize, usize)> {
    let (mut quoted, mut escaped) = (false, false);
    let mut open = None;
    for (at, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '<' if !quoted && open.is_none() => open = Some(at),
            '>' if !quoted => return open.map(|open| (open, at)),
            _ => {}
        }
    }
    None
}

fn tidy_name(name: &str, spec: &str) -> String {
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(MAX_DISPLAY_NAME_CHARS).collect();
    // A name that only repeats the address says nothing.
    if name.eq_ignore_ascii_case(spec) {
        String::new()
    } else {
        name
    }
}

/// The name written before an address. In a header that was read, bare
/// addresses may come before it (a `To` and a `Cc` joined by a space):
/// those go to `out`. A quoted name is then taken whole. `None` for a typed
/// field (`written`) whose name holds an address outside quotes: what looks
/// like one recipient would go to two.
fn take_display(before: &str, out: &mut Vec<WrittenAddress>, written: bool) -> Option<String> {
    let mut text = before.trim();
    if written {
        let unquoted = match text.strip_prefix('"') {
            Some(rest) => {
                let mut escaped = false;
                let end = rest.char_indices().find(|(_, c)| {
                    let closes = *c == '"' && !escaped;
                    escaped = *c == '\\' && !escaped;
                    closes
                });
                end.map_or("", |(at, _)| &rest[at + 1..])
            }
            None => text,
        };
        if unquoted.contains('@') {
            return None;
        }
    }
    while !written && !text.starts_with('"') {
        let token = text.split_whitespace().next().unwrap_or("");
        if validate_email_addr(token).is_none() {
            break;
        }
        out.push(WrittenAddress { display: String::new(), spec: token.to_owned() });
        text = text[token.len()..].trim_start();
    }
    if let Some(rest) = text.strip_prefix('"') {
        let (mut name, mut escaped, mut tail) = (String::new(), false, "");
        for (at, c) in rest.char_indices() {
            if escaped {
                name.push(c);
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                tail = &rest[at + 1..];
                break;
            } else {
                name.push(c);
            }
        }
        if !tail.trim().is_empty() {
            name.push(' ');
            name.push_str(tail.trim());
        }
        return Some(name);
    }
    Some(text.split_whitespace().collect::<Vec<_>>().join(" ").replace('"', ""))
}

/// Read one piece of an address list into `out`. False when any part of it
/// is not an address this app understands; `out` may then hold the parts
/// that were. `written` is a field the person typed, read strictly.
fn parse_entry(entry: &str, out: &mut Vec<WrittenAddress>, written: bool) -> bool {
    if entry.chars().any(|c| c.is_control()) {
        return false;
    }
    let mut rest = entry.trim();
    let mut clean = true;
    while !rest.is_empty() {
        let Some((open, close)) = find_angle(rest) else {
            // No name: bare addresses, one or several separated by spaces.
            for token in rest.split_whitespace() {
                match validate_email_addr(token) {
                    Some(_) => out.push(WrittenAddress { display: String::new(), spec: token.to_owned() }),
                    None => clean = false,
                }
            }
            break;
        };
        let spec = rest[open + 1..close].trim();
        match (take_display(&rest[..open], out, written), validate_email_addr(spec)) {
            (Some(display), Some(_)) => out.push(WrittenAddress { display: tidy_name(&display, spec), spec: spec.to_owned() }),
            _ => clean = false,
        }
        rest = rest[close + 1..].trim();
    }
    clean
}

fn dedup(found: Vec<WrittenAddress>) -> Vec<WrittenAddress> {
    let mut out: Vec<WrittenAddress> = Vec::with_capacity(found.len());
    for address in found {
        match out.iter_mut().find(|have| have.spec.eq_ignore_ascii_case(&address.spec)) {
            Some(have) if have.display.is_empty() => have.display = address.display,
            Some(_) => {}
            None => out.push(address),
        }
    }
    out
}

fn parsed(found: Vec<WrittenAddress>) -> Vec<ParsedAddress> {
    dedup(found)
        .into_iter()
        .map(|address| ParsedAddress { display_name: address.display, email: address.spec.to_ascii_lowercase() })
        .collect()
}

/// The addresses of a header or a typed field, each once. Understands
/// `"Doe, Jane" <jane@x.com>`, `,` and `;` between addresses, and the older
/// space-joined `a@b.com c@d.com`. A piece that is not an address is left
/// out whole.
pub fn parse_address_list(raw: &str) -> Vec<ParsedAddress> {
    let mut found = Vec::new();
    for (entry, _) in split_entries(raw) {
        let mut own = Vec::new();
        if parse_entry(entry, &mut own, false) {
            found.append(&mut own);
        }
    }
    parsed(found)
}

/// The addresses of an outgoing `To` or `Cc` as written, or which piece of
/// it cannot be sent to.
pub(crate) fn written_recipients(field_name: &str, raw: &str, require_non_empty: bool) -> Result<Vec<WrittenAddress>, String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err(format!("{field_name} cannot contain line breaks or control characters"));
    }
    let mut found = Vec::new();
    for (entry, _) in split_entries(raw) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let before = found.len();
        if !parse_entry(entry, &mut found, true) || found.len() == before {
            return Err(format!("{field_name} has an address Mail cannot send to: {entry}"));
        }
    }
    if require_non_empty && found.is_empty() {
        return Err("Add at least one recipient".into());
    }
    Ok(dedup(found))
}

/// Check a `To` or `Cc` before sending. The error names the piece that is
/// not an address.
pub fn validate_recipient_list(field_name: &str, raw: &str, require_non_empty: bool) -> Result<Vec<ParsedAddress>, String> {
    written_recipients(field_name, raw, require_non_empty).map(parsed)
}

/// `local@domain` in lower case when `raw` is an address mail can be sent
/// to: ASCII, at most 254 bytes, a dot-atom local part of at most 64, and a
/// domain of two or more labels of letters, digits and hyphens.
pub fn validate_email_addr(raw: &str) -> Option<String> {
    let spec = raw.trim();
    if spec.is_empty() || spec.len() > 254 || !spec.is_ascii() {
        return None;
    }
    let (local, domain) = spec.split_once('@')?;
    let atom = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~-.".contains(&b);
    if local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !local.bytes().all(atom)
    {
        return None;
    }
    let mut labels = 0;
    for label in domain.split('.') {
        let valid = (1..=63).contains(&label.len())
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-');
        if !valid {
            return None;
        }
        labels += 1;
    }
    (labels >= 2).then(|| spec.to_ascii_lowercase())
}

/// Whether an address belongs to a machine: mail to it is rarely wanted, so
/// it is suggested after every person.
pub fn is_automated_address(email_lower: &str) -> bool {
    let local = email_lower.split('@').next().unwrap_or(email_lower);
    const ANYWHERE: [&str; 20] = [
        "noreply",
        "no-reply",
        "no_reply",
        "donotreply",
        "do-not-reply",
        "do_not_reply",
        "mailer-daemon",
        "postmaster",
        "bounce",
        "notification",
        "automated",
        "autoreply",
        "auto-reply",
        "newsletter",
        "digest",
        "alerts",
        "robot",
        "unsubscribe",
        // VERP and SRS return paths.
        "srs0=",
        "prvs=",
    ];
    ANYWHERE.iter().any(|mark| local.contains(mark)) || words(local).any(|word| word == "bot")
}

/// What is being typed at the end of a multi-recipient field.
pub fn extract_active_token(field_text: &str) -> ActiveRecipientToken<'_> {
    let entries = split_entries(field_text);
    let split = if entries.len() > 1 { entries[entries.len() - 2].1 } else { 0 };
    let committed_prefix = &field_text[..split];
    ActiveRecipientToken {
        committed_prefix,
        query: field_text[split..].trim(),
        already_present: parse_address_list(committed_prefix).into_iter().map(|address| address.email).collect(),
    }
}

/// The field with what was being typed replaced by `formatted_recipient`
/// and a separator, ready for the next address.
pub fn apply_accepted_suggestion(field_text: &str, formatted_recipient: &str) -> String {
    let prefix = extract_active_token(field_text).committed_prefix;
    let gap = if prefix.is_empty() || prefix.ends_with(char::is_whitespace) { "" } else { " " };
    format!("{prefix}{gap}{formatted_recipient}, ")
}

pub enum ContactSeedMsg {
    Batch(Vec<ContactObservation>),
    /// Every listed message was read; `fetched` of them were new.
    Done { fetched: usize },
    /// Cancelled or failed: the next start seeds again.
    Stopped,
}

/// Reads the recipients of the account's most recent sent messages, once,
/// so that suggestions work before the person has sent anything from here.
/// Its requests share the account's quota, backoff and cancellation.
pub struct SentContactSeeder {
    pub rx: mpsc::Receiver<ContactSeedMsg>,
    cancel: CancelToken,
    finished: Arc<AtomicBool>,
}

impl SentContactSeeder {
    /// `already_seen` are message keys the store has counted before.
    pub fn spawn(client: Arc<GmailClient>, already_seen: HashSet<String>) -> Self {
        let (tx, rx) = mpsc::channel();
        let cancel = CancelToken::new();
        let finished = Arc::new(AtomicBool::new(false));
        let (thread_cancel, thread_finished, failed) = (cancel.clone(), finished.clone(), tx.clone());
        // The seeder's own token reaches its requests and their waits, so a
        // cancel ends a request in flight or a pause Google asked for.
        let client = client.with_cancel(cancel.clone());
        let spawned = std::thread::Builder::new().name("mail-contact-seed".into()).spawn(move || {
            let send = |message| {
                if tx.send(message).is_ok() {
                    makepad_widgets::SignalToUI::set_ui_signal();
                }
            };
            let end = match seed(&client, &already_seen, &thread_cancel, &send) {
                Ok(fetched) => ContactSeedMsg::Done { fetched },
                Err(_) => ContactSeedMsg::Stopped,
            };
            send(end);
            thread_finished.store(true, Ordering::Release);
        });
        if spawned.is_err() {
            let _ = failed.send(ContactSeedMsg::Stopped);
            finished.store(true, Ordering::Release);
        }
        Self { rx, cancel, finished }
    }
    /// Stop now: a request in flight and a wait for quota end with it.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

impl Drop for SentContactSeeder {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn seed(
    client: &GmailClient,
    already_seen: &HashSet<String>,
    cancel: &CancelToken,
    send: &dyn Fn(ContactSeedMsg),
) -> Result<usize, GmailError> {
    let labels = parse::LabelMap::new();
    let (mut listed, mut fetched) = (0, 0);
    let mut page_token: Option<String> = None;
    let mut batch = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Err(GmailError::Cancelled);
        }
        let page = client.list_messages_page(Some("SENT"), None, SENT_SEED_MAX_MESSAGES as u32, page_token.as_deref())?;
        let next = page.next_page_token;
        for id in page.ids {
            if cancel.is_cancelled() {
                return Err(GmailError::Cancelled);
            }
            if listed == SENT_SEED_MAX_MESSAGES {
                break;
            }
            listed += 1;
            if already_seen.contains(&id) {
                continue;
            }
            let json = match client.get_metadata(&id) {
                Ok(json) => json,
                // Deleted since it was listed.
                Err(GmailError::NotFound) => continue,
                Err(error) => return Err(error),
            };
            // A message this client cannot read names no recipients.
            let Ok(message) = parse::parse_metadata_message(&json, &labels) else { continue };
            fetched += 1;
            batch.push(ContactObservation {
                msg_key: id,
                is_sent: true,
                date_unix: message.date,
                from: message.from,
                reply_to: message.reply_to,
                to: message.to,
                cc: message.cc,
            });
            if batch.len() == SENT_SEED_CHUNK_SIZE {
                send(ContactSeedMsg::Batch(std::mem::take(&mut batch)));
            }
        }
        page_token = next;
        if page_token.is_none() || listed == SENT_SEED_MAX_MESSAGES {
            break;
        }
    }
    if !batch.is_empty() {
        send(ContactSeedMsg::Batch(batch));
    }
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::client::tests::{test_client, API};
    use crate::gmail::testutil::{MockResponse, MockServer};
    use std::time::Duration;

    const DAY: i64 = 86_400;
    const NOW: i64 = 1_800_000_000;

    fn address(name: &str, email: &str) -> ParsedAddress {
        ParsedAddress { display_name: name.into(), email: email.into() }
    }

    fn emails(found: &[ContactSuggestion]) -> Vec<&str> {
        found.iter().map(|suggestion| suggestion.email.as_str()).collect()
    }

    #[test]
    fn parse_address_list_handles_quoted_commas_semicolons_and_legacy_spaces() {
        assert_eq!(
            parse_address_list("\"Doe, Jane\" <Jane@Example.COM>; Bob Smith <bob@x.org>, bare@y.net"),
            [address("Doe, Jane", "jane@example.com"), address("Bob Smith", "bob@x.org"), address("", "bare@y.net")]
        );
        // `To` and `Cc` joined by a space, as the index has kept them.
        assert_eq!(
            parse_address_list("user@gmail.com jerry@example.test"),
            [address("", "user@gmail.com"), address("", "jerry@example.test")]
        );
        assert_eq!(
            parse_address_list("Ann Lee <ann@x.org>, bob@y.net Cy \"the\" Young <cy@z.io> ann@x.org"),
            [address("Ann Lee", "ann@x.org"), address("", "bob@y.net"), address("Cy the Young", "cy@z.io")],
            "each address once, with the name it was first given"
        );
        assert_eq!(parse_address_list("\"a@x.org\" <a@x.org>, <B@X.org>,, "), [address("", "a@x.org"), address("", "b@x.org")]);
        assert_eq!(
            parse_address_list("\"Quote \\\" and \\\\ slash\" <q@x.org>"),
            [address("Quote \" and \\ slash", "q@x.org")]
        );
        for wrong in ["not-an-email", "a@b", "evil\r\n@x.com", "<a@x.com", "a@@x.com", ".a@x.com", "a..b@x.com", "a@-x.com", "a@x_y.com", "ü@x.com"] {
            assert!(parse_address_list(wrong).is_empty(), "{wrong:?} is not an address");
            assert!(validate_recipient_list("To", wrong, true).is_err(), "{wrong:?} cannot be sent to");
        }
        // An address typed as a name would make one recipient two: a header
        // that was read may hold it, a field that is sent may not.
        let two = "old@corp.com <new@corp.com>";
        assert_eq!(parse_address_list(two), [address("", "old@corp.com"), address("", "new@corp.com")]);
        assert!(validate_recipient_list("To", two, true).unwrap_err().contains(two), "an address outside quotes is no name");
        assert!(validate_recipient_list("Cc", "\"Ann\" old@corp.com <new@corp.com>", false).is_err());
        assert_eq!(
            validate_recipient_list("To", "\"old@corp.com\" <new@corp.com>, a@x.org b@y.net", true),
            Ok(vec![address("old@corp.com", "new@corp.com"), address("", "a@x.org"), address("", "b@y.net")]),
            "a quoted name may hold anything, and addresses typed apart stay apart"
        );
        // One bad piece does not hide the good ones from the index, but stops a send.
        assert_eq!(parse_address_list("ann@x.org, nobody, bob@y.net"), [address("", "ann@x.org"), address("", "bob@y.net")]);
        let error = validate_recipient_list("Cc", "ann@x.org, nobody, bob@y.net", false).unwrap_err();
        assert!(error.contains("Cc") && error.contains("nobody") && !error.contains("ann@"), "{error}");
        assert_eq!(validate_recipient_list("To", " ; ", true).unwrap_err(), "Add at least one recipient");
        assert_eq!(validate_recipient_list("Cc", "", false), Ok(Vec::new()));
        assert_eq!(validate_recipient_list("To", "Ann <Ann@X.org>; ann@x.org", true), Ok(vec![address("Ann", "ann@x.org")]));
        assert_eq!(validate_email_addr(" First.Last+tag@Sub.Example.org "), Some("first.last+tag@sub.example.org".into()));
        assert_eq!(validate_email_addr(&format!("{}@x.org", "a".repeat(65))), None, "a local part of 65 bytes");
        assert_eq!(format_recipient("Doe, Jane", "jane@x.org"), "\"Doe, Jane\" <jane@x.org>");
        assert_eq!(format_recipient("Zoë Müller", "zoe@x.org"), "Zoë Müller <zoe@x.org>");
        assert_eq!(format_recipient(" ", "zoe@x.org"), "zoe@x.org");
    }

    #[test]
    fn outgoing_strictly_ranks_before_incoming_and_penalizes_bots() {
        let mut index = ContactIndex::default();
        // Written to once, three years ago.
        index.upsert_outgoing(&address("Alice Old", "alice.old@example.org"), NOW - 1100 * DAY);
        // Five hundred recent messages from a person, and two hundred from a machine.
        index.insert_loaded(ContactEntry::new("alice.heavy@example.org", "Alice Heavy", 0, 0, 500, NOW - DAY));
        index.insert_loaded(ContactEntry::new("noreply@alice-co.com", "Alice Co", 0, 0, 200, NOW - 3600));
        let found = index.suggest("alice", &HashSet::new(), false, NOW, 8);
        assert_eq!(emails(&found), ["alice.old@example.org", "alice.heavy@example.org", "noreply@alice-co.com"]);
        assert_eq!(
            found.iter().map(|suggestion| suggestion.tier).collect::<Vec<_>>(),
            [ContactTier::Outgoing, ContactTier::IncomingHuman, ContactTier::IncomingAutomated]
        );
        assert_eq!((found[0].sent_count, found[0].formatted.as_str()), (1, "Alice Old <alice.old@example.org>"));
        // A machine the person did write to is a correspondent like any other.
        index.upsert_outgoing(&address("", "noreply@alice-co.com"), NOW);
        assert_eq!(emails(&index.suggest("alice", &HashSet::new(), false, NOW, 8))[..2], ["noreply@alice-co.com", "alice.old@example.org"]);
        for bot in ["no-reply@x.org", "mailer-daemon@x.org", "bounces+123=a@x.org", "srs0=ab=cd@x.org", "build-bot@x.org", "newsletter@x.org", "notifications@x.org"] {
            assert!(is_automated_address(bot), "{bot}");
        }
        for person in ["abbot@x.org", "robin@x.org", "reply@x.org", "botha@x.org"] {
            assert!(!is_automated_address(person), "{person}");
        }
    }

    #[test]
    fn ranking_tiebreaks_prefix_recency_exclusions_and_active_token() {
        let mut index = ContactIndex::default();
        for (email, name, received, last) in [
            ("sm@example.org", "SM", 1, NOW - DAY),
            ("smart@example.org", "Carol Jones", 1, NOW - DAY),
            ("alice@x.com", "Alice Smith", 1, NOW - DAY),
            ("billing@smiths.example", "Accounts", 1, NOW - DAY),
        ] {
            index.insert_loaded(ContactEntry::new(email, name, 0, 0, received, last));
        }
        let none = HashSet::new();
        // Exact, then a prefix of the name or local part, then a word, then anywhere.
        assert_eq!(emails(&index.suggest("SM", &none, false, NOW, 8)), ["sm@example.org", "smart@example.org", "alice@x.com", "billing@smiths.example"]);
        assert_eq!(emails(&index.suggest("al sm", &none, false, NOW, 8)), ["alice@x.com"], "every word of the query starts a word");
        assert_eq!(emails(&index.suggest("smiths", &none, false, NOW, 8)), ["billing@smiths.example"], "a domain is found");
        assert!(index.suggest("  ", &none, false, NOW, 8).is_empty() && index.suggest("nobody", &none, true, NOW, 8).is_empty());

        // Within a tier and a match quality: often and lately beats seldom or long ago.
        let mut index = ContactIndex::default();
        for (email, sent, last) in [
            ("bo.seldom@x.org", 2, NOW - DAY),
            ("bo.often@x.org", 40, NOW - 2 * DAY),
            ("bo.dusty@x.org", 40, NOW - 720 * DAY),
            ("bo.twin-b@x.org", 3, NOW - 9 * DAY),
            ("bo.twin-a@x.org", 3, NOW - 9 * DAY),
        ] {
            index.insert_loaded(ContactEntry::new(email, "", sent, last, 0, 0));
        }
        index.insert_loaded(ContactEntry::new("bo.reader@x.org", "", 0, 0, 900, NOW));
        let order = emails(&index.suggest("bo", &none, false, NOW, 8)).join(" ");
        assert_eq!(order, "bo.often@x.org bo.dusty@x.org bo.twin-a@x.org bo.twin-b@x.org bo.seldom@x.org bo.reader@x.org");
        assert_eq!(emails(&index.suggest("", &none, true, NOW, 2)), ["bo.often@x.org", "bo.dusty@x.org"], "an empty query lists the most written to");

        // Only what is typed after the last separator is completed, and never to an address already there.
        index.insert_loaded(ContactEntry::new("alice@x.com", "Alice", 9, NOW, 0, 0));
        index.insert_loaded(ContactEntry::new("alan@x.com", "Alan", 1, NOW, 0, 0));
        let field = "Alice <alice@x.com>, al";
        let token = extract_active_token(field);
        assert_eq!((token.committed_prefix, token.query), ("Alice <alice@x.com>,", "al"));
        assert!(token.already_present.contains("alice@x.com") && token.already_present.len() == 1);
        assert_eq!(emails(&index.suggest_for_field(field, false, NOW, 8)), ["alan@x.com"]);
        assert_eq!(apply_accepted_suggestion(field, "Alan <alan@x.com>"), "Alice <alice@x.com>, Alan <alan@x.com>, ");
        assert_eq!(apply_accepted_suggestion("al", "Alan <alan@x.com>"), "Alan <alan@x.com>, ");
        // A separator inside a quoted name or an address does not end the token.
        let token = extract_active_token("bob@x.org; \"Doe, Ja");
        assert_eq!((token.committed_prefix, token.query), ("bob@x.org;", "\"Doe, Ja"));
        assert_eq!(extract_active_token("a@x.org, ").query, "");
        assert_eq!(emails(&index.suggest_for_field("alice@x.com, ", true, NOW, 1)), ["bo.often@x.org"]);
    }

    #[test]
    fn suggest_5000_contacts_under_budget() {
        let mut index = ContactIndex::default();
        for n in 0..5000u64 {
            let outgoing = n % 5 == 0;
            let (sent, received) = if outgoing { (1 + n % 7, 0) } else { (0, 1 + n % 11) };
            let stamp = NOW - (n as i64 % 400) * DAY;
            index.insert_loaded(ContactEntry::new(
                &format!("person{n:04}@corp{}.example", n % 13),
                &format!("Person {n:04} Mar{}", n % 3),
                sent,
                if outgoing { stamp } else { 0 },
                received,
                if outgoing { 0 } else { stamp },
            ));
        }
        assert_eq!(index.len(), 5000);
        let found = index.suggest_for_field("person0000@corp0.example, mar", false, NOW, DEFAULT_SUGGEST_LIMIT);
        // The same answer by sorting everything that matches.
        let mut expected: Vec<&ContactEntry> = index
            .entries
            .iter()
            .filter(|entry| entry.email != "person0000@corp0.example" && entry.match_quality("mar").is_some())
            .collect();
        expected.sort_by_key(|entry| (entry.tier(), entry.match_quality("mar"), Reverse(entry.score(NOW)), Reverse(entry.last_ts()), entry.email.as_str()));
        assert_eq!(expected.len(), 4999);
        assert_eq!(emails(&found), expected[..8].iter().map(|entry| entry.email.as_str()).collect::<Vec<_>>());
        assert!(found.iter().all(|suggestion| suggestion.tier == ContactTier::Outgoing), "a thousand sent-to contacts fill the list");
        assert_eq!(found, index.suggest_for_field("person0000@corp0.example, mar", false, NOW, 0), "the same every time; 0 asks for the default 8");
    }

    fn sent_metadata(id: &str, to: &str, cc: &str) -> String {
        format!(
            r#"{{"id":"{id}","threadId":"t-{id}","labelIds":["SENT"],"snippet":"s","internalDate":"1733300000000",
            "payload":{{"headers":[{{"name":"From","value":"user@gmail.com"}},{{"name":"To","value":"{to}"}},{{"name":"Cc","value":"{cc}"}},{{"name":"Subject","value":"S"}}]}}}}"#
        )
    }

    #[test]
    fn sent_seeder_fetches_sent_headers_skips_seen_and_marks_done() {
        let server = MockServer::start(|request| match request.path().strip_prefix(API).unwrap_or("") {
            "/messages" => MockResponse::json(200, r#"{"messages":[{"id":"s1"},{"id":"s2"},{"id":"s3"},{"id":"s4"}]}"#),
            "/messages/s1" => MockResponse::json(200, &sent_metadata("s1", "Ann Lee <ann@example.test>", "cy@example.test")),
            "/messages/s3" => MockResponse::json(200, &sent_metadata("s3", "bob@example.test", "")),
            // Deleted between the listing and the read.
            _ => MockResponse::json(404, "{}"),
        });
        let seeder = SentContactSeeder::spawn(test_client(&server.url, "at-1"), HashSet::from(["s2".to_owned()]));
        let mut seen = Vec::new();
        let fetched = loop {
            match seeder.rx.recv_timeout(Duration::from_secs(20)).expect("the seeder ends") {
                ContactSeedMsg::Batch(batch) => seen.extend(batch),
                ContactSeedMsg::Done { fetched } => break fetched,
                ContactSeedMsg::Stopped => panic!("the seeder stopped early"),
            }
        };
        let list = server.requests().into_iter().find(|request| request.path().ends_with("/messages")).unwrap();
        assert_eq!(list.target, format!("{API}/messages?maxResults=250&includeSpamTrash=false&labelIds=SENT"));
        assert_eq!(server.count("GET", &format!("{API}/messages/s")), 3, "s2 was counted before and is not read again");
        assert_eq!(server.count("GET", &format!("{API}/messages/s2")), 0);
        assert_eq!(fetched, 2);
        assert_eq!(seen.iter().map(|obs| (obs.msg_key.as_str(), obs.is_sent)).collect::<Vec<_>>(), [("s1", true), ("s3", true)]);
        assert_eq!((seen[0].to.as_str(), seen[0].cc.as_str(), seen[0].date_unix), ("Ann Lee <ann@example.test> cy@example.test", "cy@example.test", 1733300000));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !seeder.is_finished() {
            assert!(std::time::Instant::now() < deadline, "the seeder's thread ends");
            std::thread::sleep(Duration::from_millis(1));
        }

        // A server that fails is not taken for a finished seeding.
        let server = MockServer::start(|_| MockResponse::json(400, r#"{"error":{"code":400,"message":"no"}}"#));
        let seeder = SentContactSeeder::spawn(test_client(&server.url, "at-1"), HashSet::new());
        assert!(matches!(seeder.rx.recv_timeout(Duration::from_secs(20)), Ok(ContactSeedMsg::Stopped)));

        // A cancel ends a request that is still waiting for its answer.
        let server = MockServer::start(|_| {
            std::thread::sleep(Duration::from_secs(3));
            MockResponse::json(200, r#"{"messages":[]}"#)
        });
        let seeder = SentContactSeeder::spawn(test_client(&server.url, "at-1"), HashSet::new());
        // The server records a request once it has answered; this one is sent by now.
        std::thread::sleep(Duration::from_millis(300));
        let began = std::time::Instant::now();
        seeder.cancel();
        assert!(matches!(seeder.rx.recv_timeout(Duration::from_secs(2)), Ok(ContactSeedMsg::Stopped)));
        assert!(began.elapsed() < Duration::from_secs(2), "the cancel did not wait for the answer: {:?}", began.elapsed());
    }
}
