//! The Network panel's log: one entry per request the session's fetch workers ran, with its
//! headers, wire timing and a bounded preview of the answer.
//!
//! Cost: a worker fills a [`FetchTelemetry`] beside each answer (header copies and at most
//! 64 KiB of preview, off the page's thread); the session keeps the newest requests of
//! the shown navigation, or of all of them while the log is preserved. Previews follow a
//! [`PreviewPolicy`]: a browser tells each page whether its Network panel is open, and while
//! it is closed no worker makes a preview and the log holds none (0 B), only headers, status
//! and timing. A page never told keeps previews of at most 512 KiB together until the log is
//! first read; a later preview past that is left out (and marked cut). A worker reads the
//! setting once the body is in ([`NetCapture`]); a preview made before the panel last opened
//! or closed is not kept.
//!
//! Scripts keep their text for the Sources panel apart from the previews: whole once that
//! panel was opened, else their first 64 KiB, at most 512 KiB of those together per page.
#![forbid(unsafe_code)]

use crate::fetch_worker::{DecodedPayload, FetchCompleted, NavId, ResourceKind};
use crate::PageSession;
use makepad_web_net::{HttpProtocol, NetTiming, Url};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Entries the log keeps; the oldest go first.
pub(crate) const MAX_DEVTOOLS_NET: usize = 2048;
/// Bytes of a text answer its preview keeps.
pub(crate) const MAX_PREVIEW_BYTES: usize = 64 * 1024;
/// Bytes all kept previews hold together until the log was first read.
pub(crate) const MAX_UNINSPECTED_PREVIEW_BYTES: usize = 512 * 1024;
/// Bytes of one script the Sources panel keeps whole.
const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;
/// Bytes the first parts of scripts kept for the Sources panel hold together; the oldest go first.
const MAX_SCRIPT_FALLBACK_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevToolsNetState { #[default] Pending, Finished, Failed }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevToolsResourceCategory { Doc, Css, Js, FetchXhr, Img, Font, Media, #[default] Other }

#[derive(Clone, Debug, Default, PartialEq)]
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

impl DevToolsNetEntry {
    /// The low word of the Network snapshot revision counts evictions at
    /// that exact snapshot, saturating at u32::MAX. No synthetic rows.
    pub fn evicted_in_revision(revision: u64) -> u32 {
        revision as u32
    }
}

/// What a fetch worker saw of one request, sent along with its answer.
#[derive(Clone)]
pub struct FetchTelemetry {
    pub(crate) method: String,
    pub(crate) started: Instant,
    pub(crate) finished: Instant,
    pub(crate) status: Option<u16>,
    pub(crate) mime: String,
    pub(crate) timing: NetTiming,
    pub(crate) redirect_count: u8,
    /// Destinations after the first request. Decoding images and fonts
    /// removes the response head before the document checks its own CSP.
    pub(crate) redirects: Option<Arc<[Url]>>,
    /// Fetch's timing allow failed flag: a hop of the redirect chain withheld its timing.
    pub(crate) timing_allow_failed: bool,
    pub(crate) request_headers: Vec<(String, String)>,
    pub(crate) response_headers: Vec<(String, String)>,
    pub(crate) decoded_bytes: usize,
    pub(crate) preview: Option<String>,
    pub(crate) preview_truncated: bool,
    /// The whole text of a script, when the Sources panel asked for scripts to be kept.
    pub(crate) source: Option<Arc<str>>,
    /// The first 64 KiB of a script's text otherwise, for the Sources panel with or without a preview.
    pub(crate) script_fallback: Option<Arc<str>>,
    /// The answer is a script's: its text is kept for the Sources panel.
    script: bool,
    /// Whether the Network panel may show a preview (without one none is made), and the number
    /// of that setting, both read once the body was in.
    keep_preview: bool,
    preview_gen: u64,
}

/// What fetch workers keep of answers for DevTools, shared with the page's thread. A worker
/// reads it once an answer's body is in, so a request out while a panel opened or closed
/// follows the panel's newest word.
pub(crate) struct NetCapture {
    /// The Sources panel was opened: whole script texts are kept.
    sources: AtomicBool,
    /// The Network panel may show previews.
    previews: AtomicBool,
    /// Switches of `previews` so far: a preview made under an earlier setting is not kept.
    preview_gen: AtomicU64,
}

impl NetCapture {
    /// Previews on, as for a page no browser told about its Network panel.
    pub(crate) fn new() -> Self {
        Self { sources: AtomicBool::new(false), previews: AtomicBool::new(true), preview_gen: AtomicU64::new(1) }
    }

    pub(crate) fn keep_sources(&self) {
        self.sources.store(true, Ordering::Relaxed);
    }

    /// Whether workers make previews from now on.
    pub(crate) fn set_previews(&self, keep: bool) {
        if self.previews.swap(keep, Ordering::AcqRel) != keep { self.preview_gen.fetch_add(1, Ordering::AcqRel); }
    }

    /// The number of the previews setting in force.
    pub(crate) fn preview_gen(&self) -> u64 {
        self.preview_gen.load(Ordering::Acquire)
    }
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
    /// A request of `kind` about to go out.
    pub(crate) fn begin(method: &str, kind: ResourceKind) -> Self {
        let now = Instant::now();
        let script = matches!(kind, ResourceKind::Script { .. } | ResourceKind::Module { .. } | ResourceKind::FrameScript { .. });
        Self {
            method: method.to_string(), started: now, finished: now, status: None, mime: String::new(),
            timing: NetTiming::default(), redirect_count: 0, redirects: None, timing_allow_failed: false, request_headers: Vec::new(), response_headers: Vec::new(),
            decoded_bytes: 0, preview: None, preview_truncated: false, source: None, script_fallback: None, script,
            keep_preview: false, preview_gen: 0,
        }
    }

    /// The answer's status, headers and body: when `capture` keeps previews now, a text body
    /// gives a preview of its first 64 KiB, anything else a one-line summary; a script's text
    /// is kept whole once the Sources panel asked, else its first 64 KiB. `local` says no
    /// wire was involved (a file, a `data:` URL, a service worker's answer).
    pub(crate) fn answer(&mut self, status: u16, headers: &[(String, String)], content_type: Option<&str>, body: &[u8], local: bool, capture: &NetCapture) {
        self.status = Some(status);
        self.mime = content_type.map(|t| t.split(';').next().unwrap_or("").trim().to_ascii_lowercase()).unwrap_or_default();
        if self.response_headers.is_empty() { self.response_headers = headers.to_vec(); }
        self.decoded_bytes = body.len();
        if local { self.timing.protocol = HttpProtocol::Local; }
        if self.timing.transfer_bytes == 0 { self.timing.transfer_bytes = body.len(); }
        // The number before the setting: a switch between the two reads leaves an older number,
        // so the preview is dropped rather than kept under the wrong setting.
        self.preview_gen = capture.preview_gen();
        self.keep_preview = capture.previews.load(Ordering::Acquire);
        if body.is_empty() { return; }
        if is_text(&self.mime) || (self.mime.is_empty() && std::str::from_utf8(text_prefix(body, 1024)).is_ok()) {
            if self.keep_preview {
                let head = text_prefix(body, MAX_PREVIEW_BYTES);
                self.preview_truncated = head.len() < body.len();
                self.preview = Some(crate::charset::decode_text(head, content_type));
            }
            if self.script {
                let (limit, slot) = if capture.sources.load(Ordering::Relaxed) { (MAX_SOURCE_BYTES, &mut self.source) }
                    else { (MAX_PREVIEW_BYTES, &mut self.script_fallback) };
                let kept = text_prefix(body, limit);
                let mut text = crate::charset::decode_text(kept, content_type);
                if kept.len() < body.len() { text.push_str("\n/* … the rest is not kept */\n"); }
                *slot = Some(text.into());
            }
        } else if self.keep_preview {
            self.preview = Some(format!("[Binary {} bytes{}{}]", body.len(), if self.mime.is_empty() { "" } else { " " }, self.mime));
        }
    }

    /// What the worker made of the body, for the kinds it decodes itself.
    pub(crate) fn decoded(&mut self, payload: &DecodedPayload) {
        if !self.keep_preview { return; }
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
        ResourceKind::FrameLink { .. } => ("link", Other),
        ResourceKind::Media { .. } => ("media", Media),
    }
}

/// Which previews of answers the log keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PreviewPolicy {
    /// No browser said whether a Network panel shows the page: previews are kept up to
    /// [`MAX_UNINSPECTED_PREVIEW_BYTES`] together until the log is first read, then all.
    #[default]
    Auto,
    /// The Network panel is closed: none is made or kept.
    Closed,
    /// The Network panel is open (or read the log under `Auto`): every preview is kept.
    Open,
}

/// The session's request log, oldest entry first.
#[derive(Default)]
pub(crate) struct DevToolsNetLog {
    entries: Vec<DevToolsNetEntry>,
    // Keep a contiguous slice for snapshot readers. Release each payload immediately,
    // sliding the live part down only after a full window of evictions.
    head: usize,
    positions: HashMap<u64, usize>,
    evicted: u64,
    /// When each still pending entry was asked for.
    asked: HashMap<u64, Instant>,
    /// Whole script texts by entry id, kept once the Sources panel was opened.
    sources: HashMap<u64, Arc<str>>,
    /// The first 64 KiB of the other scripts' texts by entry id, and their bytes together.
    script_fallbacks: BTreeMap<u64, Arc<str>>,
    fallback_bytes: usize,
    revision: u64,
    preserve: bool,
    /// The navigation the offsets count from, and when it began.
    epoch: Option<(u64, Instant)>,
    /// Bytes of the previews the entries hold now.
    preview_bytes: usize,
    /// Which previews are kept; reading the log under `Auto` makes it `Open`.
    policy: std::cell::Cell<PreviewPolicy>,
}

impl DevToolsNetLog {
    // NetworkSnapshot's opaque u64 carries both the changing serial and
    // the loss count. A clear advances the serial and resets only the count.
    fn snapshot_revision(&self) -> u64 {
        (self.revision << 32) | self.evicted.min(u64::from(u32::MAX))
    }

    fn clear_entries(&mut self) {
        self.entries.clear();
        self.positions.clear();
        self.head = 0;
        self.evicted = 0;
        self.preview_bytes = 0;
    }

    fn evict(&mut self) {
        let gone = std::mem::take(&mut self.entries[self.head]);
        self.head += 1;
        self.evicted += 1;
        self.positions.remove(&gone.id);
        self.asked.remove(&gone.id);
        self.forget_script(gone.id);
        self.preview_bytes -= gone.response_preview.map_or(0, |p| p.len());
        if self.head == MAX_DEVTOOLS_NET {
            self.entries.drain(..self.head);
            for pos in self.positions.values_mut() { *pos -= self.head; }
            self.head = 0;
        }
    }

    /// Requests of navigation `nav` follow: one that began at `began`. Unless the log is
    /// preserved the entries of earlier navigations go; requests they left unanswered failed.
    fn enter(&mut self, nav: u64, began: Instant) {
        if self.epoch.is_some_and(|(shown, _)| shown == nav) { return; }
        self.epoch = Some((nav, began));
        self.clear_scripts();
        if self.preserve {
            self.cancel_pending();
        } else {
            self.asked.clear();
            self.clear_entries();
        }
        self.revision += 1;
    }

    /// Stop can end a navigation without replacing its network log.
    pub(crate) fn cancel_pending(&mut self) {
        if self.asked.is_empty() { return; }
        for (id, _) in self.asked.drain() {
            if let Some(&index) = self.positions.get(&id) {
                let entry = &mut self.entries[index];
                (entry.state, entry.error) = (DevToolsNetState::Failed, Some("cancelled by navigation".into()));
            }
        }
        self.revision += 1;
    }

    /// Keeps `preview` on `entry` unless the Network panel is closed (then there is none), or
    /// the log was never read and the kept previews would pass [`MAX_UNINSPECTED_PREVIEW_BYTES`];
    /// then it is dropped and the entry says it was cut.
    fn keep_preview(&mut self, index: usize, preview: Option<String>, truncated: bool) {
        let entry = &mut self.entries[index];
        let old = entry.response_preview.take().map_or(0, |p| p.len());
        self.preview_bytes = self.preview_bytes.saturating_sub(old);
        let len = preview.as_ref().map_or(0, String::len);
        let policy = self.policy.get();
        if policy == PreviewPolicy::Closed {
            (entry.response_preview, entry.preview_truncated) = (None, false);
            return;
        }
        if policy == PreviewPolicy::Auto && self.preview_bytes + len > MAX_UNINSPECTED_PREVIEW_BYTES {
            (entry.response_preview, entry.preview_truncated) = (None, true);
            return;
        }
        self.preview_bytes += len;
        (entry.response_preview, entry.preview_truncated) = (preview, truncated);
    }

    fn clear_scripts(&mut self) {
        self.sources.clear();
        (self.script_fallbacks, self.fallback_bytes) = (BTreeMap::new(), 0);
    }

    fn forget_script(&mut self, id: u64) {
        self.sources.remove(&id);
        if let Some(gone) = self.script_fallbacks.remove(&id) { self.fallback_bytes -= gone.len(); }
    }

    /// Keeps the first part of a script's text, letting the oldest ones go past
    /// [`MAX_SCRIPT_FALLBACK_BYTES`].
    fn keep_script_fallback(&mut self, id: u64, text: Arc<str>) {
        self.fallback_bytes += text.len();
        if let Some(old) = self.script_fallbacks.insert(id, text) { self.fallback_bytes -= old.len(); }
        while self.fallback_bytes > MAX_SCRIPT_FALLBACK_BYTES {
            let Some((_, gone)) = self.script_fallbacks.pop_first() else { break };
            self.fallback_bytes -= gone.len();
        }
    }

    fn offset_ms(&self, at: Instant) -> f64 {
        self.epoch.map_or(0.0, |(_, began)| at.saturating_duration_since(began).as_secs_f64() * 1000.0)
    }

    fn slot(&mut self, id: u64, nav: u64, kind: ResourceKind, url: &Url, at: Instant) -> &mut DevToolsNetEntry {
        let index = match self.positions.get(&id).copied() {
            Some(index) => index,
            None => {
                if self.entries.len() - self.head == MAX_DEVTOOLS_NET { self.evict(); }
                self.positions.insert(id, self.entries.len());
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
        if let Some(&index) = self.positions.get(&id) {
            let entry = &mut self.entries[index];
            (entry.state, entry.error) = (DevToolsNetState::Failed, Some(error.to_string()));
            self.revision += 1;
        }
    }

    /// The text of the script `entry` fetched: whole when it was kept, else its first part, or
    /// else its preview.
    pub(crate) fn script_text<'a>(&'a self, entry: &'a DevToolsNetEntry) -> Option<Cow<'a, str>> {
        self.sources.get(&entry.id).or_else(|| self.script_fallbacks.get(&entry.id)).map(|text| &**text)
            .or(entry.response_preview.as_deref()).map(Cow::Borrowed)
    }
}

impl PageSession {
    /// Register the navigation before a streaming parser can start child
    /// requests. The document owns time zero, including any worker queueing.
    pub(crate) fn devtools_net_asked(&mut self, id: u64, kind: ResourceKind, url: &Url) -> &mut DevToolsNetEntry {
        let nav = self.nav_id.0;
        let at = if kind == ResourceKind::Document { self.load_started } else { Instant::now() };
        let log = &mut self.devtools.net;
        log.enter(nav, self.load_started);
        log.asked.insert(id, at);
        log.slot(id, nav, kind, url, at)
    }

    /// A document was installed: the log now follows its navigation, also when the markup
    /// came from the host and nothing was fetched.
    pub(crate) fn devtools_net_navigated(&mut self) {
        self.devtools.net.enter(self.nav_id.0, self.load_started);
    }

    /// An answer came from a worker; one of a navigation that was left is not logged. What
    /// the worker noted moves into the log: nothing is copied on the page's thread. A preview
    /// made before the Network panel last opened or closed is left out.
    pub(crate) fn devtools_net_answered(&mut self, done: &mut FetchCompleted) {
        let Some(seen) = done.telemetry.take() else { return };
        let seen = *seen;
        let NavId(nav) = done.nav_id;
        if done.nav_id != self.nav_id { return; }
        let current = seen.preview_gen == self.worker.network_preview_gen();
        if self.host.sub.devtools.active() {
            let wait = &mut self.host.sub.devtools.frame_accum.phases.net_wait_us;
            let took = seen.finished.saturating_duration_since(seen.started).as_micros();
            *wait = wait.saturating_add(u32::try_from(took).unwrap_or(u32::MAX));
        }
        let log = &mut self.devtools.net;
        log.enter(nav, self.load_started);
        // A scanner may already have finished when the element is registered.
        // Clearing the log during a navigation can remove its pending slot.
        let started = if done.kind == ResourceKind::Document { self.load_started } else { seen.started };
        let asked = log.asked.remove(&done.fetch_id.0).unwrap_or(started).min(started);
        let offset = log.offset_ms(asked);
        if let Some(source) = seen.source { log.sources.insert(done.fetch_id.0, source); }
        if let Some(text) = seen.script_fallback { log.keep_script_fallback(done.fetch_id.0, text); }
        let entry = log.slot(done.fetch_id.0, nav, done.kind, &done.requested_url, asked);
        let id = entry.id;
        (entry.method, entry.mime) = (seen.method, seen.mime);
        (entry.status, entry.protocol, entry.timing, entry.redirect_count) = (seen.status, seen.timing.protocol, seen.timing, seen.redirect_count);
        (entry.transfer_bytes, entry.decoded_bytes) = (seen.timing.transfer_bytes, seen.decoded_bytes);
        entry.start_offset_ms = offset;
        entry.duration_ms = seen.finished.saturating_duration_since(asked).as_secs_f64() * 1000.0;
        (entry.request_headers, entry.response_headers) = (seen.request_headers, seen.response_headers);
        match &done.result {
            Ok(_) => entry.state = DevToolsNetState::Finished,
            Err(error) => (entry.state, entry.error) = (DevToolsNetState::Failed, Some(error.clone())),
        }
        // `slot` just found or made the entry, so it is the last one with this id.
        if let Some(&index) = log.positions.get(&id) {
            let (preview, truncated) = if current { (seen.preview, seen.preview_truncated) } else { (None, false) };
            log.keep_preview(index, preview, truncated);
        }
    }

    /// Changes whenever an entry was added, answered or removed.
    pub fn devtools_network_revision(&self) -> u64 {
        self.devtools.net.snapshot_revision()
    }

    /// Requests dropped from the current log since its last clear or non-preserved navigation.
    pub fn devtools_network_evicted(&self) -> u64 { self.devtools.net.evicted }

    /// The log, oldest request first. On a page never told whether its
    /// Network panel is open, the first read marks the log as inspected, so the answers that
    /// follow keep their whole previews; a closed panel's log stays without previews.
    pub fn devtools_network_entries(&self) -> &[DevToolsNetEntry] {
        let policy = &self.devtools.net.policy;
        if policy.get() == PreviewPolicy::Auto { policy.set(PreviewPolicy::Open); }
        &self.devtools.net.entries[self.devtools.net.head..]
    }

    pub fn devtools_network_entry(&self, id: u64) -> Option<&DevToolsNetEntry> {
        let entries = self.devtools_network_entries();
        let log = &self.devtools.net;
        entries.get(*log.positions.get(&id)? - log.head)
    }

    /// The log as the Sources panel reads it: no mark as inspected.
    pub(crate) fn devtools_network_log(&self) -> &[DevToolsNetEntry] {
        &self.devtools.net.entries[self.devtools.net.head..]
    }

    /// Whether the entries of earlier navigations stay when another one begins.
    pub fn devtools_set_preserve_network_log(&mut self, preserve: bool) {
        self.devtools.net.preserve = preserve;
    }

    /// Whether a Network panel shows this page. Open, the fetch workers make a preview of each
    /// answer (up to 64 KiB) and the log keeps it; closed, none is made or kept, the ones held
    /// go (and the marks of cut ones), and the entries keep their headers, status and timing.
    /// Scripts keep their text for the Sources panel either way.
    pub fn devtools_set_network_open(&mut self, open: bool) {
        let log = &mut self.devtools.net;
        log.policy.set(if open { PreviewPolicy::Open } else { PreviewPolicy::Closed });
        self.worker.set_keep_network_previews(open);
        if open { return; }
        let mut changed = false;
        for entry in &mut log.entries[log.head..] {
            changed |= entry.response_preview.take().is_some() | std::mem::take(&mut entry.preview_truncated);
        }
        log.preview_bytes = 0;
        if changed { log.revision += 1; }
    }

    pub fn devtools_clear_network_log(&mut self) {
        let log = &mut self.devtools.net;
        log.clear_entries();
        log.asked.clear();
        log.clear_scripts();
        log.revision += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch_worker::FetchId;
    use makepad_web_net::{MockTransport, RawHttpResponse};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    use std::time::Duration;

    const BASE: &str = "https://net.test/";

    /// Runs `source` and returns the finished entry of `name`, read the way the Network panel
    /// reads the log; the answer comes from a fetch worker, so the page idles while it is out.
    fn answered(s: &mut PageSession, source: String, name: &str) -> DevToolsNetEntry {
        s.handle_command(PageCommand::EvalJs { id: 1, source }, &mut FixedTextMeasurer);
        let deadline = Instant::now() + Duration::from_secs(4);
        let entry = loop {
            s.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(50));
            let done = s.devtools_network_entries().iter().find(|e| e.url.ends_with(name) && e.state != DevToolsNetState::Pending);
            if let Some(entry) = done.cloned() { break entry; }
            assert!(Instant::now() < deadline, "timed out waiting for the answer to {name}");
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!((entry.state, entry.status), (DevToolsNetState::Finished, Some(200)), "{name}");
        assert!(entry.response_headers.iter().any(|(k, v)| k == "X-Test" && v == "yes"), "{:?}", entry.response_headers);
        assert!(entry.request_headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("user-agent")), "{:?}", entry.request_headers);
        assert!(entry.decoded_bytes > 0 && entry.transfer_bytes > 0, "{} / {}", entry.decoded_bytes, entry.transfer_bytes);
        assert!(entry.duration_ms >= 0.0 && entry.start_offset_ms >= 0.0);
        entry
    }

    /// Fetches `t{i}.txt` (7,000 bytes of text) and returns its finished entry.
    fn fetched(s: &mut PageSession, i: usize) -> DevToolsNetEntry {
        let source = format!("fetch('t{i}.txt').then(r => r.text()).then(t => {{ window.got = t.length }}); 0");
        let entry = answered(s, source, &format!("t{i}.txt"));
        assert_eq!((entry.mime.as_str(), entry.decoded_bytes), ("text/plain", 7000));
        entry
    }

    /// Runs the script `name` and returns its finished entry.
    fn scripted(s: &mut PageSession, name: &str) -> DevToolsNetEntry {
        let source = format!("document.head.appendChild(Object.assign(document.createElement('script'), {{ src: '{name}' }})); 0");
        answered(s, source, name)
    }

    fn script_body(name: &str) -> String {
        format!("window['{name}'] = 1;\n").repeat(100)
    }

    /// The text the Sources panel shows of the script `name`.
    fn source_text(s: &PageSession, name: &str) -> Option<String> {
        let id = s.devtools_sources().into_iter().find(|e| e.url.ends_with(name))?.id;
        s.devtools_source_content(id)
    }

    fn held(s: &PageSession) -> usize {
        let log = &s.devtools.net;
        let sum = log.entries.iter().filter_map(|e| e.response_preview.as_ref()).map(String::len).sum();
        assert_eq!(log.preview_bytes, sum, "the log counts what its entries hold");
        sum
    }

    #[test]
    fn network_eviction_counts_only_lost_entries_and_preserves_order() {
        let mut log = DevToolsNetLog::default();
        let now = Instant::now();
        let url = Url::parse(BASE).unwrap();
        log.enter(1, now);
        let capacity = MAX_DEVTOOLS_NET as u64;
        for id in 1..=2 * capacity + 9 {
            log.slot(id, 1, ResourceKind::Document, &url, now);
        }
        let last = 2 * capacity + 9;
        log.failed(last, "failed");
        let kept = &log.entries[log.head..];
        assert_eq!(kept.len(), MAX_DEVTOOLS_NET);
        assert_eq!((kept[0].id, log.evicted), (capacity + 10, capacity + 9));
        assert_eq!(kept.last().unwrap().state, DevToolsNetState::Failed);
        assert_eq!(log.positions.len(), MAX_DEVTOOLS_NET);
        assert_eq!(u64::from(DevToolsNetEntry::evicted_in_revision(log.snapshot_revision())), capacity + 9);
        log.preserve = true;
        log.enter(2, now);
        assert_eq!(log.evicted, capacity + 9);
        log.preserve = false;
        log.enter(3, now);
        assert!(log.positions.is_empty() && log.entries.is_empty() && log.evicted == 0);
        assert_eq!(DevToolsNetEntry::evicted_in_revision(log.snapshot_revision()), 0);
    }

    #[test]
    fn devtools_net_skips_response_body_previews_when_closed_and_captures_when_open() {
        // Closed, a worker makes no preview; a script keeps its first 64 KiB for Sources, or its
        // whole text once Sources asked; no other kind keeps any text.
        let capture = NetCapture::new();
        capture.set_previews(false);
        let answer = |kind, mime, body: &[u8]| {
            let mut seen = FetchTelemetry::begin("GET", kind);
            seen.answer(200, &[], Some(mime), body, false, &capture);
            seen
        };
        let script = ResourceKind::Script { script_id: 1 };
        let mut seen = answer(script, "text/javascript", b"window.a = 1;");
        seen.decoded(&DecodedPayload::Font { sfnt_bytes: vec![0; 8] });
        assert_eq!((seen.preview.as_deref(), seen.decoded_bytes), (None, 13));
        assert_eq!((seen.script_fallback.as_deref(), seen.source.as_deref()), (Some("window.a = 1;"), None));
        let big = answer(script, "text/javascript", &[b'x'; MAX_PREVIEW_BYTES + 1]).script_fallback.unwrap();
        assert!(big.starts_with(&"x".repeat(MAX_PREVIEW_BYTES)) && big.ends_with("not kept */\n"), "cut and marked");
        for (kind, mime) in [(ResourceKind::Document, "text/html"), (ResourceKind::Xhr { id: 1, upload_listeners: false }, "application/json")] {
            let other = answer(kind, mime, b"{}");
            assert_eq!((other.preview, other.script_fallback, other.source), (None, None, None), "{mime}");
        }
        capture.keep_sources();
        let seen = answer(script, "text/javascript", b"window.a = 1;");
        assert_eq!((seen.script_fallback.as_deref(), seen.source.as_deref()), (None, Some("window.a = 1;")));

        let base = Url::parse(BASE).unwrap();
        let mut transport = MockTransport::default();
        let files = (0..4).map(|i| (format!("t{i}.txt"), format!("body {i} ").repeat(1000), "text/plain"))
            .chain(["app.js", "app2.js"].map(|name| (name.to_string(), script_body(name), "text/javascript")));
        for (name, body, mime) in files {
            let mut answer = RawHttpResponse::new(200, body.into_bytes());
            answer.headers.push(("Content-Type".into(), mime.into()));
            answer.headers.push(("X-Test".into(), "yes".into()));
            transport.insert("GET", &Url::parse_with_base(&name, &base).unwrap(), answer);
        }
        let mut s = PageSession::with_transport(Size::new(200., 100.), crate::RuntimeConfig::default(), transport);
        s.handle_command(PageCommand::LoadHtml { base_url: BASE.into(), html: "<p>net</p>".into() }, &mut FixedTextMeasurer);
        assert_eq!(s.devtools.net.policy.get(), PreviewPolicy::Auto, "a page no browser told keeps bounded previews");

        s.devtools_set_network_open(false);
        let closed = fetched(&mut s, 0);
        assert_eq!((closed.response_preview, closed.preview_truncated), (None, false), "closed: 0 B of preview");
        assert_eq!((held(&s), s.devtools.net.policy.get()), (0, PreviewPolicy::Closed), "reading the log does not open it");
        assert_eq!(scripted(&mut s, "app.js").response_preview, None, "a script loaded closed has no preview either");

        s.devtools_set_network_open(true);
        let open = fetched(&mut s, 1);
        assert_eq!(open.response_preview.as_deref(), Some("body 1 ".repeat(1000).as_str()));
        assert_eq!(held(&s), 7000);
        assert_eq!(scripted(&mut s, "app2.js").response_preview, Some(script_body("app2.js")));

        let revision = s.devtools_network_revision();
        s.devtools_set_network_open(false);
        assert_eq!(held(&s), 0, "closing sheds the previews held");
        assert!(s.devtools_network_revision() > revision);
        let shed = s.devtools_network_entries().iter().find(|e| e.id == open.id).cloned().expect("the entry stays");
        assert_eq!((shed.status, shed.response_headers.len(), shed.timing), (open.status, open.response_headers.len(), open.timing));
        for name in ["app.js", "app2.js"] {
            assert_eq!(source_text(&s, name), Some(script_body(name)), "Sources shows {name} whole with Network closed");
        }
        assert!(fetched(&mut s, 2).response_preview.is_none(), "and later answers get none");
        assert_eq!(held(&s), 0);

        s.devtools_set_network_open(true);
        assert_eq!(fetched(&mut s, 3).response_preview.map(|p| p.len()), Some(7000), "reopened, previews are captured again");
        assert_eq!(held(&s), 7000);

        // A preview made before the panel closed and opened again is left out; the rest is logged.
        let mut late = FetchTelemetry::begin("GET", ResourceKind::Xhr { id: 9, upload_listeners: false });
        late.answer(200, &[("X-Late".into(), "1".into())], Some("text/plain"), b"late", false, &NetCapture::new());
        late.preview_gen = s.worker.network_preview_gen();
        assert_eq!(late.preview.as_deref(), Some("late"), "made while the panel was open");
        s.devtools_set_network_open(false);
        s.devtools_set_network_open(true);
        let requested_url = Url::parse_with_base("late.txt", &base).unwrap();
        let mut done = FetchCompleted { nav_id: s.nav_id, fetch_id: FetchId(1 << 40), kind: ResourceKind::Xhr { id: 9, upload_listeners: false },
            requested_url, result: Err("aborted".into()), telemetry: Some(Box::new(late)), script_permit: None };
        s.devtools_net_answered(&mut done);
        let entry = s.devtools_network_entry(1 << 40).expect("logged");
        assert_eq!((entry.status, entry.decoded_bytes, entry.response_preview.as_deref()), (Some(200), 4, None));
        assert_eq!((held(&s), entry.response_headers.len()), (0, 1));
    }
}
