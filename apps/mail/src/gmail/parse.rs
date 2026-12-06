//! Gmail's JSON answers as this app's types. Every body is parsed with the
//! deep-nesting limit (a MIME tree nests far past the default of 8), and
//! HTML only ever leaves here through `presentation::sanitize`.
use super::encoding::base64url_decode;
use crate::{
    mime,
    source::{AttachmentRef, MailListHeaders, MailMessage},
};
use makepad_strict_json::{parse_depth, Value, TOOL_JSON_DEPTH};
use std::collections::HashMap;

/// User label id → its name as Gmail shows it (`Parent/Child`).
pub type LabelMap = HashMap<String, String>;

pub(super) const MAX_PART_DEPTH: usize = 32;
const MAX_PARTS: usize = 4096;

pub fn parse_json(bytes: &[u8]) -> Result<Value, String> {
    parse_depth(bytes, TOOL_JSON_DEPTH).map_err(|error| format!("Invalid JSON: {error}"))
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// A value Gmail writes as a string or as a number (ids, sizes, dates).
fn number_text(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::Str(text) if !text.is_empty() => Some(text.clone()),
        Value::Int(number) => Some(number.to_string()),
        _ => None,
    }
}

fn strings(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Gmail escapes its snippets for HTML; the list shows plain text.
pub fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest[1..].find(';').filter(|end| *end <= 10).and_then(|end| {
            let name = &rest[1..1 + end];
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                _ => {
                    let code = match name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => name.strip_prefix('#')?.parse().ok()?,
                    };
                    char::from_u32(code).filter(|c| !c.is_control())?
                }
            };
            Some((c, end + 2))
        });
        match decoded {
            Some((c, used)) => {
                out.push(c);
                rest = &rest[used..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub struct Profile {
    pub email: String,
    pub history_id: String,
    /// Every message of the account, All Mail included.
    pub messages_total: u64,
}

pub fn parse_profile(bytes: &[u8]) -> Result<Profile, String> {
    let value = parse_json(bytes)?;
    let email = text(&value, "emailAddress").to_owned();
    let history_id = number_text(&value, "historyId").ok_or("The Gmail profile has no history position")?;
    if email.is_empty() {
        return Err("The Gmail profile has no address".into());
    }
    let messages_total = value.get("messagesTotal").and_then(Value::as_u64).unwrap_or(0);
    Ok(Profile { email, history_id, messages_total })
}

/// The user's own labels. System labels have fixed ids and need no names.
pub fn parse_labels(bytes: &[u8]) -> Result<LabelMap, String> {
    let value = parse_json(bytes)?;
    let mut map = LabelMap::new();
    for label in value.get("labels").and_then(Value::as_arr).unwrap_or(&[]) {
        let (id, name) = (text(label, "id"), text(label, "name"));
        if text(label, "type").eq_ignore_ascii_case("user") && !id.is_empty() && !name.is_empty() {
            map.insert(id.to_owned(), name.to_owned());
        }
    }
    Ok(map)
}

/// One page of a message listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageListPage {
    /// Newest first.
    pub ids: Vec<String>,
    pub next_page_token: Option<String>,
    /// Gmail's guess at how many messages the whole listing has.
    pub result_size_estimate: Option<u64>,
}

pub fn parse_message_list_page(bytes: &[u8]) -> Result<MessageListPage, String> {
    let value = parse_json(bytes)?;
    let ids = value
        .get("messages")
        .and_then(Value::as_arr)
        .unwrap_or(&[])
        .iter()
        .map(|message| text(message, "id").to_owned())
        .filter(|id| !id.is_empty())
        .collect();
    Ok(MessageListPage {
        ids,
        next_page_token: number_text(&value, "nextPageToken"),
        result_size_estimate: value.get("resultSizeEstimate").and_then(Value::as_u64),
    })
}

/// Message ids of one list page, newest first, and the next page's token.
pub fn parse_message_list(bytes: &[u8]) -> Result<(Vec<String>, Option<String>), String> {
    parse_message_list_page(bytes).map(|page| (page.ids, page.next_page_token))
}

/// How many messages carry a label (`labels.get`).
pub fn parse_label_total(bytes: &[u8]) -> Result<u64, String> {
    parse_json(bytes)?.get("messagesTotal").and_then(Value::as_u64).ok_or_else(|| "The Gmail label has no message count".to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryEvent {
    Added { id: String },
    Deleted { id: String },
    Labels {
        id: String,
        added: Vec<String>,
        removed: Vec<String>,
        /// The message's labels after the change, when Gmail includes them.
        current: Option<Vec<String>>,
    },
}

pub struct HistoryPage {
    /// In the order they happened.
    pub events: Vec<HistoryEvent>,
    pub next_page_token: Option<String>,
    pub history_id: Option<String>,
}

pub fn parse_history(bytes: &[u8]) -> Result<HistoryPage, String> {
    let value = parse_json(bytes)?;
    let mut events = Vec::new();
    for record in value.get("history").and_then(Value::as_arr).unwrap_or(&[]) {
        let items = |key: &str| record.get(key).and_then(Value::as_arr).unwrap_or(&[]).iter();
        let id_of = |item: &Value| {
            item.get("message").map(|message| text(message, "id").to_owned()).filter(|id| !id.is_empty())
        };
        for item in items("messagesAdded") {
            events.extend(id_of(item).map(|id| HistoryEvent::Added { id }));
        }
        for item in items("messagesDeleted") {
            events.extend(id_of(item).map(|id| HistoryEvent::Deleted { id }));
        }
        for (key, is_add) in [("labelsAdded", true), ("labelsRemoved", false)] {
            for item in items(key) {
                let Some(id) = id_of(item) else { continue };
                let changed = strings(item, "labelIds");
                let current = item
                    .get("message")
                    .filter(|message| message.get("labelIds").is_some())
                    .map(|message| strings(message, "labelIds"));
                let (added, removed) = if is_add { (changed, Vec::new()) } else { (Vec::new(), changed) };
                events.push(HistoryEvent::Labels { id, added, removed, current });
            }
        }
    }
    Ok(HistoryPage {
        events,
        next_page_token: number_text(&value, "nextPageToken"),
        history_id: number_text(&value, "historyId"),
    })
}

/// Where a message with these labels shows, and its flags.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedLabels {
    /// One path: Inbox, Sent, Drafts, Trash, Spam or All Mail.
    pub mailboxes: Vec<String>,
    /// Every further place, each a " / "-joined path.
    pub labels: Vec<String>,
    pub unread: bool,
    pub starred: bool,
    /// A label id was neither a system label nor in the map.
    pub unknown: bool,
}

const ALL_MAIL: &str = "All Mail";
const CATEGORIES: &str = "Categories";

/// Whether a resolved label is one this module derives from system labels
/// (as opposed to a label the person made).
pub fn is_system_place(label: &str) -> bool {
    matches!(label, "Inbox" | "Sent" | "Drafts" | "Trash" | "Spam" | ALL_MAIL)
        || label.strip_prefix(CATEGORIES).is_some_and(|rest| rest.starts_with(" / "))
}

/// Whether `id` is one of Gmail's own labels, whose meaning is fixed.
pub fn is_system_label_id(id: &str) -> bool {
    matches!(id, "INBOX" | "SENT" | "DRAFT" | "TRASH" | "SPAM" | "UNREAD" | "STARRED" | "IMPORTANT" | "CHAT")
        || id.starts_with("CATEGORY_")
}

/// Whether a label id is one the map cannot name yet (made since it was loaded).
pub fn has_unknown_labels(ids: &[String], map: &LabelMap) -> bool {
    ids.iter().any(|id| !is_system_label_id(id) && !map.contains_key(id))
}

pub fn resolve_labels(ids: &[String], map: &LabelMap) -> ResolvedLabels {
    let mut resolved = ResolvedLabels::default();
    let has = |id: &str| ids.iter().any(|have| have == id);
    resolved.unread = has("UNREAD");
    resolved.starred = has("STARRED");
    // Gmail shows a deleted or junk message nowhere else.
    for (id, name) in [("TRASH", "Trash"), ("SPAM", "Spam")] {
        if has(id) {
            resolved.mailboxes = vec![name.to_owned()];
            return resolved;
        }
    }
    let mut places: Vec<String> = [("DRAFT", "Drafts"), ("INBOX", "Inbox"), ("SENT", "Sent")]
        .iter()
        .filter(|(id, _)| has(id))
        .map(|(_, name)| (*name).to_owned())
        .collect();
    for id in ids {
        match id.as_str() {
            "UNREAD" | "STARRED" | "IMPORTANT" | "CHAT" | "TRASH" | "SPAM" | "DRAFT" | "INBOX" | "SENT"
            | "CATEGORY_PERSONAL" => {}
            _ => {
                if let Some(category) = id.strip_prefix("CATEGORY_") {
                    let mut name = category.to_ascii_lowercase();
                    if let Some(first) = name.get_mut(..1) {
                        first.make_ascii_uppercase();
                    }
                    places.push(format!("{CATEGORIES} / {name}"));
                } else if let Some(name) = map.get(id) {
                    let path: Vec<&str> = name.split('/').map(str::trim).filter(|part| !part.is_empty()).collect();
                    if !path.is_empty() {
                        places.push(path.join(" / "));
                    }
                } else {
                    resolved.unknown = true;
                }
            }
        }
    }
    let system = places.iter().position(|place| matches!(place.as_str(), "Drafts" | "Inbox" | "Sent"));
    resolved.mailboxes = vec![match system {
        Some(at) => places.remove(at),
        None => ALL_MAIL.to_owned(),
    }];
    resolved.labels = places;
    resolved
}

fn part_headers(part: &Value) -> Vec<(String, String)> {
    part.get("headers")
        .and_then(Value::as_arr)
        .unwrap_or(&[])
        .iter()
        .map(|header| (text(header, "name").to_ascii_lowercase(), text(header, "value").to_owned()))
        .collect()
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
    headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str()).unwrap_or("")
}

/// Everything both message formats share: ids, labels, date and headers.
fn envelope(value: &Value, map: &LabelMap, recipient_separator: &str) -> Result<MailMessage, String> {
    if text(value, "id").is_empty() {
        return Err("The Gmail message has no id".into());
    }
    let label_ids = strings(value, "labelIds");
    let resolved = resolve_labels(&label_ids, map);
    let headers = value.get("payload").map(part_headers).unwrap_or_default();
    let mut date = number_text(value, "internalDate")
        .and_then(|millis| millis.parse::<i64>().ok())
        .map_or(0, |millis| millis / 1000);
    if date == 0 {
        date = mime::parse_date(header(&headers, "date"));
    }
    let subject = mime::decode_words(header(&headers, "subject"));
    Ok(MailMessage {
        message_id: header(&headers, "message-id").to_owned(),
        subject: if subject.trim().is_empty() { "(No subject)".into() } else { subject },
        from: mime::decode_words(header(&headers, "from")),
        to: [header(&headers, "to"), header(&headers, "cc")].into_iter()
            .map(str::trim).filter(|s| !s.is_empty()).map(mime::decode_words).collect::<Vec<_>>().join(recipient_separator),
        // Trimmed and decoded like its copy at the end of `to`, so that a
        // reply can take the two apart again.
        cc: mime::decode_words(header(&headers, "cc").trim()),
        reply_to: mime::decode_words(header(&headers, "reply-to")),
        list_headers: MailListHeaders {
            reply_to: mime::decode_words(header(&headers, "reply-to")),
            sender: mime::decode_words(header(&headers, "sender")),
            return_path: header(&headers, "return-path").trim().to_owned(),
            list_id: mime::decode_words(header(&headers, "list-id")),
            list_unsubscribe: header(&headers, "list-unsubscribe").trim().to_owned(),
            precedence: header(&headers, "precedence").trim().to_owned(),
            auto_submitted: header(&headers, "auto-submitted").trim().to_owned(),
        },
        references: header(&headers, "references").to_owned(),
        date,
        mailboxes: resolved.mailboxes,
        labels: resolved.labels,
        thread_id: text(value, "threadId").to_owned(),
        unread: resolved.unread,
        starred: resolved.starred,
        label_ids,
        ..Default::default()
    })
}

/// Header-only messages feed the contacts index, whose observation format
/// combines To and Cc with a space. Mailbox rows use a recipient list instead.
pub fn parse_metadata_message(bytes: &[u8], map: &LabelMap) -> Result<MailMessage, String> {
    let value = parse_json(bytes)?;
    snippet(&value, map, " ")
}

fn snippet(value: &Value, map: &LabelMap, separator: &str) -> Result<MailMessage, String> {
    let mut message = envelope(value, map, separator)?;
    message.body = decode_entities(text(value, "snippet"));
    message.presentation = crate::presentation::plain(&message.body);
    Ok(message)
}

/// The partial full-format response used for mailbox rows omits MIME body data.
pub(super) fn parse_list_message(bytes: &[u8], map: &LabelMap) -> Result<MailMessage, String> {
    let value = parse_json(bytes)?;
    let mut message = snippet(&value, map, ", ")?;
    if let Some(payload) = value.get("payload") {
        let mut parts = Parts::default();
        walk(payload, 0, &mut parts)?;
        message.attachments = parts.attachments.iter().map(|att| att.name.clone()).collect();
        message.has_attachment = !parts.attachments.is_empty();
        message.attachment_refs = parts.attachments;
    }
    message.body_fetched = false;
    Ok(message)
}

#[derive(Default)]
struct Parts {
    count: usize,
    plain: Vec<String>,
    html: String,
    attachments: Vec<AttachmentRef>,
    /// The attachment whose inline bytes are wanted, and those bytes.
    want_inline: Option<usize>,
    inline: Option<Vec<u8>>,
}

fn part_text(part: &Value) -> Result<String, String> {
    let data = part.get("body").map(|body| text(body, "data")).unwrap_or("");
    let bytes = base64url_decode(data)?;
    let headers = part_headers(part);
    let charset = mime::parameter(header(&headers, "content-type"), "charset");
    // NUL and other controls do not belong in the index or text renderer.
    Ok(mime::decode_charset(&bytes, &charset)
        .chars()
        .filter(|c| !c.is_control() || matches!(*c, '\n' | '\t'))
        .collect())
}

fn walk(part: &Value, depth: usize, out: &mut Parts) -> Result<(), String> {
    out.count += 1;
    if depth > MAX_PART_DEPTH || out.count > MAX_PARTS {
        return Err("MIME nesting exceeds decoding limit".into());
    }
    let kind = text(part, "mimeType").to_ascii_lowercase();
    let name = text(part, "filename");
    let body = part.get("body");
    let remote_id = body.map(|body| text(body, "attachmentId")).unwrap_or("");
    if !name.is_empty() || !remote_id.is_empty() {
        // Listed, never downloaded here: the bytes are fetched on a click.
        if out.want_inline == Some(out.attachments.len()) {
            let data = body.map(|body| text(body, "data")).unwrap_or("");
            if !data.is_empty() {
                out.inline = Some(base64url_decode(data)?);
            }
        }
        out.attachments.push(AttachmentRef {
            name: if name.is_empty() { "Unnamed attachment".into() } else { name.to_owned() },
            mime_type: kind,
            size_bytes: body.and_then(|body| body.get("size")).and_then(Value::as_u64).unwrap_or(0),
            remote_id: remote_id.to_owned(),
        });
        return Ok(());
    }
    match kind.as_str() {
        "text/plain" => {
            let text = part_text(part)?;
            if !text.trim().is_empty() {
                out.plain.push(text);
            }
        }
        "text/html" => out.html.push_str(&part_text(part)?),
        _ => {
            for child in part.get("parts").and_then(Value::as_arr).unwrap_or(&[]) {
                walk(child, depth + 1, out)?;
            }
        }
    }
    Ok(())
}

/// A `format=full` message: the text, the passive presentation of its HTML,
/// and its attachments by reference.
pub fn parse_full_message(bytes: &[u8], map: &LabelMap) -> Result<MailMessage, String> {
    let value = parse_json(bytes)?;
    let mut message = envelope(&value, map, ", ")?;
    let mut parts = Parts::default();
    if let Some(payload) = value.get("payload") {
        walk(payload, 0, &mut parts)?;
    }
    message.body = if parts.plain.is_empty() { mime::html_text(&parts.html) } else { parts.plain.join("\n\n") };
    if message.body.trim().is_empty() {
        message.body = decode_entities(text(&value, "snippet"));
    }
    message.presentation = if parts.html.is_empty() {
        crate::presentation::plain(&message.body)
    } else {
        crate::presentation::sanitize(&parts.html)
    };
    message.attachments = parts.attachments.iter().map(|attachment| attachment.name.clone()).collect();
    message.has_attachment = !parts.attachments.is_empty();
    message.attachment_refs = parts.attachments;
    message.body_fetched = true;
    Ok(message)
}

/// The bytes of the `index`th attachment when the message carries them
/// inline instead of behind an attachment id.
pub fn parse_inline_attachment(bytes: &[u8], index: usize) -> Result<Option<Vec<u8>>, String> {
    let value = parse_json(bytes)?;
    let mut parts = Parts { want_inline: Some(index), ..Default::default() };
    if let Some(payload) = value.get("payload") {
        walk(payload, 0, &mut parts)?;
    }
    Ok(parts.inline)
}

/// The decoded bytes of an `attachments.get` answer.
pub fn parse_attachment(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let value = parse_json(bytes)?;
    base64url_decode(text(&value, "data"))
}

/// The id of the message a send or modify call answers with.
pub fn parse_message_id(bytes: &[u8]) -> Result<String, String> {
    let value = parse_json(bytes)?;
    Some(text(&value, "id").to_owned()).filter(|id| !id.is_empty()).ok_or_else(|| "Gmail's answer names no message".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::encoding::base64url_encode_nopad;

    fn labels() -> LabelMap {
        LabelMap::from([("Label_42".to_owned(), "Projects/Makepad".to_owned())])
    }

    #[test]
    fn full_multipart_message_sanitizes_html_and_lists_attachments_lazily() {
        let plain = base64url_encode_nopad("Hallo Zoë,\r\nthe invoice is attached.".as_bytes());
        let html = base64url_encode_nopad(
            "<html><head><style>p{color:red}</style></head><body><script>steal()</script><p>Hallo <b>Zoë</b></p><img src=\"https://tracker.invalid/px.gif\"><a href=\"https://example.test/pay\">Pay</a><a href=\"javascript:steal()\">x</a></body></html>".as_bytes(),
        );
        let json = format!(
            r#"{{"id":"m1","threadId":"t1","labelIds":["INBOX","Label_42"],"snippet":"Hallo","internalDate":"1733300000000",
            "payload":{{"mimeType":"multipart/signed","filename":"","headers":[
                {{"name":"From","value":"=?UTF-8?B?Wm/DqyBFeGFtcGxl?= <zoe@example.test>"}},{{"name":"To","value":"user@gmail.com"}},
                {{"name":"Subject","value":"Invoice"}},{{"name":"Message-ID","value":"<m1@example.test>"}}],
              "body":{{"size":0}},"parts":[{{"mimeType":"multipart/mixed","filename":"","body":{{"size":0}},"parts":[
                {{"mimeType":"multipart/related","filename":"","body":{{"size":0}},"parts":[
                  {{"mimeType":"multipart/alternative","filename":"","body":{{"size":0}},"parts":[
                    {{"mimeType":"text/plain","filename":"","headers":[{{"name":"Content-Type","value":"text/plain; charset=\"UTF-8\""}}],"body":{{"size":10,"data":"{plain}"}}}},
                    {{"mimeType":"text/html","filename":"","headers":[{{"name":"Content-Type","value":"text/html; charset=\"UTF-8\""}}],"body":{{"size":10,"data":"{html}"}}}}
                  ]}}
                ]}},
                {{"mimeType":"application/pdf","filename":"invoice.pdf","headers":[{{"name":"Content-Disposition","value":"attachment; filename=\"invoice.pdf\""}}],
                  "body":{{"attachmentId":"ANGjdJ8abc_-","size":48213}}}}
              ]}}]}}}}"#
        );
        assert!(makepad_strict_json::nesting_depth(json.as_bytes()) >= 12, "deeper than the default limit");
        assert!(makepad_strict_json::parse(json.as_bytes()).is_err(), "the default depth refuses a MIME tree");
        let message = parse_full_message(json.as_bytes(), &labels()).unwrap();
        assert_eq!(message.body, "Hallo Zoë,\nthe invoice is attached.", "the plain part is the body");
        assert!(message.presentation.contains("Hallo <b>Zoë</b>"), "{}", message.presentation);
        for gone in ["script", "steal", "img", "tracker.invalid", "style", "color:red", "javascript"] {
            assert!(!message.presentation.contains(gone), "{gone} must not reach the reader: {}", message.presentation);
        }
        assert!(message.presentation.contains("<a href=\"https://example.test/pay\">Pay</a>"), "web links stay, as links only");
        assert_eq!(message.attachments, ["invoice.pdf"]);
        assert_eq!(
            message.attachment_refs,
            [AttachmentRef {
                name: "invoice.pdf".into(),
                mime_type: "application/pdf".into(),
                size_bytes: 48213,
                remote_id: "ANGjdJ8abc_-".into(),
            }]
        );
        assert!(message.body_fetched);
        assert_eq!(message.from, "Zoë Example <zoe@example.test>");
        assert_eq!((message.thread_id.as_str(), message.message_id.as_str()), ("t1", "<m1@example.test>"));
        assert_eq!(message.mailboxes, ["Inbox"]);
        assert_eq!(message.labels, ["Projects / Makepad"]);
        assert_eq!(parse_inline_attachment(json.as_bytes(), 0).unwrap(), None, "the bytes are behind the attachment id");

        // HTML only: the text comes from the markup; a latin-1 part is decoded by its charset.
        let latin = base64url_encode_nopad(b"<p>Caf\xe9 &amp; bar</p>");
        let json = format!(
            r#"{{"id":"m2","labelIds":["SENT"],"payload":{{"mimeType":"text/html","filename":"","headers":[{{"name":"Content-Type","value":"text/html; charset=iso-8859-1"}}],"body":{{"size":9,"data":"{latin}"}}}}}}"#
        );
        let message = parse_full_message(json.as_bytes(), &labels()).unwrap();
        assert_eq!(message.body, "Café & bar");
        assert_eq!(message.presentation, "<p>Café &amp; bar</p>");
        assert_eq!((message.subject.as_str(), message.mailboxes.as_slice()), ("(No subject)", ["Sent".to_owned()].as_slice()));
        assert_eq!(
            parse_attachment(br#"{"size":3,"data":"-__-"}"#).unwrap(),
            [0xfb, 0xff, 0xfe],
            "attachment bytes are unpadded base64url"
        );
    }

    #[test]
    fn metadata_decodes_snippet_entities_and_maps_gmail_labels() {
        let json = br#"{"id":"m7","threadId":"t7","labelIds":["INBOX","UNREAD","STARRED","Label_42","CATEGORY_UPDATES","IMPORTANT"],
            "snippet":"Tom &amp; Jerry&#39;s &lt;b&gt; &quot;show&quot; &bogus; &#x41;","internalDate":"1733300000000","sizeEstimate":4096,
            "payload":{"mimeType":"multipart/alternative","headers":[
                {"name":"From","value":"Tom <tom@example.test>"},{"name":"To","value":"user@gmail.com"},{"name":"Cc","value":"jerry@example.test"},
                {"name":"Subject","value":"=?UTF-8?Q?Caf=C3=A9_plans?="},{"name":"Date","value":"Wed, 04 Dec 2024 08:13:20 +0000"},
                {"name":"Message-ID","value":"<m7@example.test>"},{"name":"Reply-To","value":"Tom's desk <desk@example.test>"},
                {"name":"References","value":"<m5@example.test> <m6@example.test>"}]}}"#;
        let message = parse_list_message(json, &labels()).unwrap();
        assert_eq!(message.body, "Tom & Jerry's <b> \"show\" &bogus; A", "entities are decoded once");
        assert_eq!(crate::mail_index::PreparedMessage::new(message.clone()).preview(), "Tom & Jerry's <b> \"show\" &bogus; A");
        assert!(message.presentation.contains("&lt;b&gt;"), "the reader gets it escaped again: {}", message.presentation);
        assert_eq!(message.date, 1733300000);
        assert!(message.unread && message.starred);
        assert_eq!(message.mailboxes, ["Inbox"]);
        assert_eq!(message.labels, ["Projects / Makepad", "Categories / Updates"]);
        assert_eq!(message.subject, "Café plans");
        assert_eq!(message.to, "user@gmail.com, jerry@example.test");
        assert_eq!((message.cc.as_str(), message.reply_to.as_str(), message.references.as_str()), ("jerry@example.test", "Tom's desk <desk@example.test>", "<m5@example.test> <m6@example.test>"));
        assert_eq!((message.thread_id.as_str(), message.message_id.as_str()), ("t7", "<m7@example.test>"));
        assert!(!message.body_fetched && message.attachments.is_empty(), "the body and attachments come on opening");

        let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let place = |list: &[&str]| resolve_labels(&ids(list), &labels());
        assert_eq!(place(&[]).mailboxes, ["All Mail"], "archived");
        assert_eq!(place(&["SENT"]).mailboxes, ["Sent"]);
        assert_eq!(place(&["DRAFT"]).mailboxes, ["Drafts"]);
        let both = place(&["SENT", "INBOX"]);
        assert_eq!((both.mailboxes, both.labels), (vec!["Inbox".to_owned()], vec!["Sent".to_owned()]), "a note to self");
        let trashed = place(&["TRASH", "INBOX", "Label_42", "UNREAD"]);
        assert_eq!((trashed.mailboxes, trashed.labels.len(), trashed.unread), (vec!["Trash".to_owned()], 0, true));
        assert_eq!(place(&["SPAM"]).mailboxes, ["Spam"]);
        assert!(place(&["Label_new"]).unknown && !place(&["Label_42", "CATEGORY_SOCIAL"]).unknown);
        assert!(is_system_place("Inbox") && is_system_place("Categories / Updates") && !is_system_place("Projects / Makepad"));

        // internalDate missing: the Date header decides.
        let dated = br#"{"id":"m8","payload":{"headers":[{"name":"Date","value":"Wed, 04 Dec 2024 08:13:20 +0000"}]}}"#;
        assert_eq!(parse_metadata_message(dated, &labels()).unwrap().date, 1733300000);
        assert!(parse_metadata_message(br#"{"snippet":"x"}"#, &labels()).is_err(), "a message needs its id");

        let page = parse_history(br#"{"history":[
            {"id":"101","messagesAdded":[{"message":{"id":"new1","threadId":"t","labelIds":["INBOX","UNREAD"]}}]},
            {"id":"102","labelsRemoved":[{"message":{"id":"m7","threadId":"t7","labelIds":["INBOX"]},"labelIds":["UNREAD"]}]},
            {"id":"103","labelsAdded":[{"message":{"id":"m7"},"labelIds":["STARRED"]}]},
            {"id":"104","messagesDeleted":[{"message":{"id":"old1"}}]}],"nextPageToken":"p2","historyId":"105"}"#).unwrap();
        assert_eq!(page.events, [
            HistoryEvent::Added { id: "new1".into() },
            HistoryEvent::Labels { id: "m7".into(), added: vec![], removed: ids(&["UNREAD"]), current: Some(ids(&["INBOX"])) },
            HistoryEvent::Labels { id: "m7".into(), added: ids(&["STARRED"]), removed: vec![], current: None },
            HistoryEvent::Deleted { id: "old1".into() },
        ]);
        assert_eq!((page.next_page_token.as_deref(), page.history_id.as_deref()), (Some("p2"), Some("105")));
        let profile = parse_profile(br#"{"emailAddress":"user@gmail.com","messagesTotal":120,"historyId":"100"}"#).unwrap();
        assert_eq!((profile.email.as_str(), profile.history_id.as_str()), ("user@gmail.com", "100"));
        let map = parse_labels(br#"{"labels":[{"id":"INBOX","name":"INBOX","type":"system"},{"id":"Label_42","name":"Projects/Makepad","type":"user"}]}"#).unwrap();
        assert_eq!(map, labels(), "only the person's own labels need names");
        let (ids, next) = parse_message_list(br#"{"messages":[{"id":"a","threadId":"a"},{"id":"b","threadId":"a"}],"nextPageToken":"tok2","resultSizeEstimate":2}"#).unwrap();
        assert_eq!((ids, next.as_deref()), (vec!["a".to_owned(), "b".to_owned()], Some("tok2")));
    }
}
