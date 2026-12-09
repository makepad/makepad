//! The Network panel's log: one entry per request the session's fetch workers ran, with its
//! headers, wire timing and a bounded preview of the answer.
//!
//! Cost: a worker fills a [`FetchTelemetry`] beside each answer (header copies and at most
//! 64 KiB of preview, off the page's thread); the session keeps the newest 512 entries of
//! the shown navigation, or of all of them while the log is preserved. Until the Network
//! panel first reads the log, the previews it keeps hold at most 512 KiB together; a later
//! preview past that is left out (and marked cut), so a tab nobody inspects stays small.
#![forbid(unsafe_code)]

use crate::fetch_worker::{DecodedPayload, FetchCompleted, NavId, ResourceKind};
use crate::PageSession;
use makepad_web_net::{HttpProtocol, NetTiming, Url};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

/// Entries the log keeps; the oldest go first.
pub(crate) const MAX_DEVTOOLS_NET: usize = 512;
/// Bytes of a text answer its preview keeps.
pub(crate) const MAX_PREVIEW_BYTES: usize = 64 * 1024;
/// Bytes all kept previews hold together until the log was first read.
pub(crate) const MAX_UNINSPECTED_PREVIEW_BYTES: usize = 512 * 1024;
/// Bytes of one script the Sources panel keeps whole.
const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevToolsNetState { #[default] Pending, Finished, Failed }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevToolsResourceCategory { Doc, Css, Js, FetchXhr, Img, Font, Media, Other }

#[derive(Clone, Debug, PartialEq)]
pub struct DevToolsNetEntry {
    pub id: u64,
    pub nav_id: u64,
    pub state: DevToolsNetState,
    pub method: String,
    pub url: String,
    pub resource_kind: String,
    pub category: DevToolsResourceCategory,
    pub status: Option<u16>,
    pub mime: String,
    pub protocol: makepad_web_net::HttpProtocol,
    pub transfer_bytes: usize,
    pub decoded_bytes: usize,
    /// Offset from navigation epoch in milliseconds (for waterfall bar left edge).
    pub start_offset_ms: f64,
    pub duration_ms: f64,
    pub timing: makepad_web_net::NetTiming,
    pub redirect_count: u8,
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
    /// Bounded UTF-8 preview (<= 64 KiB) or concise binary summary (`[Image 800×600 RGBA]`).
    pub response_preview: Option<String>,
    pub preview_truncated: bool,
    pub error: Option<String>,
}

/// What a fetch worker saw of one request, sent along with its answer.
pub struct FetchTelemetry {
    pub(crate) method: String,
    pub(crate) started: Instant,
    pub(crate) finished: Instant,
    pub(crate) status: Option<u16>,
    pub(crate) mime: String,
    pub(crate) timing: NetTiming,
    pub(crate) redirect_count: u8,
    pub(crate) request_headers: Vec<(String, String)>,
    pub(crate) response_headers: Vec<(String, String)>,
    pub(crate) decoded_bytes: usize,
    pub(crate) preview: Option<String>,
    pub(crate) preview_truncated: bool,
    /// The whole text of a script, when the Sources panel asked for scripts to be kept.
    pub(crate) source: Option<Arc<str>>,
}

fn is_text(mime: &str) -> bool {
    let mime = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    mime.starts_with("text/") || mime.ends_with("+xml") || mime.ends_with("+json")
        || ["json", "javascript", "ecmascript", "xml", "x-www-form-urlencoded"].iter().any(|kind| mime.ends_with(kind))
}

/// The longest prefix of `bytes` within `limit` that ends between UTF-8 sequences.
fn text_prefix(bytes: &[u8], limit: usize) -> &[u8] {
    let mut cut = bytes.len().min(limit);
    while cut > 0 && cut < bytes.len() && bytes[cut] & 0xC0 == 0x80 { cut -= 1; }
    &bytes[..cut]
}

impl FetchTelemetry {
    pub(crate) fn begin(method: &str) -> Self {
        let now = Instant::now();
        Self {
            method: method.to_string(), started: now, finished: now, status: None, mime: String::new(),
            timing: NetTiming::default(), redirect_count: 0, request_headers: Vec::new(), response_headers: Vec::new(),
            decoded_bytes: 0, preview: None, preview_truncated: false, source: None,
        }
    }

    /// The answer's status, headers and body: a text body gives a preview of its first
    /// 64 KiB, anything else a one-line summary. `local` says no wire was involved (a file,
    /// a `data:` URL, a service worker's answer); `keep_source` keeps a script's whole text.
    pub(crate) fn answer(&mut self, status: u16, headers: &[(String, String)], content_type: Option<&str>, body: &[u8], local: bool, keep_source: bool) {
        self.status = Some(status);
        self.mime = content_type.map(|t| t.split(';').next().unwrap_or("").trim().to_ascii_lowercase()).unwrap_or_default();
        if self.response_headers.is_empty() { self.response_headers = headers.to_vec(); }
        self.decoded_bytes = body.len();
        if local { self.timing.protocol = HttpProtocol::Local; }
        if self.timing.transfer_bytes == 0 { self.timing.transfer_bytes = body.len(); }
        if body.is_empty() { return; }
        if is_text(&self.mime) || (self.mime.is_empty() && std::str::from_utf8(text_prefix(body, 1024)).is_ok()) {
            let head = text_prefix(body, MAX_PREVIEW_BYTES);
            self.preview_truncated = head.len() < body.len();
            self.preview = Some(crate::charset::decode_text(head, content_type));
            if keep_source {
                let whole = text_prefix(body, MAX_SOURCE_BYTES);
                let mut text = crate::charset::decode_text(whole, content_type);
                if whole.len() < body.len() { text.push_str("\n/* … the rest is not kept */\n"); }
                self.source = Some(text.into());
            }
        } else {
            self.preview = Some(format!("[Binary {} bytes{}{}]", body.len(), if self.mime.is_empty() { "" } else { " " }, self.mime));
        }
    }

    /// What the worker made of the body, for the kinds it decodes itself.
    pub(crate) fn decoded(&mut self, payload: &DecodedPayload) {
        self.preview = Some(match payload {
            DecodedPayload::ImageRgba { width, height, .. } => format!("[Image {width}×{height} RGBA]"),
            DecodedPayload::Svg { width, height, .. } => format!("[SVG {width}×{height}]"),
            DecodedPayload::Font { sfnt_bytes } => format!("[Font {} bytes]", sfnt_bytes.len()),
            DecodedPayload::Bytes { .. } => return,
        });
        self.preview_truncated = false;
    }
}

fn kind_names(kind: ResourceKind) -> (&'static str, DevToolsResourceCategory) {
    use DevToolsResourceCategory::*;
    match kind {
        ResourceKind::Document => ("document", Doc),
        ResourceKind::FrameDoc { .. } => ("iframe", Doc),
        ResourceKind::Stylesheet { .. } | ResourceKind::FrameStylesheet { .. } => ("stylesheet", Css),
        ResourceKind::Script { .. } | ResourceKind::FrameScript { .. } => ("script", Js),
        ResourceKind::Module { .. } => ("module", Js),
        ResourceKind::JsFetch { .. } => ("fetch", FetchXhr),
        ResourceKind::Xhr { .. } => ("xhr", FetchXhr),
        ResourceKind::Image { .. } => ("image", Img),
        ResourceKind::Font { .. } => ("font", Font),
        ResourceKind::Media { .. } => ("media", Media),
    }
}

/// The session's request log, oldest entry first.
#[derive(Default)]
pub(crate) struct DevToolsNetLog {
    entries: Vec<DevToolsNetEntry>,
    /// When each still pending entry was asked for.
    asked: HashMap<u64, Instant>,
    /// Whole script texts by entry id, kept once the Sources panel was opened.
    sources: HashMap<u64, Arc<str>>,
    revision: u64,
    preserve: bool,
    /// The navigation the offsets count from, and when it began.
    epoch: Option<(u64, Instant)>,
    /// Bytes of the previews the entries hold now.
    preview_bytes: usize,
    /// The Network panel has read the log: from then on every preview is kept.
    inspected: std::cell::Cell<bool>,
}

impl DevToolsNetLog {
    /// Requests of navigation `nav` follow: one that began at `began`. Unless the log is
    /// preserved the entries of earlier navigations go; requests they left unanswered failed.
    fn enter(&mut self, nav: u64, began: Instant) {
        if self.epoch.is_some_and(|(shown, _)| shown == nav) { return; }
        self.epoch = Some((nav, began));
        self.asked.clear();
        self.sources.clear();
        if self.preserve {
            for entry in self.entries.iter_mut().filter(|e| e.state == DevToolsNetState::Pending) {
                (entry.state, entry.error) = (DevToolsNetState::Failed, Some("cancelled by navigation".into()));
            }
        } else {
            self.entries.clear();
            self.preview_bytes = 0;
        }
        self.revision += 1;
    }

    /// Keeps `preview` on `entry` unless the log was never read and the kept previews would
    /// pass [`MAX_UNINSPECTED_PREVIEW_BYTES`]; then it is dropped and the entry says it was cut.
    fn keep_preview(&mut self, index: usize, preview: Option<String>, truncated: bool) {
        let entry = &mut self.entries[index];
        let old = entry.response_preview.take().map_or(0, |p| p.len());
        self.preview_bytes = self.preview_bytes.saturating_sub(old);
        let len = preview.as_ref().map_or(0, String::len);
        if !self.inspected.get() && self.preview_bytes + len > MAX_UNINSPECTED_PREVIEW_BYTES {
            (entry.response_preview, entry.preview_truncated) = (None, true);
            return;
        }
        self.preview_bytes += len;
        (entry.response_preview, entry.preview_truncated) = (preview, truncated);
    }

    fn offset_ms(&self, at: Instant) -> f64 {
        self.epoch.map_or(0.0, |(_, began)| at.saturating_duration_since(began).as_secs_f64() * 1000.0)
    }

    fn slot(&mut self, id: u64, nav: u64, kind: ResourceKind, url: &Url, at: Instant) -> &mut DevToolsNetEntry {
        let index = match self.entries.iter().rposition(|e| e.id == id) {
            Some(index) => index,
            None => {
                if self.entries.len() >= MAX_DEVTOOLS_NET {
                    let gone = self.entries.remove(0);
                    self.asked.remove(&gone.id);
                    self.sources.remove(&gone.id);
                    self.preview_bytes = self.preview_bytes.saturating_sub(gone.response_preview.map_or(0, |p| p.len()));
                }
                let (resource_kind, category) = kind_names(kind);
                self.entries.push(DevToolsNetEntry {
                    id, nav_id: nav, state: DevToolsNetState::Pending, method: "GET".into(), url: url.to_string(),
                    resource_kind: resource_kind.into(), category, status: None, mime: String::new(),
                    protocol: HttpProtocol::Unknown, transfer_bytes: 0, decoded_bytes: 0,
                    start_offset_ms: self.offset_ms(at), duration_ms: 0.0, timing: NetTiming::default(), redirect_count: 0,
                    request_headers: Vec::new(), response_headers: Vec::new(), response_preview: None,
                    preview_truncated: false, error: None,
                });
                self.entries.len() - 1
            }
        };
        self.revision += 1;
        &mut self.entries[index]
    }

    /// The request `id` never reached a worker.
    pub(crate) fn failed(&mut self, id: u64, error: &str) {
        self.asked.remove(&id);
        if let Some(entry) = self.entries.iter_mut().rev().find(|e| e.id == id) {
            (entry.state, entry.error) = (DevToolsNetState::Failed, Some(error.to_string()));
            self.revision += 1;
        }
    }

    /// The whole text of the script `entry` fetched when it was kept, or its preview.
    pub(crate) fn script_text<'a>(&'a self, entry: &'a DevToolsNetEntry) -> Option<Cow<'a, str>> {
        self.sources.get(&entry.id).map(|text| &**text).or(entry.response_preview.as_deref()).map(Cow::Borrowed)
    }
}

impl PageSession {
    /// A subresource of the shown document was asked for: it shows as pending.
    pub(crate) fn devtools_net_asked(&mut self, id: u64, kind: ResourceKind, url: &Url) {
        let (nav, now) = (self.nav_id.0, Instant::now());
        let log = &mut self.devtools.net;
        log.enter(nav, self.load_started.min(now));
        log.slot(id, nav, kind, url, now);
        log.asked.insert(id, now);
    }

    /// A document was installed: the log now follows its navigation, also when the markup
    /// came from the host and nothing was fetched.
    pub(crate) fn devtools_net_navigated(&mut self) {
        self.devtools.net.enter(self.nav_id.0, self.load_started);
    }

    /// An answer came from a worker; one of a navigation that was left is not logged. What
    /// the worker noted moves into the log: nothing is copied on the page's thread.
    pub(crate) fn devtools_net_answered(&mut self, done: &mut FetchCompleted) {
        let Some(seen) = done.telemetry.take() else { return };
        let seen = *seen;
        let NavId(nav) = done.nav_id;
        if done.nav_id != self.nav_id { return; }
        if self.host.sub.devtools.active() {
            let wait = &mut self.host.sub.devtools.frame_accum.phases.net_wait_us;
            let took = seen.finished.saturating_duration_since(seen.started).as_micros();
            *wait = wait.saturating_add(u32::try_from(took).unwrap_or(u32::MAX));
        }
        let log = &mut self.devtools.net;
        // The document's own request began the navigation it answers.
        log.enter(nav, if done.kind == ResourceKind::Document { seen.started } else { self.load_started.min(seen.started) });
        let asked = log.asked.remove(&done.fetch_id.0).unwrap_or(seen.started);
        if let Some(source) = seen.source { log.sources.insert(done.fetch_id.0, source); }
        let entry = log.slot(done.fetch_id.0, nav, done.kind, &done.requested_url, asked);
        let id = entry.id;
        (entry.method, entry.mime) = (seen.method, seen.mime);
        (entry.status, entry.protocol, entry.timing, entry.redirect_count) = (seen.status, seen.timing.protocol, seen.timing, seen.redirect_count);
        (entry.transfer_bytes, entry.decoded_bytes) = (seen.timing.transfer_bytes, seen.decoded_bytes);
        entry.duration_ms = seen.finished.saturating_duration_since(asked).as_secs_f64() * 1000.0;
        (entry.request_headers, entry.response_headers) = (seen.request_headers, seen.response_headers);
        match &done.result {
            Ok(_) => entry.state = DevToolsNetState::Finished,
            Err(error) => (entry.state, entry.error) = (DevToolsNetState::Failed, Some(error.clone())),
        }
        // `slot` just found or made the entry, so it is the last one with this id.
        if let Some(index) = log.entries.iter().rposition(|e| e.id == id) {
            log.keep_preview(index, seen.preview, seen.preview_truncated);
        }
    }

    /// Changes whenever an entry was added, answered or removed.
    pub fn devtools_network_revision(&self) -> u64 {
        self.devtools.net.revision
    }

    /// The log, oldest request first: at most 512 entries. The first read marks the log as
    /// inspected, so the answers that follow keep their whole previews.
    pub fn devtools_network_entries(&self) -> &[DevToolsNetEntry] {
        self.devtools.net.inspected.set(true);
        &self.devtools.net.entries
    }

    pub fn devtools_network_entry(&self, id: u64) -> Option<&DevToolsNetEntry> {
        self.devtools_network_entries().iter().find(|entry| entry.id == id)
    }

    /// The log as the Sources panel reads it: no mark as inspected.
    pub(crate) fn devtools_network_log(&self) -> &[DevToolsNetEntry] {
        &self.devtools.net.entries
    }

    /// Whether the entries of earlier navigations stay when another one begins.
    pub fn devtools_set_preserve_network_log(&mut self, preserve: bool) {
        self.devtools.net.preserve = preserve;
    }

    pub fn devtools_clear_network_log(&mut self) {
        let log = &mut self.devtools.net;
        log.entries.clear();
        log.asked.clear();
        log.sources.clear();
        log.preview_bytes = 0;
        log.revision += 1;
    }
}
