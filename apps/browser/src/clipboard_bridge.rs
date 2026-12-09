//! The system clipboard for the pages: `ClipboardHost` over Makepad's clipboard.
//!
//! A page writes and asks to read from its session's calls; the UI thread carries them out in
//! `flush` (`Cx::copy_to_clipboard_flavours`, `Cx::read_clipboard`) and brings a read's answer
//! back from `Event::Clipboard` in `deliver`. The session polls the answer on its next turn.
//! A read needs the origin's grant (`clipboard-read`); none is given without the user.
use makepad_web_renderer::wt::{ClipboardHost, ClipboardPayload};
use makepad_widgets::makepad_platform::clipboard_read::{ClipboardEvent, ClipboardImage, ClipboardWrite};
use makepad_widgets::*;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

#[derive(Default)]
struct BridgeState {
    /// Writes waiting for the UI thread, oldest first.
    writes: Vec<ClipboardPayload>,
    /// Reads asked for and not sent yet: the page's request ids.
    wanted: Vec<u64>,
    /// Platform read request to the page's request id.
    in_flight: HashMap<u64, u64>,
    answered: HashMap<u64, Result<ClipboardPayload, String>>,
    /// The origins the user let read the clipboard.
    granted: HashSet<String>,
}

#[derive(Default)]
pub struct BrowserClipboardBridge {
    state: Mutex<BridgeState>,
}

impl BrowserClipboardBridge {
    fn lock(&self) -> MutexGuard<'_, BridgeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets `origin` read the clipboard (the site permissions card), or not.
    pub fn set_granted(&self, origin: &str, granted: bool) {
        let mut s = self.lock();
        if granted { s.granted.insert(origin.to_string()); } else { s.granted.remove(origin); }
    }

    pub fn is_granted(&self, origin: &str) -> bool { self.lock().granted.contains(origin) }

    /// Carries out the pages' writes and read requests; on the UI thread.
    pub fn flush(&self, cx: &mut Cx) {
        let (writes, wanted) = {
            let mut s = self.lock();
            if s.writes.is_empty() && s.wanted.is_empty() {
                return;
            }
            (std::mem::take(&mut s.writes), std::mem::take(&mut s.wanted))
        };
        for w in writes {
            cx.copy_to_clipboard_flavours(ClipboardWrite { text: w.text.unwrap_or_default(), html: w.html, markdown: None });
        }
        for id in wanted {
            let request = cx.read_clipboard();
            let mut s = self.lock();
            if request == 0 {
                s.answered.insert(id, Err("The clipboard cannot be read".into()));
            } else {
                s.in_flight.insert(request, id);
            }
        }
    }

    /// Takes the answer to one of our reads; whether it was ours.
    pub fn deliver(&self, event: &ClipboardEvent) -> bool {
        let mut s = self.lock();
        let Some(id) = s.in_flight.remove(&event.request) else { return false };
        let c = &event.content;
        let png = match &c.image {
            Some(ClipboardImage::Png(bytes)) => Some(bytes.as_ref().clone()),
            _ => None,
        };
        let payload = ClipboardPayload { text: c.text.clone(), html: c.html.clone(), png };
        s.answered.insert(id, payload.checked());
        true
    }
}

impl ClipboardHost for BrowserClipboardBridge {
    fn write(&self, _origin: &str, payload: ClipboardPayload) -> Result<(), String> {
        let payload = payload.checked()?;
        self.lock().writes.push(payload);
        SignalToUI::set_ui_signal();
        Ok(())
    }

    fn request_read(&self, origin: &str, request_id: u64) -> Result<(), String> {
        let mut s = self.lock();
        if !s.granted.contains(origin) {
            return Err(format!("{origin} may not read the clipboard"));
        }
        s.wanted.push(request_id);
        SignalToUI::set_ui_signal();
        Ok(())
    }

    fn poll_read(&self, request_id: u64) -> Option<Result<ClipboardPayload, String>> {
        self.lock().answered.remove(&request_id)
    }
}
