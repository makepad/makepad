//! The clipboard between a page and its host: what a copy writes and a read returns, who may
//! read it, and the host interface the runtime talks to (`ClipboardHost`).
//!
//! Writes are synchronous hand-offs: the host queues them and puts them on the system
//! clipboard on its own thread. Reads are asynchronous: `request_read` asks, and the runtime
//! polls `poll_read` each turn until the answer is there. `MemoryClipboardHost` answers at once
//! from memory, for headless sessions and tests.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::Mutex;

/// The largest payload a page may write or read, in bytes over all its flavours.
pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;

/// One clipboard content in the flavours a page reads and writes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipboardPayload {
    pub text: Option<String>,
    pub html: Option<String>,
    pub png: Option<Vec<u8>>,
}

impl ClipboardPayload {
    /// Plain text alone.
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: Some(text.into()), ..Self::default() }
    }

    /// The bytes of all the flavours together.
    pub fn byte_len(&self) -> usize {
        self.text.as_ref().map_or(0, String::len) + self.html.as_ref().map_or(0, String::len)
            + self.png.as_ref().map_or(0, Vec::len)
    }

    /// Whether no flavour is offered.
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.html.is_none() && self.png.is_none()
    }

    /// The payload, or an error naming the cap when it is over `MAX_CLIPBOARD_BYTES`.
    pub fn checked(self) -> Result<Self, String> {
        if self.byte_len() > MAX_CLIPBOARD_BYTES {
            return Err(format!("clipboard payload over {MAX_CLIPBOARD_BYTES} bytes"));
        }
        Ok(self)
    }
}

/// Who may read the clipboard through `navigator.clipboard.read`/`readText`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClipboardReadPolicy {
    /// No page reads it: the default of a headless session.
    #[default]
    DenyAll,
    /// A read needs a user gesture, and the host's grant for the page's origin.
    PromptPerOrigin,
    /// Every read with a gesture is answered; for tests.
    AllowAllForTests,
}

/// The system clipboard as the runtime sees it. Calls come from the page's thread and must not
/// block on the UI thread.
pub trait ClipboardHost: Send + Sync {
    /// Puts `payload` on the clipboard for the page of `origin`.
    fn write(&self, origin: &str, payload: ClipboardPayload) -> Result<(), String>;
    /// Asks for the clipboard for the page of `origin`; the answer comes from `poll_read`.
    /// An error refuses the read at once (no grant for the origin, no clipboard).
    fn request_read(&self, origin: &str, request_id: u64) -> Result<(), String>;
    /// The answer to `request_id` once it is there, handed out once.
    fn poll_read(&self, request_id: u64) -> Option<Result<ClipboardPayload, String>>;
}

#[derive(Default)]
struct MemoryState {
    current: ClipboardPayload,
    writes: usize,
    answers: HashMap<u64, Result<ClipboardPayload, String>>,
}

/// A clipboard in memory that answers every read at once.
#[derive(Default)]
pub struct MemoryClipboardHost {
    state: Mutex<MemoryState>,
}

impl MemoryClipboardHost {
    pub fn new(initial: ClipboardPayload) -> Self {
        Self { state: Mutex::new(MemoryState { current: initial, ..MemoryState::default() }) }
    }

    /// What the clipboard holds now.
    pub fn current(&self) -> ClipboardPayload {
        self.lock().current.clone()
    }

    /// Puts `payload` on the clipboard as another application would.
    pub fn set(&self, payload: ClipboardPayload) {
        self.lock().current = payload;
    }

    /// How many writes the pages made.
    pub fn write_count(&self) -> usize {
        self.lock().writes
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl ClipboardHost for MemoryClipboardHost {
    fn write(&self, _origin: &str, payload: ClipboardPayload) -> Result<(), String> {
        let payload = payload.checked()?;
        let mut state = self.lock();
        state.current = payload;
        state.writes += 1;
        Ok(())
    }

    fn request_read(&self, _origin: &str, request_id: u64) -> Result<(), String> {
        let mut state = self.lock();
        let answer = state.current.clone().checked();
        state.answers.insert(request_id, answer);
        Ok(())
    }

    fn poll_read(&self, request_id: u64) -> Option<Result<ClipboardPayload, String>> {
        self.lock().answers.remove(&request_id)
    }
}
