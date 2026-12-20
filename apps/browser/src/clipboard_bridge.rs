//! The system clipboard for the pages: `ClipboardHost` over Makepad's clipboard.
//!
//! A page writes and asks to read from its session's calls; the UI thread carries them out in
//! `flush` (`Cx::copy_to_clipboard_flavours`, `Cx::read_clipboard`) and brings a read's answer
//! back from `Event::Clipboard` in `deliver`. The session polls the answer on its next turn.
//! A read needs the origin's grant (`clipboard-read`); none is given without the user.
use makepad_web_renderer::wt::{ClipboardHost, ClipboardPayload};
use makepad_web_runtime::PageSession;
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
    /// The caller of each outstanding request, through delivery to the renderer.
    callers: HashMap<u64, String>,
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
        if granted {
            s.granted.insert(origin.to_string());
        } else {
            s.granted.remove(origin);
            let canceled: HashSet<_> = s.callers.iter().filter_map(|(&id, caller)| (caller == origin).then_some(id)).collect();
            s.wanted.retain(|id| !canceled.contains(id));
            s.in_flight.retain(|_, id| !canceled.contains(id));
            for id in canceled { s.answered.insert(id, Err("Clipboard permission revoked".into())); }
        }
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
            if s.answered.contains_key(&id) { continue; }
            if request == 0 {
                s.answered.insert(id, Err("The clipboard cannot be read".into()));
            } else {
                s.in_flight.insert(request, id);
            }
        }
    }

    /// Takes the answer to one of our reads; whether it was ours.
    pub fn deliver(&self, event: &ClipboardEvent) -> bool {
        let Some(id) = self.lock().in_flight.remove(&event.request) else { return false };
        // Account before copying, and never hold the bridge mutex while copying a large image.
        let c = &event.content;
        let png = match &c.image {
            Some(ClipboardImage::Png(bytes)) => Some(bytes.as_slice()),
            _ => None,
        };
        let bytes = c.text.as_ref().map_or(0, String::len).saturating_add(c.html.as_ref().map_or(0, String::len))
            .saturating_add(png.map_or(0, <[u8]>::len));
        let result = if bytes > PageSession::MAX_CLIPBOARD_BYTES {
            Err("Clipboard payload exceeds 256 MiB".into())
        } else {
            Ok(ClipboardPayload { text: c.text.clone(), html: c.html.clone(), png: png.map(<[u8]>::to_vec) })
        };
        let mut s = self.lock();
        if s.callers.contains_key(&id) { s.answered.entry(id).or_insert(result); }
        true
    }
}

impl ClipboardHost for BrowserClipboardBridge {
    fn write(&self, _origin: &str, payload: ClipboardPayload) -> Result<(), String> {
        if payload.byte_len() > PageSession::MAX_CLIPBOARD_BYTES {
            return Err("Clipboard payload exceeds 256 MiB".into());
        }
        // ClipboardWrite currently accepts text and markup. Never silently replace an
        // image-only clipboard with empty text or report a discarded flavour as written.
        if payload.png.is_some() { return Err("The system clipboard cannot write PNG images".into()); }
        self.lock().writes.push(payload);
        SignalToUI::set_ui_signal();
        Ok(())
    }

    fn request_read(&self, origin: &str, request_id: u64) -> Result<(), String> {
        let mut s = self.lock();
        if !s.granted.contains(origin) {
            return Err(format!("{origin} may not read the clipboard"));
        }
        if s.callers.contains_key(&request_id) { return Err("Duplicate clipboard request".into()); }
        s.callers.insert(request_id, origin.to_owned());
        s.wanted.push(request_id);
        SignalToUI::set_ui_signal();
        Ok(())
    }

    fn poll_read(&self, request_id: u64) -> Option<Result<ClipboardPayload, String>> {
        let mut s = self.lock();
        let result = s.answered.remove(&request_id)?;
        s.callers.remove(&request_id);
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_platform::clipboard_read::ClipboardContent;
    use std::sync::Arc;

    #[test]
    fn rich_answers_follow_request_ids_and_revoked_grants_stay_revoked() {
        let bridge = BrowserClipboardBridge::default();
        for (origin, id) in [("https://a.test", 9), ("https://b.test", 10)] {
            bridge.set_granted(origin, true);
            bridge.request_read(origin, id).unwrap();
            bridge.lock().in_flight.insert(id + 100, id);
        }
        let reply = |request| ClipboardEvent {
            request,
            content: Arc::new(ClipboardContent {
                supported: true, html: Some("<em>漢字</em>".into()),
                image: Some(ClipboardImage::Png(Arc::new(vec![137, 80, 78, 71, 0, 255]))),
                ..Default::default()
            }),
        };
        assert!(bridge.deliver(&reply(110)));
        assert!(bridge.poll_read(9).is_none());
        assert_eq!(bridge.poll_read(10).unwrap().unwrap(), ClipboardPayload {
            text: None, html: Some("<em>漢字</em>".into()), png: Some(vec![137, 80, 78, 71, 0, 255]),
        });
        assert!(!bridge.deliver(&reply(110)));
        bridge.set_granted("https://a.test", false);
        bridge.set_granted("https://a.test", true);
        assert!(!bridge.deliver(&reply(109)));
        assert!(bridge.poll_read(9).unwrap().is_err());
    }
}
