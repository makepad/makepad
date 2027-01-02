//! When a session's submitted GPU work may be read by someone else (an encoder, another process):
//! one frame completion for every backend. Linux answers with a sync_file once the frame is on
//! the queue (the reader's GPU waits on it, no CPU wait), Metal once the command buffers ran,
//! D3D11 at once (its shared textures' keyed mutex orders the reader on the GPU).
//!
//! A completion is plain data. The backend holds a [`CompletionReply`], which carries no code of
//! the app's: answering it stores the answer, wakes who waits for this completion and rings the
//! session, whatever thread or lock the backend answers under.
use crate::{doorbell::Doorbell, Hal};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// A sync_file the reader's GPU waits on (Linux).
#[cfg(unix)]
pub type SyncFile = std::os::fd::OwnedFd;
/// No sync_file off unix (never made there).
#[cfg(not(unix))]
pub struct SyncFile {
    _never: (),
}

// Off unix a SyncFile has no niche, so the answer's Option is tagged.
#[cfg(not(unix))]
relax_api::option_layouts! {
    SyncFile,
}

/// The answer: complete (`None`), complete once the sync_file signals, or failed.
pub type Answer = Result<Option<SyncFile>, String>;

/// Where a completion's answer lands. A leaf lock: nothing is called while it is held.
#[derive(Default)]
struct CompletionSlot {
    answer: Mutex<Option<Answer>>,
    answered: Condvar,
}

impl CompletionSlot {
    /// Stores the first answer and wakes who waits for it; false when it was answered before.
    fn answer(&self, value: Answer) -> bool {
        let mut answer = crate::lock(&self.answer);
        if answer.is_some() {
            return false;
        }
        *answer = Some(value);
        drop(answer);
        self.answered.notify_all();
        true
    }
}

/// The answer for one more reader: a sync_file of its own.
fn copy(answer: &Answer) -> Answer {
    match answer {
        Ok(None) => Ok(None),
        #[cfg(unix)]
        Ok(Some(sync)) => sync.try_clone().map(Some).map_err(|e| format!("the frame's sync_file: {e}")),
        #[cfg(not(unix))]
        Ok(Some(_)) => Ok(None),
        Err(e) => Err(e.clone()),
    }
}

/// A frame's completion: its answer, once there is one, for any number of looks.
#[derive(Clone)]
pub struct Completion {
    slot: Arc<CompletionSlot>,
}

#[relax_api::relax_api(marked)]
impl Completion {
    /// `None` while the backend has not answered yet.
    pub fn poll(&self) -> Option<Answer> {
        crate::lock(&self.slot.answer).as_ref().map(copy)
    }

    /// Waits up to `timeout` for the answer, on the completion itself: no pump has to turn for
    /// it. `None` on timeout.
    #[relax_api::relax_api(loader = "the host's wait: JIT code polls `makepad_hal::hal_frame_completion`")]
    pub fn wait(&self, timeout: Duration) -> Option<Answer> {
        crate::may_wait();
        let answer = crate::lock(&self.slot.answer);
        let answer = self.slot.answered.wait_timeout_while(answer, timeout, |a| a.is_none());
        answer.unwrap_or_else(|e| e.into_inner()).0.as_ref().map(copy)
    }
}

#[cfg(all(test, any(all(target_os = "linux", not(makepad_os)), target_os = "android")))]
impl Completion {
    /// Keeps the backend's thread at its answer while the guard lives.
    pub(crate) fn hold(&self) -> std::sync::MutexGuard<'_, Option<Answer>> {
        crate::lock(&self.slot.answer)
    }
}

/// The backend's side of a [`Completion`]: answered once. Dropped unanswered it answers with an
/// error, so nobody waits for a reply that is gone.
pub struct CompletionReply {
    slot: Arc<CompletionSlot>,
    bell: Option<Doorbell>,
}

impl CompletionReply {
    fn new(bell: Option<Doorbell>) -> (Completion, CompletionReply) {
        let slot = Arc::new(CompletionSlot::default());
        (Completion { slot: slot.clone() }, CompletionReply { slot, bell })
    }

    /// A pair that rings no session: for a backend's own completions, which it polls or waits on.
    pub fn unrung() -> (Completion, CompletionReply) {
        CompletionReply::new(None)
    }

    pub fn send(self, answer: Answer) {
        self.answer(answer);
    }

    fn answer(&self, answer: Answer) {
        if self.slot.answer(answer) {
            if let Some(bell) = &self.bell { bell.ring(); }
        }
    }
}

impl Drop for CompletionReply {
    fn drop(&mut self) {
        // (after `send` the slot has its answer: this one is refused)
        self.answer(Err("the frame's completion was dropped unanswered".into()));
    }
}

/// The completions the ops handed out, by number, each with the session that owns it. A leaf lock.
#[derive(Default)]
pub(crate) struct Pending {
    last: u64,
    pub(crate) open: HashMap<u64, (u32, Completion)>,
}

impl Pending {
    fn add(&mut self, session: u32, completion: Completion) -> u64 {
        self.last += 1;
        self.open.insert(self.last, (session, completion));
        self.last
    }

    /// The completions of the sessions `ended` picks go, each answered with `why`.
    fn end(&mut self, why: &str, ended: impl Fn(u32) -> bool) {
        self.open.retain(|_, (session, completion)| {
            let stays = !ended(*session);
            if !stays {
                completion.slot.answer(Err(why.into()));
            }
            stays
        });
    }
}

#[relax_api::relax_api(loader = "the loader's HAL: JIT code reaches it through the `hal_*` ops")]
impl Hal {
    /// The completion of everything `session` submitted so far; the session's pump gets a `Wake`
    /// when it answers. Fails at once for a session or a renderer that cannot have one.
    pub fn frame_completion(&self, session: u32) -> Result<Completion, String> {
        self.ask_completion(session, |completion| completion)
    }

    /// [`Hal::frame_completion`] kept by number for the ops, until its session closes.
    pub(crate) fn open_completion(&self, session: u32) -> Result<u64, String> {
        // added with the state held: a close cannot fall between the question and its entry
        self.ask_completion(session, |completion| crate::lock(&self.completions).add(session, completion))
    }

    fn ask_completion<R>(&self, session: u32, keep: impl FnOnce(Completion) -> R) -> Result<R, String> {
        let mut state = self.state();
        let state = &mut *state;
        state.world.session_mut(session).filter(|s| s.attached && !s.closing).ok_or("closed HAL session")?;
        let backend = state.backend.as_mut().map(|(_, b)| b).ok_or("no renderer")?;
        let (completion, reply) = CompletionReply::new(Some(Doorbell::session(&self.sig, session)));
        backend.frame_completion(session, reply);
        match completion.poll() {
            Some(Err(refused)) => Err(refused),
            _ => Ok(keep(completion)),
        }
    }

    pub(crate) fn completion(&self, id: u64) -> Option<Completion> {
        crate::lock(&self.completions).open.get(&id).map(|(_, completion)| completion.clone())
    }

    /// `session` closed: what it still waits for fails now.
    pub(crate) fn end_completions(&self, session: u32) {
        crate::lock(&self.completions).end("the completion's session closed", |s| s == session);
    }

    /// Every session's, as the renderer goes for good.
    pub(crate) fn end_all_completions(&self) {
        crate::lock(&self.completions).end("the HAL ended", |_| true);
    }
}

thread_local! {
    static LAST_ERROR: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn failed(error: String) {
    LAST_ERROR.with(|e| *e.borrow_mut() = error);
}

/// [`Hal::frame_completion`]: its number for `hal_frame_completion_poll` and
/// `hal_frame_completion_wait`, to be given back with `hal_frame_completion_drop`; 0 when failed
/// (`hal_frame_completion_error`). The session's pump gets a `Wake` once it answers.
#[relax_api::relax_api]
pub fn hal_frame_completion(session: u32) -> u64 {
    Hal::global().open_completion(session).unwrap_or_else(|error| {
        failed(error);
        0
    })
}

/// An op's answer: 0 none yet; 1 complete, `fd` a sync_file the caller owns (-1: none); -1 failed.
fn answer(answer: Option<Answer>, fd: &mut i32) -> i32 {
    match answer {
        None => 0,
        Some(Ok(sync)) => {
            *fd = sync.map_or(-1, raw_fd);
            1
        }
        Some(Err(error)) => {
            failed(error);
            -1
        }
    }
}

fn unknown() -> Option<Answer> {
    Some(Err("unknown frame completion, or its session closed".into()))
}

/// Polls completion `id`: 0 pending; 1 complete, `fd` a sync_file the caller owns that the
/// reader's GPU waits on (-1: none, the work is complete); -1 failed (or unknown).
#[relax_api::relax_api]
pub fn hal_frame_completion_poll(id: u64, fd: &mut i32) -> i32 {
    answer(Hal::global().completion(id).map_or_else(unknown, |c| c.poll()), fd)
}

/// [`hal_frame_completion_poll`] that waits up to `timeout_ns` for the answer, for a thread of the
/// reader's own (never the UI thread). It needs no turn of the session's pump, and ends when the
/// session closes.
#[relax_api::relax_api]
pub fn hal_frame_completion_wait(id: u64, timeout_ns: u64, fd: &mut i32) -> i32 {
    answer(Hal::global().completion(id).map_or_else(unknown, |c| c.wait(Duration::from_nanos(timeout_ns))), fd)
}

#[cfg(unix)]
fn raw_fd(sync: SyncFile) -> i32 {
    std::os::fd::IntoRawFd::into_raw_fd(sync)
}

#[cfg(not(unix))]
fn raw_fd(_sync: SyncFile) -> i32 {
    -1
}

/// Gives completion `id` back, answered or not.
#[relax_api::relax_api]
pub fn hal_frame_completion_drop(id: u64) {
    let gone = crate::lock(&Hal::global().completions).open.remove(&id);
    drop(gone);
}

/// The text of this thread's last failed completion op: its first `out.len()` bytes are
/// written, its length is returned.
#[relax_api::relax_api]
pub fn hal_frame_completion_error(out: &mut [u8]) -> u64 {
    LAST_ERROR.with(|e| {
        let e = e.borrow();
        let n = e.len().min(out.len());
        out[..n].copy_from_slice(&e.as_bytes()[..n]);
        e.len() as u64
    })
}

/// (`hal::end_run`) The ended app's completions: nothing polls them any more.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn end_run() {
    if let Some(hal) = crate::GLOBAL.get() {
        crate::lock(&hal.completions).end("the run ended", |_| true);
    }
}
