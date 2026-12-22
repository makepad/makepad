//! The profile's files, written off the UI thread.
//!
//! A change stages the file's new content (or bumps the revision of a store that tracks its own)
//! and wakes one worker. The worker lets further changes gather for a moment, then writes only
//! what is newest: a private sibling file, synced, renamed over the old one. Waking never blocks
//! and never queues: a wake already waiting covers every change made before it is taken.
//! A clean exit waits for the last round ([`ProfileWriter::finish`]).
#![forbid(unsafe_code)]

use makepad_widgets::makepad_platform::thread::{ThreadOptions, ThreadSpawner};
use makepad_widgets::log;
#[cfg(test)]
use makepad_widgets::Cx;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

#[cfg(not(target_arch = "wasm32"))]
#[path = "profile_crypto.rs"]
mod profile_crypto;

/// Incognito is a launch mode. A running persistent profile never changes
/// identity underneath live tabs or queued writes.
pub(crate) fn incognito() -> bool {
    static PRIVATE: OnceLock<bool> = OnceLock::new();
    *PRIVATE.get_or_init(|| crate::launch::switch_from(&std::env::args().skip(1).collect::<Vec<_>>(),
        "--incognito", std::env::var("MAKEPAD_BROWSER_INCOGNITO").ok().as_deref()))
}

/// How long changes gather before they are written.
const GATHER: Duration = Duration::from_millis(250);
/// The longest an exit waits for a disk that does not answer.
const FINISH_WAIT: Duration = Duration::from_secs(5);

type Encode = Box<dyn FnOnce() -> String + Send>;
type Flush = Arc<dyn Fn() -> io::Result<()> + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// One file of the profile. The newest staged content is all it holds.
pub(crate) struct ProfileFile {
    path: PathBuf,
    staged: Mutex<Option<Encode>>,
    incremental: OnceLock<Flush>,
    wake: SyncSender<()>,
}

impl ProfileFile {
    pub(crate) fn path(&self) -> &Path { &self.path }

    /// Replaces what is to be written; `encode` runs on the worker, once, or never when newer
    /// content comes first.
    pub(crate) fn stage(&self, encode: impl FnOnce() -> String + Send + 'static) {
        let old = lock(&self.staged).replace(Box::new(encode));
        drop(old);
        let _ = self.wake.try_send(());
    }

    /// Let a store own the data format while the profile owns ordering and shutdown.
    pub(crate) fn attach(&self, flush: impl Fn() -> io::Result<()> + Send + Sync + 'static) {
        assert!(self.incremental.set(Arc::new(flush)).is_ok());
    }

    pub(crate) fn wake(&self) { let _ = self.wake.try_send(()); }

    fn flush(&self) -> io::Result<()> {
        if let Some(flush) = self.incremental.get() { return flush(); }
        let Some(encode) = lock(&self.staged).take() else { return Ok(()) };
        let text = encode();
        let written = write_private(&self.path, text.as_bytes());
        if written.is_err() {
            // Kept for the next round, unless newer content came meanwhile.
            lock(&self.staged).get_or_insert_with(|| Box::new(move || text));
        }
        written
    }
}

/// The browser profile's folder and the worker that writes it; `Default` keeps nothing on disk.
pub(crate) struct ProfileWriter {
    #[cfg(not(target_arch = "wasm32"))]
    encryption: Option<makepad_web_net::storage::paged::ProfileEncryption>,
    dir: Option<PathBuf>,
    sources: Arc<Mutex<Vec<(&'static str, Flush)>>>,
    wake: SyncSender<()>,
    closing: Arc<AtomicBool>,
    /// The worker's last word; `None` once there is no worker.
    done: Mutex<Option<Receiver<()>>>,
}

impl Default for ProfileWriter {
    fn default() -> Self { Self::build(None).0 }
}

impl ProfileWriter {
    fn build(dir: Option<PathBuf>) -> (Self, Receiver<()>) {
        let (wake, woken) = mpsc::sync_channel(1);
        (Self {
            #[cfg(not(target_arch = "wasm32"))]
            encryption: None,
            dir, sources: Arc::default(), wake, closing: Arc::default(), done: Mutex::default() }, woken)
    }

    /// The writer of the profile in `dir`, a folder only this user can enter.
    pub(crate) fn start(spawner: &ThreadSpawner, dir: Option<PathBuf>) -> Self {
        Self::start_mode(spawner, dir, incognito())
    }

    pub(crate) fn start_mode(spawner: &ThreadSpawner, dir: Option<PathBuf>, ephemeral: bool) -> Self {
        let Some(dir) = dir.filter(|_| !ephemeral) else { return Self::default() };
        let (mut writer, woken) = Self::build(Some(dir.clone()));
        #[cfg(not(target_arch = "wasm32"))]
        {
            #[cfg(not(test))]
            let provider = profile_crypto::SystemKeys;
            #[cfg(test)]
            let provider = profile_crypto::TestKey([0x42; 32]);
            match profile_crypto::open(&dir, &provider) {
                Ok(key) => writer.encryption = Some(key),
                Err(err) => {
                    log!("browser: encrypted profile unavailable, using memory only: {err}");
                    return Self::default();
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        { writer.dir = None; }
        writer.start_worker(spawner, woken)
    }

    fn start_worker(self, spawner: &ThreadSpawner, woken: Receiver<()>) -> Self {
        let writer = self;
        let (sources, closing) = (writer.sources.clone(), writer.closing.clone());
        let (last, done) = mpsc::sync_channel(1);
        let options = ThreadOptions { name: Some("profile-writer".into()), ..Default::default() };
        let spawned = spawner.spawn_worker(options, move || {
            while woken.recv().is_ok() {
                let due = Instant::now() + GATHER;
                while !closing.load(Ordering::Acquire) {
                    let Some(wait) = due.checked_duration_since(Instant::now()) else { break };
                    if woken.recv_timeout(wait).is_err() { break; }
                }
                // Read before the round: whatever is staged after it still gets one.
                let ending = closing.load(Ordering::Acquire);
                flush_all(&sources);
                if ending { break; }
            }
            let _ = last.send(());
        });
        match spawned {
            Ok(handle) => {
                handle.detach();
                *lock(&writer.done) = Some(done);
            }
            Err(err) => log!("browser: no profile writer, changes are saved at exit: {err}"),
        }
        writer
    }

    pub(crate) fn dir(&self) -> Option<&Path> { self.dir.as_deref() }

    /// The profile's file `name`; `None` when nothing is kept on disk.
    pub(crate) fn file(&self, name: &'static str) -> Option<Arc<ProfileFile>> {
        let path = self.dir.as_ref()?.join(name);
        let file = Arc::new(ProfileFile { path, staged: Mutex::default(), incremental: OnceLock::new(), wake: self.wake.clone() });
        let source = file.clone();
        self.add(name, move || source.flush());
        Some(file)
    }

    /// Adds a store that knows whether it changed: `flush` runs in every round.
    pub(crate) fn add(&self, name: &'static str, flush: impl Fn() -> io::Result<()> + Send + Sync + 'static) {
        lock(&self.sources).push((name, Arc::new(flush)));
    }

    pub(crate) fn wake_sender(&self) -> SyncSender<()> { self.wake.clone() }

    /// Asks for a round of writing. Never waits.
    pub(crate) fn wake(&self) { let _ = self.wake.try_send(()); }

    /// Writes what is left and ends the worker: for a clean exit, when no more frames are drawn.
    /// Only the first call waits for a disk that does not answer.
    pub(crate) fn finish(&self) {
        self.finish_within(if self.closing.load(Ordering::Acquire) { Duration::ZERO } else { FINISH_WAIT });
    }

    fn finish_within(&self, wait: Duration) {
        self.closing.store(true, Ordering::Release);
        self.wake();
        let mut done = lock(&self.done);
        if done.as_ref().is_some_and(|done| done.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Timeout)) {
            // The files are still the worker's: writing here too would mix two versions.
            log!("browser: the disk did not take the profile's last changes in time");
            return;
        }
        *done = None;
        flush_all(&self.sources);
    }
}

impl Drop for ProfileWriter {
    fn drop(&mut self) { self.finish(); }
}

fn flush_all(sources: &Mutex<Vec<(&'static str, Flush)>>) {
    let sources = lock(sources).clone();
    for (name, flush) in sources {
        if let Err(err) = flush() { log!("browser: could not save {name}: {err}"); }
    }
}

/// Creates `dir` for this user only, or closes it to others.
pub(crate) fn private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700).create(dir)?;
        if std::fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    builder.create(dir)
}

/// Writes `bytes` beside `path`, syncs them, then renames them over it, so a crash leaves the
/// old file or the new one. Only this user can read it. One writer per path at a time.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) { private_dir(dir)?; }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}", std::process::id()));
    let tmp = path.with_file_name(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&tmp).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    });
    if written.is_err() { let _ = std::fs::remove_file(&tmp); }
    written
}

/// One test's profile folder, gone with the test; `start` opens it as a run of the browser does.
#[cfg(test)]
pub(crate) struct TestProfile { cx: Cx, pub(crate) dir: PathBuf }

#[cfg(test)]
impl TestProfile {
    pub(crate) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("browser-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self { cx: Cx::new(Box::new(|_, _| {})), dir }
    }
    pub(crate) fn start(&self) -> ProfileWriter { ProfileWriter::start(&self.cx.thread_spawner(), Some(self.dir.clone())) }
}

#[cfg(test)]
impl Drop for TestProfile {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn a_busy_disk_never_blocks_changes_and_only_the_newest_is_written() {
        let profile = TestProfile::new("persist");
        let dir = &profile.dir;
        let (writer, woken) = ProfileWriter::build(Some(dir.clone()));
        let writer = writer.start_worker(&profile.cx.thread_spawner(), woken);
        let file = writer.file("a.json").unwrap();
        let rounds = Arc::new(AtomicUsize::new(0));
        let counted = rounds.clone();
        writer.add("rounds", move || { counted.fetch_add(1, Ordering::AcqRel); Ok(()) });

        // The worker is held inside a write; everything staged meanwhile returns at once.
        let (writing, is_writing) = mpsc::channel();
        let (release, held) = mpsc::channel::<()>();
        file.stage(move || { writing.send(()).unwrap(); held.recv().unwrap(); "0".into() });
        is_writing.recv().unwrap();
        let encoded = Arc::new(AtomicUsize::new(0));
        for i in 1..=100 {
            let encoded = encoded.clone();
            file.stage(move || { encoded.fetch_add(1, Ordering::AcqRel); i.to_string() });
            writer.wake();
        }
        writer.finish_within(Duration::ZERO);
        assert!(!file.path().exists(), "an exit that gives up leaves the file to the worker");
        release.send(()).unwrap();
        writer.finish_within(FINISH_WAIT);
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), "100", "a clean exit writes the newest change");
        assert_eq!(encoded.load(Ordering::Acquire), 1, "the changes in between cost nothing");
        assert!(rounds.load(Ordering::Acquire) <= 3, "a hundred wakes are one round");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1, "no temporary file stays");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(dir), mode(file.path())), (0o700, 0o600), "the profile is this user's alone");
        }
    }

    #[test]
    fn a_failed_write_is_kept_for_the_next_round_and_memory_profiles_have_no_files() {
        let profile = TestProfile::new("persist-retry");
        let dir = &profile.dir;
        let (writer, _woken) = ProfileWriter::build(Some(dir.clone()));
        let file = writer.file("a.json").unwrap();
        std::fs::write(dir, b"a file where the folder should be").unwrap();
        file.stage(|| "kept".into());
        assert!(file.flush().is_err());
        std::fs::remove_file(dir).unwrap();
        writer.finish();
        assert_eq!(std::fs::read_to_string(dir.join("a.json")).unwrap(), "kept");

        let memory = ProfileWriter::default();
        assert!(memory.dir().is_none() && memory.file("a.json").is_none());
        memory.wake();
    }
}
