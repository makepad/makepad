//! Mail transport boundary. Adapters own discovery/sync; the index owns search.
//! The Gmail adapter keeps its historyId in `cursor`, emits tombstones and
//! label changes, and provides parsed MIME through the same normalized
//! message contract.
use std::path::PathBuf;

/// The error of a read whose message the source no longer has: the worker
/// drops the message instead of counting a failure.
pub const READ_GONE: &str = "The message no longer exists";

/// One attachment of a message, by what the source needs to fetch it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachmentRef {
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
    /// Gmail attachmentId (empty for local Apple Mail).
    pub remote_id: String,
}

/// RFC 2919 / 2369 / 3834 mailing-list and automated-mail headers. They come
/// with the metadata of a message at no extra cost.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MailListHeaders {
    pub reply_to: String,
    pub sender: String,
    pub return_path: String,
    pub list_id: String,
    pub list_unsubscribe: String,
    pub precedence: String,
    pub auto_submitted: String,
}

#[derive(Clone, Debug, Default)]
pub struct MailMessage {
    pub message_id: String,
    pub subject: String,
    pub from: String,
    /// Combined To and Cc recipients for display and search.
    pub to: String,
    /// The `Cc`, `Reply-To` and `References` headers on their own, for
    /// replies and the contact index. Empty when the source has none.
    pub cc: String,
    pub reply_to: String,
    pub references: String,
    pub date: i64,
    pub mailboxes: Vec<String>,
    /// Other mailboxes that also hold this message, each a " / "-joined
    /// path. Mail stores a Gmail message once and records Inbox, Sent,
    /// Starred and Important membership as labels.
    pub labels: Vec<String>,
    pub body: String,
    /// Sanitized, theme-neutral HTML. Empty means the adapter provides plain text.
    pub presentation: String,
    pub attachments: Vec<String>,
    pub has_attachment: bool,
    pub incomplete: bool,
    /// The provider's conversation id, for replies. Empty when it has none.
    pub thread_id: String,
    /// The provider's raw label ids (Gmail `labelIds`).
    pub label_ids: Vec<String>,
    pub unread: bool,
    pub starred: bool,
    /// False while only list metadata and a snippet are known; the worker
    /// fetches the rest through `MailReader::fetch_full` when it is opened.
    pub body_fetched: bool,
    /// One per name in `attachments`, in the same order, when the source
    /// fetches attachments by reference.
    pub attachment_refs: Vec<AttachmentRef>,
    /// Empty when the source reads no list headers.
    pub list_headers: MailListHeaders,
}

/// A change of one message's labels, with the state it results in.
#[derive(Clone, Debug, Default)]
pub struct LabelDelta {
    pub key: String,
    /// An authoritative snapshot supersedes incremental additions and removals.
    pub current_ids: Option<Vec<String>>,
    pub add_labels: Vec<String>,
    pub remove_labels: Vec<String>,
    /// The message's mailbox path after the change. Empty when the sender
    /// of the delta knows only the label ids: the index then derives the
    /// place from the system labels and keeps the user labels it has.
    pub resolved_mailboxes: Vec<String>,
    pub resolved_labels: Vec<String>,
    pub unread: Option<bool>,
    pub starred: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailMutation {
    Archive,
    Trash,
    SetUnread(bool),
    SetStarred(bool),
}

impl MailMutation {
    /// The label ids the change adds and removes.
    pub fn label_ids(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            MailMutation::Archive => (&[], &["INBOX"]),
            MailMutation::Trash => (&["TRASH"], &["INBOX"]),
            MailMutation::SetUnread(true) => (&["UNREAD"], &[]),
            MailMutation::SetUnread(false) => (&[], &["UNREAD"]),
            MailMutation::SetStarred(true) => (&["STARRED"], &[]),
            MailMutation::SetStarred(false) => (&[], &["STARRED"]),
        }
    }
    /// The change as the index shows it at once, before the server confirms.
    pub fn delta(self, key: &str) -> LabelDelta {
        let (add, remove) = self.label_ids();
        let owned = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();
        LabelDelta {
            key: key.to_owned(),
            add_labels: owned(add),
            remove_labels: owned(remove),
            unread: if let MailMutation::SetUnread(unread) = self { Some(unread) } else { None },
            starred: if let MailMutation::SetStarred(starred) = self { Some(starred) } else { None },
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct OutgoingMessage {
    pub from: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub body_plain: String,
    pub thread_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
}

/// Changes a source can make on the server. Every call may block on the network.
pub trait MailMutator: Send + Sync {
    fn modify(&self, key: &str, op: MailMutation) -> Result<(), String>;
    /// Returns the sent message's key.
    fn send(&self, draft: &OutgoingMessage) -> Result<String, String>;
    /// Ask the next sync to list one more page of older messages.
    fn request_load_older(&self);
}

#[derive(Clone, Debug)]
pub struct SourceEntry {
    pub key: String,
    pub revision: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ResyncPage {
    More,
    Capped,
    Exhausted,
}

#[derive(Default)]
pub struct SourceBatch {
    pub entries: Vec<SourceEntry>,
    pub removed: Vec<String>,
    pub complete: bool,
    pub cursor: Option<String>,
    /// Only a successful complete inventory permits pruning missing entries.
    pub full_inventory: bool,
    /// Reconcile cached messages across these pages of a fresh inventory.
    pub resync_page: Option<ResyncPage>,
    /// Commit the listing before consuming changes made since its baseline.
    pub before_history: bool,
    pub unreadable: usize,
    /// Label changes of messages the index already holds, applied in place.
    pub label_updates: Vec<LabelDelta>,
    /// Why this sync stopped early (offline, quota), for the status line.
    pub notice: Option<String>,
}

/// One attachment's decoded bytes, ready to be written out and opened.
pub struct MailAttachment {
    pub name: String,
    pub bytes: Vec<u8>,
}

pub trait MailReader: Send + Sync {
    fn read(&self, entry: &SourceEntry) -> Result<MailMessage, String>;
    /// Current label membership, or None if the server deleted the message.
    fn read_labels(&self, _key: &str) -> Result<Option<LabelDelta>, String> {
        Err("This source does not reconcile labels".into())
    }
    /// The `index`th attachment of `entry`, in the order
    /// `MailMessage::attachments` lists them.
    fn attachment(&self, _entry: &SourceEntry, _index: usize) -> Result<MailAttachment, String> {
        Err("This mail source cannot open attachments".into())
    }
    /// The whole message, for a source whose `read` returns list metadata only.
    fn fetch_full(&self, entry: &SourceEntry) -> Result<MailMessage, String> {
        self.read(entry)
    }
    /// The attachment `att` describes; `index` is its place in the message.
    fn attachment_by_ref(&self, entry: &SourceEntry, _att: &AttachmentRef, index: usize) -> Result<MailAttachment, String> {
        self.attachment(entry, index)
    }
}

pub trait MailSource: Send {
    fn id(&self) -> &str;
    fn begin_sync(&mut self, cursor: Option<&str>) -> Result<(), String>;
    /// Optional shared bounded executor for adapters with parallel discovery.
    fn configure_workers(&mut self, _pool: makepad_widgets::makepad_platform::thread::TaskPool) {}
    /// Bounded discovery, including directories with no mail in them.
    fn next_batch(&mut self, budget: usize) -> Result<SourceBatch, String>;
    /// List metadata stored before this revision needs refreshing once.
    fn metadata_revision(&self) -> Option<&str> {
        None
    }
    fn reader(&self) -> std::sync::Arc<dyn MailReader>;
    /// How many reads may be in flight at once.
    fn max_concurrent_reads(&self, pool_workers: usize) -> usize {
        pool_workers * 2
    }
    /// The pause between two syncs.
    fn poll_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(30)
    }
    fn mutator(&self) -> Option<std::sync::Arc<dyn MailMutator>> {
        None
    }
    /// Whether the server holds older messages than were listed so far.
    fn has_more_older(&self) -> bool {
        false
    }
    /// Set once the account needs a new sign-in: the worker stops syncing.
    fn is_auth_required(&self) -> Option<String> {
        None
    }
}

#[derive(Clone)]
pub struct LocalConfig {
    pub root: PathBuf,
    pub cache: PathBuf,
}

impl LocalConfig {
    pub fn for_mail_root(root: PathBuf, cache_override: Option<PathBuf>) -> Self {
        // Keep derived message text alongside the protected source by default.
        // An explicit override is useful for exported mail and synthetic data.
        let cache = cache_override.unwrap_or_else(|| root.join(".makepad-search/search.sqlite3"));
        Self { root, cache }
    }
}
