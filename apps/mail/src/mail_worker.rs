//! Parallel decode/token preparation, one durable writer, bounded UI messages.
use crate::{
    apple_mail::AppleMailSource,
    gmail::{client::GmailClient, source::GmailSource},
    mail_index::{CachePartition, MailIndex, MessageSummary, PreparedMessage, SearchPage},
    contacts::ContactObservation,
    source::*,
};
use makepad_network::blocking_http::CancelToken;
use makepad_widgets::makepad_platform::thread::{
    Class, TaskHandle, TaskPool, ThreadOptions,
};
use makepad_widgets::*;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc,
    },
    time::{Duration, Instant},
};

pub enum Request {
    Search {
        generation: u64,
        text: String,
        limit: usize,
    },
    Read(u64),
    /// Extract one attachment of a message to a file the system can open.
    Attachment {
        id: u64,
        index: usize,
    },
    Refresh,
    /// Change a message on the server. The list shows the change at once
    /// and takes it back if the server refuses.
    Modify {
        id: u64,
        op: MailMutation,
    },
    /// Send a message. `draft_id` names the local draft it was written
    /// in, and comes back with the answer.
    Send {
        draft_id: Option<String>,
        message: Box<OutgoingMessage>,
    },
    /// List one more step of older messages.
    LoadOlder,
}
pub enum Reply {
    Status(String),
    ScanDone(String),
    Error(String),
    Attachment {
        id: u64,
        index: usize,
        path: std::path::PathBuf,
    },
    AttachmentError {
        id: u64,
        index: usize,
        message: String,
    },
    QueryError {
        generation: u64,
        message: String,
    },
    Results {
        generation: u64,
        page: Arc<SearchPage>,
    },
    Body {
        id: u64,
        text: Arc<String>,
    },
    /// The account needs a new sign-in; syncing has stopped.
    AuthRequired(String),
    /// A cached message changed: its flags, its place or its full text.
    MessageUpdated(Arc<MessageSummary>),
    /// The server confirmed a `Modify`.
    ActionOk,
    /// The server refused a `Modify`; the list shows the message as it was.
    ActionError(String),
    /// The server accepted a `Send` as message `key`.
    Sent {
        draft_id: Option<String>,
        key: String,
    },
    /// A `Send` failed. Its own reply, so that no other refusal is taken
    /// for it while a message is on its way.
    SendError {
        draft_id: Option<String>,
        message: String,
    },
    /// The addresses of cached and newly synced messages, for the contact
    /// index of a mailbox that can send. Each message is reported at least
    /// once per run; the index counts it once.
    ContactsObserved(Vec<ContactObservation>),
    /// Whether the server holds older messages than were listed so far.
    OlderAvailable(bool),
}
pub struct MailWorker {
    tx: SyncSender<Request>,
    pub rx: Receiver<Reply>,
    pub generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    /// Set once the index thread has returned and released the cache database.
    finished: Arc<AtomicBool>,
    /// Stops the source's requests in flight when the worker goes.
    cancel: Option<CancelToken>,
}
impl MailWorker {
    /// Gmail through the shared index and worker pool.
    pub fn spawn_gmail(cx: &mut Cx, client: Arc<GmailClient>, cache: std::path::PathBuf) -> Result<Self, String> {
        let cancel = client.cancel_token().clone();
        let mut worker = Self::spawn_source(cx, Box::new(GmailSource::new(client)), cache)?;
        worker.cancel = Some(cancel);
        Ok(worker)
    }
    pub fn spawn(cx: &mut Cx, config: LocalConfig) -> Result<Self, String> {
        Self::spawn_source(
            cx,
            Box::new(AppleMailSource::new(config.root)),
            config.cache,
        )
    }
    /// Providers own discovery and decoding; the index, worker pool and UI are shared.
    pub fn spawn_source(
        cx: &mut Cx,
        source: Box<dyn MailSource>,
        cache: std::path::PathBuf,
    ) -> Result<Self, String> {
        let (tx, requests) = mpsc::sync_channel(4);
        let (out, rx) = mpsc::sync_channel(8);
        let stop = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU64::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_generation = generation.clone();
        let worker_finished = finished.clone();
        let spawner = cx.thread_spawner();
        let pool = cx.task_pool();
        spawner
            .spawn_worker(
                ThreadOptions {
                    name: Some("mail-index".into()),
                    priority: CxThreadPriority::UserInitiated,
                    ..Default::default()
                },
                move || {
                    let publish = |reply| {
                        if out.send(reply).is_ok() {
                            SignalToUI::set_ui_signal();
                        }
                    };
                    if let Err(error) = run(
                        source,
                        &cache,
                        pool,
                        requests,
                        &out,
                        &worker_stop,
                        &worker_generation,
                    ) {
                        if !worker_stop.load(Ordering::Relaxed) {
                            publish(Reply::Error(error));
                        }
                    }
                    // `run` has dropped the index and its pool by now; a
                    // successor may reopen or remove the cache file.
                    worker_finished.store(true, Ordering::Release);
                },
            )
            .map_err(|e| e.to_string())?
            .detach();
        Ok(Self {
            tx,
            rx,
            generation,
            stop,
            finished,
            cancel: None,
        })
    }
    pub fn send(&self, request: Request) -> Result<(), Request> {
        self.tx.try_send(request).map_err(|e| match e {
            TrySendError::Full(r) | TrySendError::Disconnected(r) => r,
        })
    }
    /// Ask the thread to stop and hand back the flag it raises once it has
    /// let go of the cache. Spawning a successor before that flag is set
    /// races the old writer for the same database file.
    pub fn retire(self) -> Arc<AtomicBool> {
        self.finished.clone()
    }
}
impl Drop for MailWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }
}
/// How many messages one `Reply::ContactsObserved` reports.
const CONTACT_CHUNK: usize = 250;
/// A reply the UI has to see. False once the UI is gone.
fn deliver(out: &SyncSender<Reply>, reply: Reply) -> bool {
    let sent = out.send(reply).is_ok();
    if sent {
        SignalToUI::set_ui_signal();
    }
    sent
}
fn emit(out: &SyncSender<Reply>, reply: Reply) {
    if out.try_send(reply).is_ok() {
        SignalToUI::set_ui_signal();
    }
}
/// Gmail cache paths are account-specific and live in Mail's private data directory.
pub(crate) fn attachment_dir(cache: &std::path::Path) -> std::path::PathBuf {
    cache.with_extension("attachments")
}

pub(crate) fn may_open_attachment(path: &std::path::Path) -> bool {
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "pdf" | "txt" | "csv" | "rtf" | "doc" | "docx" | "xls" | "xlsx" |
        "ppt" | "pptx" | "odt" | "ods" | "odp" | "jpg" | "jpeg" | "png" | "gif" | "webp" |
        "tif" | "tiff" | "bmp" | "heic" | "mp3" | "wav" | "m4a" | "mp4" | "mov" | "webm")
}

#[cfg(target_os = "macos")]
fn quarantine(path: &std::path::Path) -> std::io::Result<()> {
    use std::{ffi::{c_char, c_void, CString}, os::unix::ffi::OsStrExt};
    extern "C" {
        fn setxattr(path: *const c_char, name: *const c_char, value: *const c_void,
                    size: usize, position: u32, options: i32) -> i32;
    }
    let path = CString::new(path.as_os_str().as_bytes())?;
    let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    let value = format!("0083;{timestamp:x};Makepad Mail;");
    // Both strings are NUL-terminated and the value buffer lives through the call.
    let rc = unsafe { setxattr(path.as_ptr(), c"com.apple.quarantine".as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(windows)]
fn quarantine(path: &std::path::Path) -> std::io::Result<()> {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    std::fs::write(stream, b"[ZoneTransfer]\r\nZoneId=3\r\n")
}

fn save_attachment(root: &std::path::Path, id: u64, attachment: &MailAttachment) -> Result<std::path::PathBuf, String> {
    use std::{fs, io::Write};
    let name: String = attachment.name.chars()
        .map(|c| if c.is_control() || r#"/\:<>"|?*"#.contains(c) { '_' } else { c })
        .collect();
    let name = name.trim().trim_matches('.');
    let name = if name.is_empty() { "attachment" } else { name };
    // Windows resolves device names even when they have a document extension.
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n));
    let mut name = if device { format!("_{name}") } else { name.to_owned() };
    // Fit a filesystem component without truncating an unsafe suffix into a safe one.
    if name.len() > 255 {
        name = match name.rsplit_once('.') {
            Some((_, ext)) if ext.len() <= 244 => format!("attachment.{ext}"),
            _ => "attachment".to_owned(),
        };
    }
    crate::credentials::private_dir(root)?;
    let parent = root.join(id.to_string());
    crate::credentials::private_dir(&parent)?;
    // Each extraction owns its file, including simultaneous clicks on like-named parts.
    let mut random = [0; 16];
    makepad_network::os_random(&mut random).map_err(|e| e.to_string())?;
    let dir = parent.join(crate::gmail::encoding::base64url_encode_nopad(&random));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(name);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let saved = (|| {
        let mut file = options.open(&path)?;
        #[cfg(any(target_os = "macos", windows))]
        quarantine(&path)?;
        file.write_all(&attachment.bytes)?;
        std::path::absolute(&path)
    })();
    if saved.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    saved.map_err(|e: std::io::Error| e.to_string())
}
type DecodeJob = (SourceEntry, TaskHandle<(Duration, Result<PreparedMessage, String>)>);
type Task<T> = TaskHandle<Result<T, String>>;

/// Retiring the index worker must also retire every file writer before the
/// account directory can be removed. This guard only joins on that worker.
#[derive(Default)]
struct Downloads {
    jobs: Vec<(u64, usize, Task<std::path::PathBuf>)>,
}
impl Drop for Downloads {
    fn drop(&mut self) {
        for (_, _, task) in self.jobs.drain(..) {
            if !task.is_finished() { let _ = task.join(); }
        }
    }
}

/// The fresh listing after a history gap. Only cached entries need label
/// reads. Missing entries are candidates only within the dates we covered.
#[derive(Default)]
pub(crate) struct ResyncWindow {
    listed: HashSet<String>,
    cached: Vec<String>,
    end: Option<ResyncPage>,
}

impl ResyncWindow {
    pub(crate) fn page(&mut self, index: &MailIndex, entries: &[SourceEntry], page: ResyncPage) {
        for entry in entries {
            if self.listed.insert(entry.key.clone()) && index.keys.contains_key(&entry.key) {
                self.cached.push(entry.key.clone());
            }
        }
        if page != ResyncPage::More { self.end = Some(page); }
    }

    pub(crate) fn probes(self, index: &MailIndex) -> VecDeque<String> {
        let oldest = if self.end == Some(ResyncPage::Exhausted) {
            i64::MIN
        } else {
            self.listed.iter().filter_map(|key| index.keys.get(key))
                .filter_map(|(id, _)| index.records.get(id)).map(|row| row.date).min().unwrap_or(i64::MAX)
        };
        let mut keys = VecDeque::from(self.cached);
        keys.extend(index.keys.iter().filter_map(|(key, (id, _))| {
            let row = index.records.get(id)?;
            (row.date >= oldest && !self.listed.contains(key)
                && !row.label_ids.iter().any(|id| matches!(id.as_str(), "TRASH" | "SPAM")))
                .then(|| key.clone())
        }));
        keys
    }
}

#[derive(Default)]
struct Modifications {
    queue: VecDeque<MailMutation>,
    active: Option<(LabelDelta, Task<()>)>,
}

#[derive(Default)]
struct ScanTiming {
    discovery: Duration,
    store: Duration,
    search: Duration,
    decode: Duration,
    decode_max: Duration,
    batches: usize,
    peak_jobs: usize,
}

// Cancellation belongs to this startup pass. On an error or shutdown, queued
// and running tasks stop too, without suppressing the error sent to the UI.
struct CacheLoadCancel(Arc<AtomicBool>);
impl Drop for CacheLoadCancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
fn load_cache(
    index: &mut MailIndex,
    cache: &std::path::Path,
    source: &str,
    pool: &TaskPool,
    out: &SyncSender<Reply>,
    stop: &Arc<AtomicBool>,
) -> Result<bool, String> {
    let mut pending: VecDeque<_> = index.cache_ranges(pool.worker_count()).into_iter().enumerate().collect();
    let partitions = pending.len();
    let cancel = CacheLoadCancel(Arc::new(AtomicBool::new(false)));
    let progress = Arc::new(AtomicU64::new(0));
    let mut jobs: Vec<(usize, TaskHandle<Result<CachePartition, String>>)> = Vec::new();
    let began = Instant::now();
    let mut status_at = began;
    let mut log_at = began;
    let mut reads = Duration::ZERO;
    let mut builds = Duration::ZERO;
    let mut merge = Duration::ZERO;
    eprintln!("mail-index: cache workers · {partitions} independent partitions");
    while !pending.is_empty() || !jobs.is_empty() {
        if stop.load(Ordering::Relaxed) { return Ok(false); }
        while let Some(&(partition, range)) = pending.front() {
            pending.pop_front();
            let path = cache.to_path_buf();
            let source = source.to_owned();
            let progress = progress.clone();
            let stopped = stop.clone();
            let cancelled = cancel.0.clone();
            jobs.push((partition, pool.submit_named(Class::Visible, "mail-cache-load", move || {
                CachePartition::load(&path, &source, range, &progress, || {
                    stopped.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed)
                })
            }).map_err(|error| error.to_string())?));
        }
        for i in (0..jobs.len()).rev() {
            if let Some(result) = jobs[i].1.try_take() {
                let (partition, _) = jobs.swap_remove(i);
                let loaded = result.map_err(|e| format!("Cache worker failed: {e:?}"))??;
                reads += loaded.read_time;
                builds += loaded.build_time;
                let began = Instant::now();
                // No term remapping, trigram rebuild or posting-list merge:
                // retain each finished partition and route future edits to it.
                index.install_partition(partition, loaded);
                merge += began.elapsed();
            }
        }
        let loaded = progress.load(Ordering::Relaxed);
        if status_at.elapsed() >= Duration::from_millis(100) {
            emit(out, Reply::Status(format!("Opening search cache · {loaded} messages · {partitions} workers")));
            status_at = Instant::now();
        }
        if log_at.elapsed() >= Duration::from_secs(1) {
            eprintln!("mail-index: cache loading · {loaded} messages · {:.2}s", began.elapsed().as_secs_f64());
            log_at = Instant::now();
        }
        if !jobs.is_empty() { std::thread::sleep(Duration::from_millis(1)); }
    }
    eprintln!("mail-index: cache phases · {partitions} workers · {:.3}s wall · {:.3}s combined reads · {:.3}s combined builds · {:.3}s install", began.elapsed().as_secs_f64(), reads.as_secs_f64(), builds.as_secs_f64(), merge.as_secs_f64());
    Ok(true)
}

fn run(
    mut source: Box<dyn MailSource>,
    cache: &std::path::Path,
    pool: TaskPool,
    requests: Receiver<Request>,
    out: &SyncSender<Reply>,
    stop: &Arc<AtomicBool>,
    generation: &Arc<AtomicU64>,
) -> Result<(), String> {
    let began = Instant::now();
    // Check access before exposing cached data for this source.
    source.begin_sync(None)?;
    let mut reader = source.reader();
    let workers = pool.worker_count();
    source.configure_workers(pool.clone());
    emit(out, Reply::Status("Opening search cache…".into()));
    let mut index = MailIndex::open(cache, source.id())?;
    let opened = Instant::now();
    eprintln!("mail-index: cache opened in {:.3}s", began.elapsed().as_secs_f64());
    if !load_cache(&mut index, cache, source.id(), &pool, out, stop)? {
        return Ok(());
    }
    eprintln!("mail-index: cache ready · {} messages · {:.3}s load · {:.3}s total", index.records.len(), opened.elapsed().as_secs_f64(), began.elapsed().as_secs_f64());
    let mut scan_began = Instant::now();
    let mut timing = ScanTiming::default();
    let mut benchmark_at = Instant::now();
    let mut jobs: Vec<DecodeJob> = Vec::new();
    let mut pending = VecDeque::<SourceEntry>::new();
    let mut completed = Vec::<(SourceEntry, PreparedMessage)>::new();
    let mut removed_in_scan = HashSet::new();
    let mut window = ResyncWindow::default();
    let mut probe_keys = VecDeque::<String>::new();
    let mut probes: Vec<(String, Task<Option<LabelDelta>>)> = Vec::new();
    // Upgrade old snippet-only rows once without fetching or replacing full bodies.
    if let Some(revision) = source.metadata_revision() {
        pending.extend(index.keys.iter().filter(|(_, (id, rev))| rev != revision && !index.is_body_fetched(*id))
            .map(|(key, _)| SourceEntry { key: key.clone(), revision: revision.to_owned() }));
    }
    let mut before_history = !pending.is_empty();
    let mut completed_bytes = 0usize;
    let mut commit_at = Instant::now();
    let mut seen = HashSet::new();
    let mut discovery_done = false;
    let mut scan_active = true;
    let mut failed = 0;
    let mut unreadable = 0;
    let mut full_inventory = true;
    let mut processed = 0;
    let mut reused = 0;
    let mut query = (0u64, String::new(), 200usize);
    let mut query_dirty = true;
    let mut query_at = Instant::now();
    let mut last_results = Instant::now() - Duration::from_secs(2);
    let mut status_at = Instant::now() - Duration::from_secs(2);
    let mut refresh_at = Instant::now();
    let mut refresh_now = false;
    let mut prepared_dirty = false;
    let poll = source.poll_interval();
    let read_lanes = source.max_concurrent_reads(workers).max(1);
    let mutator = source.mutator();
    // Sync continues from where the last complete one ended.
    let mut cursor = index.load_cursor()?;
    if cursor.is_some() {
        source.begin_sync(cursor.as_deref())?;
    }
    let mut pending_cursor: Option<String> = None;
    let mut sync_notice: Option<String> = None;
    let mut auth_reported = false;
    let mut older_reported = false;
    // Network work asked for by the person. Each runs on the pool, so
    // searches stay live while a server is slow.
    let mut full_jobs: Vec<(u64, Task<MailMessage>)> = Vec::new();
    let mut downloads = Downloads::default();
    let mut modifications = HashMap::<String, Modifications>::new();
    let mut send_jobs: Vec<(Option<String>, Task<String>)> = Vec::new();
    // Messages whose addresses the contact index has yet to hear of: the
    // whole cache at the start, then what each sync brings in.
    let mut contact_pending: VecDeque<String> =
        if mutator.is_some() { index.keys.keys().cloned().collect() } else { VecDeque::new() };
    let mut contact_chunk: Option<Reply> = None;
    macro_rules! reply {
        ($reply:expr) => {
            if !deliver(out, $reply) {
                return Ok(());
            }
        };
    }
    let submit_error = |error: makepad_widgets::makepad_platform::thread::SubmitError| error.to_string();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        while let Ok(request) = requests.try_recv() {
            match request {
                Request::Search {
                    generation,
                    text,
                    limit,
                } => {
                    query = (generation, text, limit);
                    query_dirty = true;
                    query_at = Instant::now();
                }
                Request::Read(id) => {
                    // Gone since the list was drawn: the next results drop the row.
                    let Ok(text) = index.body(id) else { continue };
                    reply!(Reply::Body { id, text: Arc::new(crate::presentation::preview(&text)) });
                    // Known by its snippet only: the cached text shows at
                    // once and the whole message follows.
                    if !index.is_body_fetched(id) && !full_jobs.iter().any(|job| job.0 == id) {
                        if let Ok(key) = index.item_key(id) {
                            let reader = reader.clone();
                            let entry = SourceEntry { key, revision: String::new() };
                            let task = pool
                                .submit_named(Class::Interactive, "mail-read-full", move || reader.fetch_full(&entry))
                                .map_err(submit_error)?;
                            full_jobs.push((id, task));
                        }
                    }
                }
                Request::Attachment { id, index: which } => {
                    let by_ref = index.records.get(&id).and_then(|row| row.attachment_refs.get(which).cloned());
                    match index.item_key(id) {
                        Ok(key) => {
                            let reader = reader.clone();
                            let root = if mutator.is_some() {
                                Some(attachment_dir(cache))
                            } else {
                                makepad_widgets::makepad_platform::home::app_data_dir("mail")
                                    .map(|dir| dir.join("attachments"))
                            };
                            let task = pool
                                .submit_named(Class::Interactive, "mail-attachment", move || {
                                    let entry = SourceEntry { key, revision: String::new() };
                                    let root = root.ok_or("No private mail folder is available")?;
                                    let attachment = match &by_ref {
                                        Some(att) => reader.attachment_by_ref(&entry, att, which),
                                        None => reader.attachment(&entry, which),
                                    }?;
                                    save_attachment(&root, id, &attachment)
                                })
                                .map_err(submit_error)?;
                            downloads.jobs.push((id, which, task));
                        }
                        Err(message) => reply!(Reply::AttachmentError { id, index: which, message }),
                    }
                }
                Request::Refresh => refresh_now |= !scan_active,
                Request::Modify { id, op } => {
                    if let (Some(_), Ok(key)) = (&mutator, index.item_key(id)) {
                        modifications.entry(key).or_default().queue.push_back(op);
                    } else {
                        reply!(Reply::ActionError("This message cannot be changed here".into()));
                    }
                }
                Request::Send { draft_id, message } => {
                    let Some(mutator) = mutator.clone() else {
                        reply!(Reply::SendError { draft_id, message: "This mailbox cannot send mail".into() });
                        continue;
                    };
                    let task = pool
                        .submit_named(Class::Interactive, "mail-send", move || mutator.send(&message))
                        .map_err(submit_error)?;
                    send_jobs.push((draft_id, task));
                }
                Request::LoadOlder => {
                    if let Some(mutator) = &mutator {
                        mutator.request_load_older();
                        refresh_now = true;
                    }
                }
            }
        }
        if !auth_reported {
            if let Some(reason) = source.is_auth_required() {
                auth_reported = true;
                reply!(Reply::AuthRequired(reason));
            }
        }
        for i in (0..full_jobs.len()).rev() {
            let Some(result) = full_jobs[i].1.try_take() else { continue };
            let (id, _) = full_jobs.swap_remove(i);
            match result.unwrap_or_else(|_| Err("The read stopped".into())) {
                Ok(message) => {
                    index.begin()?;
                    let updated = index.update_full_body(id, message);
                    index.commit()?;
                    // An error here means a sync removed the message meanwhile.
                    if let Ok(row) = updated {
                        prepared_dirty = true;
                        reply!(Reply::MessageUpdated(row));
                        if let Ok(text) = index.body(id) {
                            reply!(Reply::Body { id, text: Arc::new(crate::presentation::preview(&text)) });
                        }
                    }
                }
                Err(error) if error == READ_GONE => {
                    if let Ok(key) = index.item_key(id) {
                        index.remove(&key)?;
                        prepared_dirty = true;
                    }
                }
                Err(error) => reply!(Reply::ActionError(format!("The whole message could not be loaded. {error}"))),
            }
        }
        for i in (0..downloads.jobs.len()).rev() {
            let Some(result) = downloads.jobs[i].2.try_take() else { continue };
            let (id, which, _) = downloads.jobs.swap_remove(i);
            reply!(match result.unwrap_or_else(|_| Err("The download stopped".into())) {
                Ok(path) => Reply::Attachment { id, index: which, path },
                Err(message) => Reply::AttachmentError { id, index: which, message },
            });
        }
        for (key, changes) in &mut modifications {
            if let Some((undo, task)) = &mut changes.active {
                let Some(result) = task.try_take() else { continue };
                match result.unwrap_or_else(|_| Err("The change stopped".into())) {
                    Ok(()) => reply!(Reply::ActionOk),
                    Err(error) => {
                        index.update_labels(undo)?;
                        prepared_dirty = true;
                        if let Some(row) = index.keys.get(key).and_then(|entry| index.records.get(&entry.0)) {
                            reply!(Reply::MessageUpdated(row.clone()));
                        }
                        reply!(Reply::ActionError(error));
                    }
                }
                changes.active = None;
            }
            if let Some(op) = changes.queue.pop_front() {
                let Some(undo) = index.update_labels(&op.delta(key))? else {
                    reply!(Reply::ActionError(READ_GONE.into()));
                    continue;
                };
                reply!(Reply::MessageUpdated(index.records[&index.keys[key].0].clone()));
                prepared_dirty = true;
                let sender = mutator.as_ref().unwrap().clone();
                let key = key.clone();
                let task = pool.submit_named(Class::Interactive, "mail-modify", move || sender.modify(&key, op))
                    .map_err(submit_error)?;
                changes.active = Some((undo, task));
            }
        }
        modifications.retain(|_, changes| changes.active.is_some() || !changes.queue.is_empty());
        for i in (0..send_jobs.len()).rev() {
            let Some(result) = send_jobs[i].1.try_take() else { continue };
            let (draft_id, _) = send_jobs.swap_remove(i);
            match result.unwrap_or_else(|_| Err("Sending stopped".into())) {
                Ok(key) => {
                    // The sent copy arrives with the next sync.
                    refresh_now = true;
                    reply!(Reply::Sent { draft_id, key });
                }
                Err(message) => reply!(Reply::SendError { draft_id, message }),
            }
        }
        // One chunk of addresses a turn, and only when the UI has room for
        // it: this never holds up a search or an answer.
        if contact_chunk.is_none() {
            let mut observed = Vec::new();
            while observed.len() < CONTACT_CHUNK {
                let Some(key) = contact_pending.pop_front() else { break };
                let Some(row) = index.keys.get(&key).and_then(|entry| index.records.get(&entry.0)) else { continue };
                observed.push(ContactObservation {
                    is_sent: row.label_ids.iter().any(|label| label == "SENT"),
                    date_unix: row.date,
                    from: row.from.clone(),
                    reply_to: row.reply_to.clone(),
                    to: row.to.clone(),
                    cc: row.cc.clone(),
                    msg_key: key,
                });
            }
            if !observed.is_empty() {
                contact_chunk = Some(Reply::ContactsObserved(observed));
            }
        }
        if let Some(chunk) = contact_chunk.take() {
            match out.try_send(chunk) {
                Ok(()) => SignalToUI::set_ui_signal(),
                Err(TrySendError::Full(chunk)) => contact_chunk = Some(chunk),
                Err(TrySendError::Disconnected(_)) => return Ok(()),
            }
        }
        if !scan_active && !auth_reported && (refresh_now || refresh_at.elapsed() >= poll) {
            refresh_now = false;
            pending_cursor = None;
            sync_notice = None;
            source.begin_sync(cursor.as_deref())?;
            reader = source.reader();
            scan_active = true;
            discovery_done = false;
            seen.clear();
            removed_in_scan.clear();
            window = ResyncWindow::default();
            failed = 0;
            unreadable = 0;
            processed = 0;
            reused = 0;
            scan_began = Instant::now();
            timing = ScanTiming::default();
        }
        // Probes share the four reader lanes. The baseline's history is applied
        // after their results, so an older snapshot cannot undo a later event.
        for i in (0..probes.len()).rev() {
            let Some(result) = probes[i].1.try_take() else { continue };
            let (key, _) = probes.swap_remove(i);
            match result {
                Ok(Ok(Some(delta))) => { index.update_labels(&delta)?; }
                Ok(Ok(None)) => { index.remove(&key)?; }
                _ => failed += 1,
            }
            prepared_dirty = true;
        }
        while probes.len() + jobs.len() < read_lanes {
            let Some(key) = probe_keys.pop_front() else { break };
            let reader = reader.clone();
            let id = key.clone();
            let task = pool.submit_named(Class::Visible, "mail-labels", move || reader.read_labels(&id))
                .map_err(submit_error)?;
            probes.push((key, task));
        }
        if scan_active && !discovery_done && !before_history && probes.is_empty() && probe_keys.is_empty()
            && pending.len() < read_lanes {
            let phase = Instant::now();
            let batch = source.next_batch(workers * 16)?;
            timing.discovery += phase.elapsed();
            if let Some(page) = batch.resync_page {
                window.page(&index, &batch.entries, page);
            }
            before_history = batch.before_history;
            discovery_done = batch.complete;
            unreadable = batch.unreadable;
            full_inventory = batch.full_inventory;
            if batch.cursor.is_some() {
                pending_cursor = batch.cursor;
            }
            if let Some(notice) = batch.notice {
                emit(out, Reply::Status(notice.clone()));
                sync_notice = Some(notice);
            }
            if !batch.removed.is_empty() || !batch.label_updates.is_empty() {
                index.begin()?;
                if !batch.removed.is_empty() {
                    removed_in_scan.extend(batch.removed.iter().cloned());
                    pending.retain(|entry| !removed_in_scan.contains(&entry.key));
                    completed.retain(|(entry, _)| !removed_in_scan.contains(&entry.key));
                    completed_bytes = completed.iter().map(|(_, msg)| msg.staging_bytes()).sum();
                    for key in &batch.removed { index.remove(key)?; }
                }
                for delta in &batch.label_updates {
                    index.update_labels(delta)?;
                }
                index.commit()?;
                prepared_dirty = true;
            }
            for entry in batch.entries {
                if removed_in_scan.contains(&entry.key) { continue; }
                seen.insert(entry.key.clone());
                if index
                    .keys
                    .get(&entry.key)
                    .is_some_and(|(id, revision)| *revision == entry.revision ||
                        (source.metadata_revision() == Some(entry.revision.as_str()) && index.is_body_fetched(*id)))
                {
                    reused += 1;
                } else {
                    pending.push_back(entry);
                }
            }
        }

        for i in (0..jobs.len()).rev() {
            if completed.len() >= 128 || completed_bytes >= 32 * 1024 * 1024 { break; }
            if let Some(result) = jobs[i].1.try_take() {
                let (entry, _) = jobs.swap_remove(i);
                if removed_in_scan.contains(&entry.key) { continue; }
                match result {
                    Ok((duration, result)) => {
                        timing.decode += duration;
                        timing.decode_max = timing.decode_max.max(duration);
                        match result {
                            Ok(message) => {
                                completed_bytes = completed_bytes.saturating_add(message.staging_bytes());
                                completed.push((entry, message));
                            }
                            // Deleted between its listing and this read.
                            Err(error) if error == READ_GONE => {
                                index.remove(&entry.key)?;
                                prepared_dirty = true;
                            }
                            Err(_) => failed += 1,
                        }
                    }
                    _ => failed += 1,
                }
            }
        }
        // Refill the decoder lanes before writing, so preparation overlaps
        // the durable writer instead of stopping between every tiny batch.
        while jobs.len() < read_lanes {
            let Some(entry) = pending.pop_front() else {
                break;
            };
            let reader = reader.clone();
            let task_entry = entry.clone();
            let stopped = stop.clone();
            match pool.submit_named(Class::Visible, "mail-decode-index", move || {
                let phase = Instant::now();
                let result = if stopped.load(Ordering::Relaxed) {
                    Err("Stopped".into())
                } else {
                    reader.read(&task_entry).map(PreparedMessage::new)
                };
                (phase.elapsed(), result)
            }) {
                Ok(handle) => jobs.push((entry, handle)),
                Err(error) => return Err(error.to_string()),
            }
        }
        timing.peak_jobs = timing.peak_jobs.max(jobs.len());
        let reads_done = pending.is_empty() && jobs.is_empty();
        let drained = discovery_done && reads_done;
        // Bound staging by count, approximate bytes, and latency. Never open
        // a transaction while waiting for a decoder or a user command.
        if !completed.is_empty() && (completed.len() >= 128
            || completed_bytes >= 32 * 1024 * 1024
            || commit_at.elapsed() >= Duration::from_millis(100) || drained || (before_history && reads_done)) {
            let phase = Instant::now();
            index.begin()?;
            for (entry, mut message) in completed.drain(..) {
                if source.metadata_revision().is_some() {
                    if let Some(old) = index.keys.get(&entry.key).and_then(|(id, _)| index.records.get(id)) {
                        // A read or label change may have overtaken the metadata upgrade.
                        if old.body_fetched { continue; }
                        message.keep_labels(old);
                    }
                }
                index.upsert(&entry.key, &entry.revision, message)?;
                if mutator.is_some() {
                    contact_pending.push_back(entry.key);
                }
                processed += 1;
            }
            index.commit()?;
            timing.store += phase.elapsed();
            timing.batches += 1;
            completed_bytes = 0;
            commit_at = Instant::now();
            prepared_dirty = true;
        }
        if before_history && reads_done && completed.is_empty() {
            before_history = false;
            if window.end.is_some() {
                probe_keys = std::mem::take(&mut window).probes(&index);
            }
        }
        if scan_active && drained && completed.is_empty() {
            if full_inventory && unreadable == 0 && failed == 0 {
                let removed: Vec<_> = index
                    .keys
                    .keys()
                    .filter(|key| !seen.contains(*key))
                    .cloned()
                    .collect();
                if !removed.is_empty() {
                    index.begin()?;
                    for key in removed {
                        index.remove(&key)?;
                    }
                    index.commit()?;
                }
            }
            // The position moves only past a sync that took everything in;
            // after a failed read the next sync covers the same ground.
            if let Some(next) = pending_cursor.take().filter(|_| failed == 0) {
                index.save_cursor(&next)?;
                cursor = Some(next);
            }
            scan_active = false;
            refresh_at = Instant::now();
            prepared_dirty = true;
            let summary = format!("{} indexed · {processed} updated · {reused} cached · {} unreadable · {workers} workers · {:.2}s", index.records.len(), failed + unreadable, began.elapsed().as_secs_f64());
            eprintln!("mail-index: {summary}");
            eprintln!("mail-index: scan timing · {:.3}s wall · {:.3}s discovery · {:.3}s database/index · {:.3}s searches · {:.3}s combined decoder time · {:.1}ms slowest decode · {} batches · {} peak jobs", scan_began.elapsed().as_secs_f64(), timing.discovery.as_secs_f64(), timing.store.as_secs_f64(), timing.search.as_secs_f64(), timing.decode.as_secs_f64(), timing.decode_max.as_secs_f64()*1000.0, timing.batches, timing.peak_jobs);
            reply!(Reply::ScanDone(sync_notice.take().unwrap_or(summary)));
            let older = source.has_more_older();
            if older != older_reported {
                older_reported = older;
                reply!(Reply::OlderAvailable(older));
            }
        }
        if scan_active && benchmark_at.elapsed() > Duration::from_secs(2) {
            eprintln!("mail-index: progress · {processed} updated · {reused} reused · {} discovered · {} in flight · {:.1}s wall · {:.1}s store · {:.1}s decode", seen.len(), jobs.len(), scan_began.elapsed().as_secs_f64(), timing.store.as_secs_f64(), timing.decode.as_secs_f64());
            benchmark_at = Instant::now();
        }
        if scan_active && status_at.elapsed() > Duration::from_millis(250) {
            status_at = Instant::now();
            emit(out, Reply::Status(format!("Indexing · {} discovered · {processed} updated · {reused} cached · {} unreadable · {workers} workers", seen.len(), failed + unreadable)));
        }
        let due = query_dirty && query_at.elapsed() > Duration::from_millis(90)
            || prepared_dirty && !query_dirty && last_results.elapsed() > Duration::from_secs(1);
        if due {
            let expected = query.0;
            let phase = Instant::now();
            let result = index.search(&query.1, query.2, || {
                stop.load(Ordering::Relaxed) || generation.load(Ordering::Relaxed) != expected
            });
            timing.search += phase.elapsed();
            if generation.load(Ordering::Relaxed) == expected {
                match result {
                    Ok(page) => {
                        if out
                            .send(Reply::Results {
                                generation: expected,
                                page: Arc::new(page),
                            })
                            .is_err()
                        {
                            return Ok(());
                        }
                        SignalToUI::set_ui_signal();
                    }
                    Err(message) => {
                        if out
                            .send(Reply::QueryError {
                                generation: expected,
                                message,
                            })
                            .is_err()
                        {
                            return Ok(());
                        }
                        SignalToUI::set_ui_signal();
                    }
                }
            }
            query_dirty = false;
            prepared_dirty = false;
            last_results = Instant::now();
        }
        // Only this coordinator sleeps; neither the UI nor decoder lanes wait.
        if !scan_active {
            std::thread::sleep(Duration::from_millis(20));
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(())
}
