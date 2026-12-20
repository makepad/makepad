//! Fetch workers feed one bounded writer. Chrome only receives small state changes.
#![forbid(unsafe_code)]

use crate::history_store::{escape, number, profile_page, read_rows, unsigned, write_rows};
use makepad_strict_json::{obj, s, Value};
use makepad_widgets::*;
use makepad_web_net::storage::{self, paged};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use makepad_widgets::makepad_platform::thread::ThreadOptions;
use makepad_web_runtime::{DownloadSink, RuntimeEvent, fetch_worker::{DownloadControl, PageCommand, DOWNLOAD_CHUNK_BYTES}};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, atomic::AtomicBool, mpsc::{self, Receiver, SyncSender, TrySendError}};
use std::time::{Duration, Instant};
use browser_quarantine as quarantine;

pub(crate) mod popover;
pub use popover::script_mod;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadState {
    InProgress,
    Completed,
    Failed,
    Canceled,
}

impl DownloadState {
    fn label(self) -> &'static str {
        match self {
            Self::InProgress => "In progress",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Canceled => "Canceled",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [Self::InProgress, Self::Completed, Self::Failed, Self::Canceled]
            .into_iter().find(|state| state.label() == value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadItem {
    pub id: u64,
    pub url: String,
    pub filename: String,
    pub saved_path: PathBuf,
    pub mime: String,
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
    pub state: DownloadState,
    pub started_at_ms: u64,
    pub error: Option<String>,
}

impl DownloadItem {
    fn decode(row: Value) -> Option<Self> {
        let field = |key| row.get(key)?.as_str();
        Some(Self {
            id: unsigned(row.get("id")?)?, url: quarantine::redacted(field("url")?),
            filename: DownloadManager::sanitize_filename(field("filename")?), saved_path: PathBuf::from(field("saved_path")?),
            mime: field("mime")?.into(), received_bytes: unsigned(row.get("received_bytes")?)?,
            total_bytes: row.get("total_bytes").and_then(unsigned), state: DownloadState::parse(field("state")?)?,
            started_at_ms: unsigned(row.get("started_at_ms")?)?, error: field("error").map(str::to_owned),
        })
    }

    fn encode(&self) -> Value {
        obj(vec![
            ("id", number(self.id)), ("url", s(&self.url)), ("filename", s(&self.filename)),
            ("saved_path", s(self.saved_path.to_string_lossy())), ("mime", s(&self.mime)),
            ("received_bytes", number(self.received_bytes)), ("total_bytes", self.total_bytes.map_or(Value::Null, number)),
            ("state", s(self.state.label())), ("started_at_ms", number(self.started_at_ms)),
            ("error", self.error.as_deref().map_or(Value::Null, s)),
        ])
    }

    /// Derive the warning from the actual publication name, including on history reload.
    pub fn requires_confirmation(&self) -> bool {
        let extension = |name: &str| name.rsplit_once('.').is_some_and(|(_, ext)| matches!(
            ext.trim_end().to_ascii_lowercase().as_str(),
            "exe" | "com" | "msi" | "msix" | "bat" | "cmd" | "ps1" | "scr" | "pif" | "cpl" |
            "dll" | "vbs" | "hta" | "js" | "jse" | "wsf" | "reg" | "lnk" | "url" | "jar" |
            "app" | "command" | "dmg" | "pkg" | "sh" | "run" | "desktop" | "appimage" | "apk"
        ));
        extension(&self.filename) || self.saved_path.file_name().and_then(|n| n.to_str()).is_some_and(extension)
    }

    fn summary(&self) -> String {
        let bytes = match self.total_bytes {
            Some(total) if self.state == DownloadState::InProgress => format!("{} / {total}", self.received_bytes),
            _ => self.received_bytes.to_string(),
        };
        let warning = if self.requires_confirmation() { " · Potentially dangerous file" } else { "" };
        format!("{} · {bytes} bytes{warning}", self.state.label())
    }
}

enum HistoryFile {
    Profile(PathBuf),
    Standalone(PathBuf),
}

#[derive(Default)]
pub struct DownloadManager {
    items: Vec<DownloadItem>,
    downloads_dir: PathBuf,
    history_path: Option<HistoryFile>,
    history: Option<paged::PagedDb>,
    next_id: u64,
    active: HashMap<u64, (usize, Arc<Progress>)>,
    writer: Option<DownloadWriter>,
}

/// A complete file in the destination directory, ready for atomic publication.
#[derive(Debug)]
pub(crate) struct StagedFile(pub(crate) PathBuf);

impl StagedFile {
    fn create(dir: &Path) -> io::Result<(Self, fs::File)> {
        if dir.as_os_str().is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "No downloads directory"));
        }
        fs::create_dir_all(dir)?;
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        loop {
            let serial = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".dl-{}-{serial}.part", std::process::id()));
            match fs::File::create_new(&path) {
                Ok(file) => return Ok((Self(path), file)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    pub(crate) fn write(dir: &Path, bytes: &[u8]) -> io::Result<Self> {
        let (part, mut file) = Self::create(dir)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(part)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.0.as_os_str().is_empty() { return; }
        if let Err(err) = fs::remove_file(&self.0) {
            if err.kind() != io::ErrorKind::NotFound { log!("browser: could not remove staging file: {err}"); }
        }
    }
}

impl DownloadManager {
    pub fn load(downloads_dir: PathBuf, history_path: Option<PathBuf>) -> Self {
        let items: Vec<_> = read_rows(history_path.as_deref(), "downloads").into_iter().filter_map(DownloadItem::decode).collect();
        let next_id = items.iter().map(|item| item.id).max().unwrap_or(0).wrapping_add(1);
        Self { items, downloads_dir, history_path: history_path.map(HistoryFile::Standalone), next_id, ..Self::default() }
    }

    /// One encrypted row per finished download. Only the download writer
    /// opens this handle. Standalone export files keep their JSON format.
    fn open_history(&mut self, path: &Path) -> paged::Result<()> {
        use std::ops::Bound::Unbounded;
        let root = path.parent().ok_or(paged::StoreError::Corrupt("download history path"))?;
        #[cfg(not(target_arch = "wasm32"))]
        if !paged::ProfileEncryption::required(root)? {
            return Err(paged::StoreError::Corrupt("profile key unavailable"));
        }
        let owner = storage::profile(root)?;
        let db = storage::database(&owner, b"history", b"downloads")?;
        let legacy = path.try_exists()?;
        if db.snapshot()?.app_header().app_version == 0 {
            let mut tx = db.write()?;
            if legacy {
                let json = makepad_strict_json::parse(&fs::read(path)?)
                    .map_err(|_| paged::StoreError::Corrupt("download history import"))?;
                let Some(Value::Arr(rows)) = json.get("downloads") else {
                    return Err(paged::StoreError::Corrupt("download history rows"));
                };
                for item in rows.iter().cloned().filter_map(DownloadItem::decode) {
                    tx.put(&item.id.to_be_bytes(), item.encode().to_json().as_bytes())?;
                }
            }
            tx.set_app_header(paged::AppMetaHeader { app_version: 1, ..Default::default() })?;
            tx.commit(if legacy { paged::Durability::Strict } else { paged::Durability::Relaxed })?;
        }
        if legacy { fs::remove_file(path)?; }
        let snapshot = db.snapshot()?;
        let mut cursor = snapshot.scan(Unbounded, Unbounded, paged::Direction::Next)?;
        let mut items = Vec::new();
        while let Some((id, bytes)) = cursor.next_row(&snapshot)? {
            let item = makepad_strict_json::parse(&bytes).ok().and_then(DownloadItem::decode)
                .filter(|item| item.id.to_be_bytes().as_slice() == id)
                .ok_or(paged::StoreError::Corrupt("download history row"))?;
            items.push(item);
        }
        self.next_id = items.last().map_or(1, |item| item.id.wrapping_add(1));
        self.items = items;
        self.history = Some(db);
        Ok(())
    }

    /// The profile's downloads; their history is kept in `profile_dir`, the folder of the
    /// encrypted profile, and in memory only when it has none (no profile key on this system).
    pub fn profile(cx: &Cx, profile_dir: Option<&Path>) -> Self {
        // No implicit downloads, .part files or quarantine metadata on disk.
        if crate::persist::incognito() { return Self::default(); }
        #[cfg(makepad_os)]
        let downloads_dir = Path::new("/home").join("Downloads");
        #[cfg(not(makepad_os))]
        let downloads_dir = ["HOME", "USERPROFILE"].into_iter().filter_map(std::env::var_os)
            .find(|home| !home.is_empty()).map(|home| PathBuf::from(home).join("Downloads")).unwrap_or_default();
        let history_path = profile_dir.map(|p| HistoryFile::Profile(p.join("downloads.json")));
        let mut manager = Self { downloads_dir, history_path, ..Self::default() };
        manager.attach(cx);
        manager
    }

    pub fn items(&self) -> &[DownloadItem] { &self.items }

    pub fn sanitize_filename(raw: &str) -> String {
        let leaf = raw.rsplit(['/', '\\']).next().unwrap_or("");
        let cleaned: String = leaf.chars().filter(|&c| !c.is_control() && !crate::chrome::security::bidi(c))
            .map(|c| if "<>:\"|?*".contains(c) { '_' } else { c }).collect();
        let name = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
        if name.is_empty() { return "download".into() }
        // Windows treats device names as devices even with an extension or a trailing space.
        let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$")
            || stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|s| matches!(s, "1"|"2"|"3"|"4"|"5"|"6"|"7"|"8"|"9"|"¹"|"²"|"³"));
        if device { format!("_{name}") } else { name.into() }
    }

    fn candidates(&self, name: &str) -> impl Iterator<Item = PathBuf> + '_ {
        let (stem, ext) = name.rfind('.').map_or((name, ""), |i| name.split_at(i));
        let (stem, ext) = (stem.to_owned(), ext.to_owned());
        (0u64..).map(move |n| {
            let suffix = if n == 0 { String::new() } else { format!(" ({n})") };
            // Fit a single filesystem component, including the collision suffix, at a UTF-8 boundary.
            let prefix = |text: &str, len: usize| {
                let mut end = len.min(text.len());
                while !text.is_char_boundary(end) { end -= 1; }
                end
            };
            let ext = &ext[..prefix(&ext, 255 - suffix.len() - stem.chars().next().unwrap().len_utf8())];
            let stem = &stem[..prefix(&stem, 255 - suffix.len() - ext.len())];
            self.downloads_dir.join(format!("{stem}{suffix}{ext}"))
        })
    }

    pub fn unique_path(&self, sanitized: &str) -> PathBuf {
        self.candidates(&Self::sanitize_filename(sanitized)).find(|p| fs::symlink_metadata(p).is_err()).expect("available filename")
    }

    fn publish(&self, mut part: StagedFile, item: &DownloadItem, referrer: Option<&str>, progress: &Progress) -> io::Result<PathBuf> {
        for path in self.candidates(&item.filename) {
            // Reserve only at publication. No incomplete download appears under a user name.
            match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => drop(file),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
            let mut reservation = StagedFile(path);
            let stamp = match quarantine::stamp(&part.0, &reservation.0, &item.url, referrer, crate::history_store::now_ms()) {
                Ok(stamp) => stamp,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            };
            progress.check()?;
            fs::rename(&part.0, &reservation.0)?;
            part.0.clear();
            stamp.commit();
            return Ok(std::mem::take(&mut reservation.0));
        }
        Err(io::Error::other("No available filename"))
    }

    fn item(&mut self, url: &str, filename: &str, mime: &str, total_bytes: Option<u64>, now: u64) -> DownloadItem {
        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        DownloadItem { id, url: quarantine::redacted(url), filename: Self::sanitize_filename(filename),
            saved_path: PathBuf::new(), mime: mime.into(), received_bytes: 0, total_bytes,
            state: DownloadState::InProgress, started_at_ms: now, error: None }
    }

    fn save_completed(&mut self, url: &str, name: &str, mime: &str, bytes: &[u8], now: u64) -> &DownloadItem {
        let mut item = self.item(url, name, mime, Some(bytes.len() as u64), now);
        let result = StagedFile::write(&self.downloads_dir, bytes)
            .and_then(|part| self.publish(part, &item, None, &Progress::default()));
        item.received_bytes = bytes.len() as u64;
        item.finish(result);
        self.items.push(item);
        self.save(None);
        self.items.last().unwrap()
    }

    pub fn clear_finished(&mut self) {
        let ids = self.items.iter().filter(|d| d.state != DownloadState::InProgress).map(|d| d.id).collect();
        self.items.retain(|d| d.state == DownloadState::InProgress);
        for (i, d) in self.items.iter().enumerate() {
            if let Some((index, _)) = self.active.get_mut(&d.id) { *index = i; }
        }
        if let Some(writer) = &mut self.writer {
            writer.submit(Job::Clear(ids));
        } else {
            // A store opened directly (without a writer) is already on its owner thread.
            self.save(Some(&ids));
        }
    }

    fn save(&self, removed: Option<&std::collections::HashSet<u64>>) {
        if let Some(db) = &self.history {
            let update = || -> paged::Result<()> {
                let mut tx = db.write()?;
                if let Some(ids) = removed {
                    for id in ids { tx.delete(&id.to_be_bytes())?; }
                } else if let Some(item) = self.items.last() {
                    tx.put(&item.id.to_be_bytes(), item.encode().to_json().as_bytes())?;
                }
                tx.commit(paged::Durability::Relaxed)?;
                storage::maintain(db);
                Ok(())
            };
            if let Err(e) = update() { log!("browser: could not save download history: {e}"); }
        } else if let Some(HistoryFile::Standalone(path)) = &self.history_path {
            write_rows(path, "downloads", self.items.iter().map(DownloadItem::encode).collect());
        }
    }

    pub fn page_url(&self, background: &str, foreground: &str) -> String {
        let rows = self.items.iter().rev().map(|item| {
            let error = item.error.as_deref().map(|err| format!("<small>{}</small>", escape(err))).unwrap_or_default();
            format!("<li><strong>{}</strong><small>{}</small><small>{}</small><small>{}</small>{error}</li>",
                escape(&item.filename), item.summary(), escape(&item.url), escape(&item.saved_path.to_string_lossy()))
        }).collect();
        profile_page("Downloads", background, foreground, rows, "No downloads yet.")
    }
}

impl DownloadItem {
    fn finish(&mut self, result: io::Result<PathBuf>) {
        match result {
            Ok(path) => {
                self.filename = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                self.saved_path = path;
                self.state = DownloadState::Completed;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => self.state = DownloadState::Canceled,
            Err(err) => {
                self.state = DownloadState::Failed;
                self.error = Some(err.to_string());
            }
        }
    }
}

#[derive(Default)]
struct Progress {
    bytes_written: AtomicU64,
    bytes_per_sec: AtomicU64,
    control: DownloadControl,
}

impl Progress {
    fn check(&self) -> io::Result<()> {
        if self.control.is_canceled() { Err(io::ErrorKind::Interrupted.into()) } else { Ok(()) }
    }
}

struct Transfer {
    item: DownloadItem,
    referrer: Option<String>,
    progress: Arc<Progress>,
    file: fs::File,
    part: StagedFile,
    sample: (Instant, u64),
}

impl Transfer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.progress.check()?;
        self.file.write_all(bytes)?;
        self.item.received_bytes += bytes.len() as u64;
        let count = self.item.received_bytes;
        self.progress.bytes_written.store(count, Ordering::Release);
        let elapsed = self.sample.0.elapsed();
        if elapsed >= Duration::from_millis(100) {
            self.progress.bytes_per_sec.store(((count - self.sample.1) as f64 / elapsed.as_secs_f64()) as u64, Ordering::Relaxed);
            self.sample = (Instant::now(), count);
        }
        Ok(())
    }

    fn finish(mut self, store: &DownloadManager, result: io::Result<()>) -> DownloadItem {
        let result = self.progress.check().and(result).and_then(|_| {
            if self.item.total_bytes.is_some_and(|len| len != self.item.received_bytes) {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Incomplete download"));
            }
            self.file.sync_all()
        });
        drop(self.file);
        let result = result.and_then(|_| store.publish(self.part, &self.item, self.referrer.as_deref(), &self.progress));
        if result.is_err() { self.progress.control.cancel(); }
        self.item.finish(result);
        self.item
    }
}

enum Job {
    Event(Arc<RuntimeEvent>, DownloadControl),
    Cancel(u64),
    Shutdown,
    Clear(std::collections::HashSet<u64>),
}

enum Update {
    Loaded(Vec<DownloadItem>),
    Progress,
    Started(DownloadItem, Arc<Progress>),
    Finished(DownloadItem),
}

struct DownloadWriter {
    tx: SyncSender<Job>,
    updates: Receiver<Update>,
    progress_pending: Arc<AtomicBool>,
    pending: VecDeque<Job>,
    retry: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
}

// Streaming producers split at the wire chunk size. Include one chunk being
// written and one blocked send in the window for a single transfer.
const WRITER_WINDOW: usize = 2 * 1024 * 1024;
const WRITER_SLOTS: usize = WRITER_WINDOW / DOWNLOAD_CHUNK_BYTES - 2;

impl Drop for DownloadWriter {
    fn drop(&mut self) {
        // Fetch workers may still own senders or be waiting for network data.
        self.stopped.store(true, Ordering::Release);
        let _ = self.tx.try_send(Job::Shutdown);
    }
}

impl DownloadWriter {
    fn spawn(cx: &Cx, dir: PathBuf, history: Option<PathBuf>) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(WRITER_SLOTS);
        let (notify, updates) = mpsc::channel();
        let progress_pending = Arc::new(AtomicBool::new(false));
        let dirty = progress_pending.clone();
        let retry = Arc::new(AtomicBool::new(false));
        let waiting = retry.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let shutdown = stopped.clone();
        let options = ThreadOptions { name: Some("download-writer".into()), ..Default::default() };
        cx.thread_spawner().spawn_worker(options, move || {
            let mut store = DownloadManager::load(dir, None);
            if let Some(path) = history {
                if let Err(e) = store.open_history(&path) {
                    log!("browser: download history unavailable: {e}");
                }
            }
            let mut running = HashMap::<u64, Transfer>::new();
            let send = |update| {
                let _ = notify.send(update);
                SignalToUI::set_ui_signal();
            };
            send(Update::Loaded(store.items.clone()));
            while let Ok(job) = rx.recv() {
                if shutdown.load(Ordering::Acquire) {
                    // A header may have reached the queue before the UI learned
                    // about the transfer. Wake its blocked network read too.
                    for pending in std::iter::once(job).chain(rx.try_iter()) {
                        if let Job::Event(_, control) = pending { control.cancel(); }
                    }
                    break;
                }
                if waiting.swap(false, Ordering::AcqRel) { SignalToUI::set_ui_signal(); }
                let (id, result) = match job {
                    Job::Shutdown => break,
                    Job::Clear(ids) => {
                        store.items.retain(|item| !ids.contains(&item.id));
                        store.save(Some(&ids));
                        continue;
                    }
                    Job::Cancel(id) => (id, Err(io::ErrorKind::Interrupted.into())),
                    Job::Event(event, control) => match &*event {
                        RuntimeEvent::DownloadRequested { url, filename, mime, bytes, .. } => {
                            if !private(url, filename) {
                                let item = store.save_completed(url, filename, mime, bytes, crate::history_store::now_ms());
                                send(Update::Finished(item.clone()));
                            }
                            continue;
                        }
                        RuntimeEvent::DownloadStarted { id, url, filename, mime, total_bytes, referrer } => {
                            if private(url, filename) { control.cancel(); continue; }
                            let mut item = store.item(url, filename, mime, *total_bytes, crate::history_store::now_ms());
                            match StagedFile::create(&store.downloads_dir) {
                                Ok((part, file)) => {
                                    let progress = Arc::new(Progress { control, ..Default::default() });
                                    send(Update::Started(item.clone(), progress.clone()));
                                    running.insert(*id, Transfer { item, referrer: referrer.clone(), progress, file, part, sample: (Instant::now(), 0) });
                                }
                                Err(error) => {
                                    control.cancel();
                                    item.finish(Err(error));
                                    store.items.push(item.clone());
                                    store.save(None);
                                    send(Update::Finished(item));
                                }
                            }
                            continue;
                        }
                        RuntimeEvent::DownloadChunk { id, bytes } => {
                            let Some(download) = running.get_mut(id) else { continue };
                            match download.write(bytes) {
                                Ok(()) => {
                                    // Coalesce writes until the UI takes a sample. The last
                                    // write before a network pause must still wake it.
                                    if !dirty.swap(true, Ordering::AcqRel) { send(Update::Progress); }
                                    continue;
                                }
                                Err(e) => (*id, Err(e)),
                            }
                        }
                        RuntimeEvent::DownloadFinished { id } => (*id, Ok(())),
                        RuntimeEvent::DownloadFailed { id, error } => (*id, Err(io::Error::other(error.clone()))),
                        _ => continue,
                    },
                };
                if let Some(download) = running.remove(&id) {
                    let item = download.finish(&store, result);
                    store.items.push(item.clone());
                    store.save(None);
                    send(Update::Finished(item));
                }
            }
            for download in running.values() { download.progress.control.cancel(); }
        }).map_err(io::Error::other)?.detach();
        Ok(Self { tx, updates, progress_pending, pending: VecDeque::new(), retry, stopped })
    }

    fn submit(&mut self, job: Job) {
        self.pending.push_back(job);
        self.flush();
    }

    fn flush(&mut self) {
        while let Some(job) = self.pending.pop_front() {
            self.retry.store(true, Ordering::Release);
            match self.tx.try_send(job) {
                Ok(()) => self.retry.store(false, Ordering::Release),
                Err(TrySendError::Full(job)) => { self.pending.push_front(job); break; }
                Err(TrySendError::Disconnected(_)) => { error!("browser: download writer stopped"); break; }
            }
        }
    }
}

fn private(url: &str, filename: &str) -> bool {
    crate::history_store::private_text(url) || crate::history_store::private_text(filename)
}

impl DownloadManager {
    fn attach(&mut self, cx: &Cx) {
        if self.writer.is_none() {
            let history = match &self.history_path {
                Some(HistoryFile::Profile(path)) => Some(path.clone()),
                _ => None,
            };
            match DownloadWriter::spawn(cx, self.downloads_dir.clone(), history) {
                Ok(writer) => self.writer = Some(writer),
                Err(err) => error!("browser: cannot start download writer: {err}"),
            }
        }
    }

    pub(crate) fn sink(&self) -> Option<DownloadSink> {
        let writer = self.writer.as_ref()?;
        let tx = writer.tx.clone();
        let stopped = writer.stopped.clone();
        Some(Arc::new(move |event, control| {
            if stopped.load(Ordering::Acquire)
                || tx.send(Job::Event(Arc::new(event), control.clone())).is_err()
                || stopped.load(Ordering::Acquire) {
                control.cancel();
                return false;
            }
            true
        }))
    }

    pub(crate) fn enqueue(&mut self, cx: &Cx, event: Arc<RuntimeEvent>) {
        self.attach(cx);
        let control = match &*event {
            RuntimeEvent::DownloadStarted { id, .. } => DownloadControl::for_id(*id),
            _ => DownloadControl::default(),
        };
        if let Some(writer) = &mut self.writer { writer.submit(Job::Event(event, control)); }
    }

    pub(crate) fn shutdown(&mut self) {
        for (_, progress) in self.active.values() { progress.control.cancel(); }
        self.writer = None;
    }

    fn progress(&self, id: u64) -> Option<&Progress> {
        self.active.get(&id).map(|(_, p)| p.as_ref())
    }

    fn set_paused(&self, id: u64, paused: bool) {
        if let Some(progress) = self.progress(id) { progress.control.set_paused(paused); }
    }

    fn update(&mut self, update: Update) {
        match update {
            Update::Loaded(items) => self.items = items,
            Update::Progress => {
                if let Some(writer) = &self.writer { writer.progress_pending.swap(false, Ordering::AcqRel); }
            }
            Update::Started(item, progress) => {
                self.active.insert(item.id, (self.items.len(), progress));
                self.items.push(item);
            }
            Update::Finished(item) => {
                if let Some((index, _)) = self.active.remove(&item.id) { self.items[index] = item; }
                else { self.items.push(item); }
            }
        }
    }

    pub(crate) fn drain(&mut self) -> bool {
        let mut changed = false;
        if let Some(writer) = &mut self.writer { writer.flush(); }
        while let Some(update) = self.writer.as_ref().and_then(|w| w.updates.try_recv().ok()) {
            self.update(update);
            changed = true;
        }
        for (index, progress) in self.active.values() {
            let count = progress.bytes_written.load(Ordering::Acquire);
            changed |= self.items[*index].received_bytes != count;
            self.items[*index].received_bytes = count;
        }
        changed
    }

    #[cfg(test)]
    pub(crate) fn wait_for_completion(&mut self) {
        loop {
            let update = self.writer.as_ref().unwrap().updates.recv_timeout(Duration::from_secs(1)).unwrap();
            let finished = matches!(update, Update::Finished(_));
            self.update(update);
            if finished { break; }
        }
    }

    fn cancel(&mut self, id: u64) {
        if let Some((_, progress)) = self.active.get(&id) {
            let id = progress.control.id();
            progress.control.command(PageCommand::CancelDownload { id });
            if let Some(writer) = &mut self.writer { writer.submit(Job::Cancel(id)); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_net::{BodyWriter, CancelToken, IncomingBody, NetError, NetLimits, NetTransport,
        RawHttpRequest, RawHttpResponse, StreamHead, StreamRequest, StreamResponse, Url};
    use makepad_web_runtime::{FetchPool, NavFetchJob, RuntimeConfig};

    #[test]
    fn download_sanitize_blocks_path_traversal_and_resolves_collisions() {
        for (raw, expected) in [("../../etc/passwd","passwd"), ("..\\..\\.a\0\nb","ab"),
            ("..","download"), ("logs/","download"), ("NUL.txt","_NUL.txt"), ("one:stream","one_stream")] {
            assert_eq!(DownloadManager::sanitize_filename(raw), expected);
        }
        let dir = std::env::temp_dir().join(format!("browser-download-names-{}", std::process::id()));
        let mut manager = DownloadManager::load(dir.clone(), None);
        for (name, data) in [("file.bin", &b"first"[..]), ("file (1).bin", &b"second"[..])] {
            assert_eq!(manager.unique_path("../file.bin"), dir.join(name));
            let item = manager.save_completed("https://a.test/f", "../file.bin", "application/octet-stream", data, 4);
            assert_eq!(item.state, DownloadState::Completed, "{:?}", item.error);
            assert_eq!(item.filename, name);
            assert_eq!(fs::read(&item.saved_path).unwrap(), data);
        }
        assert_eq!(fs::read(dir.join("file.bin")).unwrap(), b"first");
        assert_eq!(fs::read_dir(&dir).unwrap().filter(|e| e.as_ref().unwrap().file_name() != ".makepad.quarantine").count(), 2, "staging files are removed");

        std::thread::scope(|scope| {
            let writers = [b'A', b'B'].map(|byte| {
                let folder = dir.clone();
                scope.spawn(move || {
                    let mut manager = DownloadManager::load(folder, None);
                    let item = manager.save_completed("", "shared.bin", "", &[byte], 0);
                    (byte, item.saved_path.clone())
                })
            });
            for writer in writers {
                let (byte, path) = writer.join().unwrap();
                assert_eq!(fs::read(path).unwrap(), [byte], "simultaneous saves each keep their own bytes");
            }
        });
        assert!(dir.join("shared (1).bin").is_file());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn download_manager_persists_and_reloads_json() {
        let dir = std::env::temp_dir().join(format!("browser-download-history-{}", std::process::id()));
        let path = dir.join("downloads.json");
        let files = dir.join("files");
        let mut manager = DownloadManager::load(files.clone(), Some(path.clone()));
        let first = manager.save_completed("https://a.test/", "a&b.txt", "text/plain", b"x", 8).clone();
        let mut next = DownloadManager::load(files.clone(), Some(path.clone()));
        assert_eq!(next.items(), &[first.clone()]);
        assert!(next.page_url("#fff", "#000").contains("a%26amp%3Bb"));
        assert!(next.save_completed("", "f", "", b"", 9).id > first.id);
        next.clear_finished();
        assert!(DownloadManager::load(files, Some(path.clone())).items().is_empty());
        assert_eq!(fs::read(&first.saved_path).unwrap(), b"x", "clear keeps saved files");
        fs::write(&path, b"broken json").unwrap();
        let mut broken = DownloadManager::load(first.saved_path, Some(path));
        assert!(broken.items().is_empty());
        let failed = broken.save_completed("", "f", "", b"x", 10);
        assert!(failed.state == DownloadState::Failed && failed.error.is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn download_chunked_stream_publishes_or_cancels_without_overwriting() {
        use std::{io::{BufRead, BufReader, Read}, net::TcpListener};

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let dir = std::env::temp_dir().join(format!("browser-chunked-{}", std::process::id()));
        let mut manager = DownloadManager::load(dir.clone(), None);
        manager.attach(&cx);
        let config = RuntimeConfig { download_sink: manager.sink(), fetch_workers: 1, ..Default::default() };
        let pool = FetchPool::spawn_socket(&config, NetLimits { max_body_bytes: 32, ..Default::default() });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/file.pdf?secret#secret", listener.local_addr().unwrap())).unwrap();
        let parts = || fs::read_dir(&dir).unwrap().filter_map(|entry| {
            let path = entry.unwrap().path();
            (path.extension()?.to_str()? == "part").then_some(path)
        }).collect::<Vec<_>>();
        let timeout = Duration::from_secs(1);
        for (index, name) in ["file.pdf", "file (1).pdf", "file (2).pdf", "file (2).pdf"].into_iter().enumerate() {
            pool.submit_navigation(NavFetchJob::browser(url.clone())).unwrap();
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(timeout)).unwrap();
            for line in BufReader::new(&socket).lines() { if line.unwrap().is_empty() { break; } }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n%PDF\r\n").unwrap();
            loop {
                let update = manager.writer.as_ref().unwrap().updates.recv_timeout(timeout).unwrap();
                let wrote = matches!(update, Update::Progress);
                manager.update(update);
                if wrote { break; }
            }
            manager.drain();
            let item = manager.items().last().unwrap();
            assert_eq!(item.state, DownloadState::InProgress);
            assert_eq!((item.received_bytes, item.total_bytes), (4, None));
            assert!(!item.url.contains("secret"));
            assert!(!dir.join(name).exists());
            let part = parts();
            assert_eq!(part.len(), 1);
            assert_eq!(fs::read(&part[0]).unwrap(), b"%PDF");
            if index == 3 {
                drop(socket);
                manager.wait_for_completion();
                let failed = manager.items().last().unwrap();
                assert_eq!(failed.state, DownloadState::Failed, "{:?}", failed.error);
                assert_eq!(failed.received_bytes, 4);
                assert!(!dir.join(name).exists());
            } else if index == 2 {
                let id = item.id;
                socket.write_all(b"1\r\n-\r\n").unwrap();
                let update = manager.writer.as_ref().unwrap().updates.recv_timeout(timeout).unwrap();
                assert!(matches!(update, Update::Progress));
                manager.update(update);
                manager.drain();
                assert_eq!(manager.items().last().unwrap().received_bytes, 5);
                manager.set_paused(id, true);
                manager.cancel(id);
                manager.wait_for_completion();
                assert_eq!(manager.items().last().unwrap().state, DownloadState::Canceled);
                assert!(!dir.join(name).exists());
                match socket.read(&mut [0]) {
                    Ok(n) => assert_eq!(n, 0, "cancel closes the stream before the final chunk"),
                    Err(err) => assert!(matches!(err.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted), "{err}"),
                }
            } else {
                let body = vec![b'a' + index as u8; 256 * 1024];
                write!(socket, "{:x};x=1\r\n", body.len()).unwrap();
                socket.write_all(&body).unwrap();
                socket.write_all(b"\r\n0\r\nX-Test: done\r\n\r\n").unwrap();
                manager.wait_for_completion();
                let item = manager.items().last().unwrap();
                assert_eq!(item.state, DownloadState::Completed, "{:?}", item.error);
                assert_eq!(item.saved_path, dir.join(name));
                assert_eq!(fs::read(&item.saved_path).unwrap(), [b"%PDF", body.as_slice()].concat());
                let mark = makepad_file_preview::quarantine::read(&item.saved_path).expect("published quarantine");
                assert_eq!(mark.url, format!("{}/file.pdf", url.origin()));
                assert_eq!(mark.origin, url.origin().to_string());
                #[cfg(windows)]
                {
                    let mut stream = item.saved_path.as_os_str().to_owned();
                    stream.push(":Zone.Identifier");
                    assert_eq!(fs::read(stream).unwrap(), b"[ZoneTransfer]\r\nZoneId=3\r\n");
                }
            }
            assert!(parts().is_empty());
        }
        for corrupt in [false, true] {
            pool.submit_navigation(NavFetchJob::browser(url.clone())).unwrap();
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(timeout)).unwrap();
            for line in BufReader::new(&socket).lines() { if line.unwrap().is_empty() { break; } }
            // A stored DEFLATE block in a zlib wrapper. Content-Length counts the
            // wrapper too, whereas disk progress counts only the decoded bytes.
            let mut coded = *b"\x78\x01\x01\x04\x00\xfb\xff%PDF\x02\x56\x01\x00";
            if corrupt { *coded.last_mut().unwrap() ^= 1; }
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Encoding: deflate\r\nContent-Length: {}\r\n\r\n", coded.len()).unwrap();
            socket.write_all(&coded).unwrap();
            manager.wait_for_completion();
            let item = manager.items().last().unwrap();
            if corrupt {
                assert_eq!(item.state, DownloadState::Failed, "{:?}", item.error);
                assert!(!dir.join("file (3).pdf").exists());
            } else {
                assert_eq!(item.state, DownloadState::Completed, "{:?}", item.error);
                assert_eq!(item.received_bytes, 4);
                assert_eq!(fs::read(&item.saved_path).unwrap(), b"%PDF");
            }
            assert!(parts().is_empty());
        }
        assert_eq!(fs::read(dir.join("file.pdf")).unwrap()[4], b'a');
        fs::remove_dir_all(dir).unwrap();
    }

    // Like a multiplexed transport, this supplies one pull body per response.
    // No HTTP/1 parsing, buffered fallback or external network is available.
    struct StreamOnly(mpsc::Sender<(BodyWriter, CancelToken)>);

    impl NetTransport for StreamOnly {
        fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
            Err(NetError::InvalidHttp("download requested a buffered response"))
        }

        fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
            let (writer, body) = IncomingBody::pipe(DOWNLOAD_CHUNK_BYTES, cancel.clone())?;
            let (status, headers) = if req.url.path() == "/go" {
                writer.finish(vec![])?;
                (302, vec![("location".into(), "/stream.bin?secret".into()), ("set-cookie".into(), "ticket=yes; Path=/; Secure".into())])
            } else {
                assert_eq!(req.url.path(), "/stream.bin");
                assert!(req.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("cookie") && v == "ticket=yes"));
                self.0.send((writer, cancel)).unwrap();
                (200, vec![("content-type".into(), "application/octet-stream".into())])
            };
            let head = StreamHead { status, headers, status_text: None, peer_ip: Some("192.0.2.1".parse().unwrap()) };
            Ok(StreamResponse { head, body })
        }
    }

    #[test]
    fn download_after_redirect_bounds_writes_and_resumes_a_paused_body() {
        #[derive(Default)]
        struct Counters {
            transfer: std::sync::OnceLock<Arc<Progress>>,
            delivered: AtomicU64,
            peak: AtomicU64,
        }

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let dir = std::env::temp_dir().join(format!("browser-transfer-{}", std::process::id()));
        let mut manager = DownloadManager::load(dir.clone(), None);
        manager.attach(&cx);
        let sink = manager.sink().unwrap();
        let counts = Arc::new(Counters::default());
        let measured = counts.clone();
        let config = RuntimeConfig {
            download_sink: Some(Arc::new(move |event, control| {
                if let RuntimeEvent::DownloadChunk { bytes, .. } = &event {
                    assert!((1..=DOWNLOAD_CHUNK_BYTES).contains(&bytes.len()));
                    let n = bytes.len() as u64;
                    let sent = measured.delivered.fetch_add(n, Ordering::Relaxed) + n;
                    let disk = measured.transfer.get().unwrap().bytes_written.load(Ordering::Acquire);
                    measured.peak.fetch_max(sent - disk, Ordering::Relaxed);
                    if sent == 1 { control.set_paused(true); }
                }
                sink(event, control)
            })),
            ..Default::default()
        };
        let (opened, response) = mpsc::channel();
        let pool = FetchPool::spawn_with_transport(StreamOnly(opened), &config, NetLimits { max_body_bytes: 32, ..Default::default() });
        pool.submit_navigation(NavFetchJob::browser(Url::parse("https://files.test/go").unwrap())).unwrap();
        let wait = Duration::from_secs(2);
        let (mut body, cancel) = response.recv_timeout(wait).unwrap();
        while manager.active.is_empty() {
            let update = manager.writer.as_ref().unwrap().updates.recv_timeout(wait).unwrap();
            manager.update(update);
        }
        let id = manager.items()[0].id;
        assert!(counts.transfer.set(manager.active[&id].1.clone()).is_ok());
        body.write(b"A").unwrap();
        let update = manager.writer.as_ref().unwrap().updates.recv_timeout(wait).unwrap();
        assert!(matches!(update, Update::Progress));
        manager.update(update);
        manager.drain();
        let control = &manager.progress(id).unwrap().control;
        assert!(control.can_pause() && control.is_paused());
        assert_eq!(manager.items()[0].received_bytes, 1);
        assert!(!dir.join("stream.bin").exists());
        let block = vec![b'B'; DOWNLOAD_CHUNK_BYTES];
        assert_eq!(body.try_write(&block).unwrap(), block.len());
        assert_eq!(body.try_write(&block).unwrap(), 0, "the paused producer is out of byte credit");
        manager.set_paused(id, false);
        assert!(!control.is_paused());
        let t3 = std::env::var("MAKEPAD_DOWNLOAD_T3").as_deref() == Ok("1");
        let total = if t3 { 2usize << 30 } else { 17 * WRITER_WINDOW };
        for _ in 2..total / block.len() { body.write(&block).unwrap(); }
        body.write(&block[1..]).unwrap();
        body.finish(vec![]).unwrap();
        manager.wait_for_completion();
        let item = &manager.items()[0];
        let peak = counts.peak.load(Ordering::Acquire);
        assert_eq!(item.state, DownloadState::Completed, "{:?}", item.error);
        assert_eq!(counts.delivered.load(Ordering::Acquire), total as u64);
        assert_eq!(item.received_bytes, total as u64);
        assert_eq!(fs::metadata(&item.saved_path).unwrap().len(), total as u64);
        assert!((1..=WRITER_WINDOW as u64).contains(&peak), "{peak} bytes awaiting disk");
        assert!(!cancel.is_cancelled());
        let mark = makepad_file_preview::quarantine::read(&item.saved_path).unwrap();
        assert_eq!(mark.url, "https://files.test/stream.bin");
        if t3 { eprintln!("downloaded {total} bytes, peak {peak} bytes awaiting disk"); }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn dangerous_names_survive_neither_bidi_disguise_nor_case_change() {
    let mut store = DownloadManager::default();
    let item = store.item("https://site.test/", "note\u{202e}.txt.\u{2066}ExE ", "", None, 1);
    assert_eq!(item.filename, "note.txt.ExE");
    assert!(item.requires_confirmation());
    assert!(!store.item("", "guide.pdf", "", None, 1).requires_confirmation());
}


#[test]
fn encrypted_download_index_migrates_appends_and_clears() {
    let profile = crate::persist::TestProfile::new("download-index");
    let path = profile.dir.join("downloads.json");
    let mut legacy = DownloadManager::load(profile.dir.join("files"), Some(path.clone()));
    let first = legacy.save_completed("https://source.test/", "guide.txt", "", b"x", 8).clone();
    let _writer = profile.start();
    let mut manager = DownloadManager::load(profile.dir.join("files"), None);
    manager.open_history(&path).unwrap();
    assert!(!path.exists());
    assert_eq!(manager.items(), &[first]);
    manager.save_completed("https://source.test/", "note.txt", "", b"y", 9);
    drop(manager);
    let mut manager = DownloadManager::default();
    manager.open_history(&path).unwrap();
    assert_eq!(manager.items().len(), 2);
    manager.clear_finished();
    drop(manager);
    let mut manager = DownloadManager::default();
    manager.open_history(&path).unwrap();
    assert!(manager.items().is_empty());
}
