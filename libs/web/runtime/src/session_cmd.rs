//! [`PageSession`]'s navigation commands: leaving a document, fetching and
//! revisiting history entries, reload, traversal, stop, and the answers of the
//! fetch worker (the document that arrives, or the page that says why not).
#![forbid(unsafe_code)]

use super::{about_blank, escape, page_event, Events, Intent, Pending, Restore};
use crate::charset;
use crate::fetch_worker::{DecodedPayload, FetchCompleted, FetchId, NavFetchJob, NavId, ResourceKind};
use crate::page::DocMeta;
use crate::{PageSession, RuntimeEvent};
use makepad_web_net::Url;
use makepad_web_types::{PageEvent, Point};
use std::time::Instant;

impl PageSession {
    /// Leaves whatever is in flight: its answers will carry an old id.
    pub(super) fn abandon(&mut self) {
        self.host.page.pending_form_submit = None;
        self.host.page.pending_refresh = None;
        if let Some(js) = &mut self.js { js.clear_microtasks(); }
        self.nav_id = NavId(self.nav_id.0 + 1);
        self.host.xhrs.abandon(self.nav_id);
        self.worker.cancel_before(self.nav_id);
        self.host.discard_mutations();
        self.popstate_after_load = false;
        if !self.host.pending_fetches.is_empty() {
            self.cancel_js_fetches(self.host.pending_fetches.keys().copied().collect(),"Navigation canceled the request");
        }
        self.pending = None;
        self.next_nav_meta = None;
        self.outstanding = 0;
        self.pending_stylesheets = 0;
    }

    /// The start of a navigation.
    pub(super) fn leave(&mut self, events: &mut Events) {
        self.host.smooth_scrolls.clear();
        self.cancel_module_loads();
        self.host.abort_websockets();
        self.host.revoke_document_blobs();
        self.host.media_playback.close_all(events, &mut self.host.page.pictures.videos);
        crate::blob_js::cancel_file_readers(&mut self.host);
        self.on_leave_subsystems(events);
        self.host.firing_aborts.clear();
        self.host.abort_timeouts.clear();
        self.cancel_font_loads(events);
        self.save_scroll();
        self.abandon();
        self.refresh_hops = 0;
        self.host.xhrs.navigation = None;
        self.loading = true;
        self.load_started = Instant::now();
        page_event(events, PageEvent::LoadingChanged(true));
    }

    pub(crate) fn fetch_document_with(&mut self, mut job: NavFetchJob, intent: Intent, restore: Option<Restore>, events: &mut Events) {
        if job.origin.is_some() && job.user_activated {
            self.host.input.consume_transient_activation();
        }
        self.leave(events);
        self.requested = 0;
        self.url = job.url.to_string();
        page_event(events, PageEvent::UrlChanged(self.url.clone()));
        (job.nav_id, job.fetch_id) = (self.nav_id, FetchId(self.handle()));
        let url = job.url.clone();
        let (referrer, referrer_policy) = (job.referrer.clone(), job.referrer_policy);
        self.pending = Some(Pending { url: url.clone(), intent, restore, referrer, referrer_policy });
        self.a11y.on_net_start(job.fetch_id, &job.method);
        if let Err(err) = self.worker.submit_navigation(job) {
            self.pending = None;
            let address = url.to_string();
            self.show_error(url, &address, &err, intent, events);
        }
    }

    /// Shows history entry `index` again, fetching its document when it is not
    /// the one on screen.
    pub(super) fn revisit(&mut self, index: usize, intent: Intent, restore: Point, events: &mut Events) {
        let Some(entry) = self.history.get(index).cloned() else { return };
        let restore = Some(Restore::Offset(restore));
        match (Url::parse(&entry.url), entry.html) {
            (url, Some(html)) => {
                self.leave(events);
                self.url = entry.url;
                page_event(events, PageEvent::UrlChanged(self.url.clone()));
                let url = url.unwrap_or_else(|_| about_blank());
                self.install(&html, url, intent, Some(html.clone()), restore, events);
            }
            (Ok(url), None) => self.fetch_document(url, intent, restore, events),
            (Err(err), None) => {
                self.leave(events);
                self.url = entry.url.clone();
                page_event(events, PageEvent::UrlChanged(self.url.clone()));
                self.show_error(about_blank(), &entry.url, &err.to_string(), intent, events);
            }
        }
    }

    pub(crate) fn reload(&mut self, events: &mut Events) {
        let index = self.history.cursor();
        let Some(entry) = self.history.get(index) else { return };
        let scroll = if entry.document == self.document { self.host.paint_tree.viewport_scroll } else { entry.scroll };
        self.revisit(index, Intent::Replace, scroll, events);
    }

    pub(crate) fn traverse(&mut self, delta: isize, events: &mut Events) {
        // Going back twice before the first page came goes two entries back.
        let from = match &self.pending {
            Some(Pending { intent: Intent::Traverse(i), .. }) => *i,
            _ => self.history.cursor(),
        };
        let Some(index) = from.checked_add_signed(delta).filter(|&i| i < self.history.len()) else {
            return;
        };
        let Some(entry) = self.history.get(index).cloned() else { return };
        if entry.document != self.document {
            self.save_scroll();
            self.revisit(index, Intent::Traverse(index), entry.scroll, events);
            return;
        }
        // Another place in the document on screen.
        self.save_scroll();
        if self.pending.is_some() {
            self.abandon();
            self.loading = false;
            page_event(events, PageEvent::LoadingChanged(false));
        }
        let old_url = self.url.clone();
        self.history.go(index);
        self.url = entry.url.clone();
        if let Ok(url) = Url::parse(&entry.url) {
            self.host.set_document_url(url);
        }
        self.restore = Some(Restore::Offset(entry.scroll));
        self.host.dirty.paint = true;
        page_event(events, PageEvent::UrlChanged(entry.url.clone()));
        self.history_changed(events);
        self.traversal_events(&old_url, &entry, events);
    }

    pub(super) fn stop(&mut self, events: &mut Events) {
        let was_pending = self.pending.is_some();
        self.cancel_font_loads(events);
        self.abandon();
        self.cancel_module_loads();
        self.loading = false;
        self.restore = None;
        if was_pending {
            let shown = self.history.current().map_or_else(String::new, |e| e.url.clone());
            self.url = shown.clone();
            page_event(events, PageEvent::UrlChanged(shown));
        }
        page_event(events, PageEvent::LoadingChanged(false));
    }

    // ----- answers -----

    pub(super) fn complete(&mut self, done: FetchCompleted, document_net: Option<(makepad_web_net::NetTiming, u8, u64)>, events: &mut Events) {
        if done.nav_id != self.nav_id {
            return;
        }
        self.record_net_complete(&done);
        match done.kind {
            ResourceKind::Document => self.document_arrived(done.result, document_net, events),
            ResourceKind::Stylesheet { .. } => self.stylesheet_arrived(done.requested_url, done.result, events),
            ResourceKind::Script { script_id } => {
                self.outstanding = self.outstanding.saturating_sub(1);
                self.script_arrived(script_id, done.result, events);
            }
            ResourceKind::Module { url_id, blocks_load } => {
                if blocks_load { self.outstanding = self.outstanding.saturating_sub(1); }
                self.module_arrived(url_id, done.result, events);
            }
            ResourceKind::FrameDoc { iframe_id, load_id } => self.complete_frame_doc(iframe_id, load_id, done.result, events),
            ResourceKind::FrameScript { iframe_id, load_id, script_id } => self.complete_frame_script(iframe_id, load_id, script_id, done.result, events),
            ResourceKind::FrameStylesheet { iframe_id, load_id, .. } => {
                crate::frames_nav::complete_frame_stylesheet(self, iframe_id, load_id, &done.requested_url, done.result, events);
            }
            ResourceKind::JsFetch { fetch_id } => self.js_fetch_arrived(fetch_id, done.result, events),
            ResourceKind::Xhr { id, .. } => self.xhr_arrived(id, done.fetch_id, done.result, events),
            ResourceKind::Font { face_id } => {
                self.outstanding = self.outstanding.saturating_sub(1);
                self.font_arrived(face_id, done.result, events);
            }
            // The browser's own icon load: never one of the page's outstanding loads.
            ResourceKind::Image { key } if key & crate::favicon::FAVICON_KEY_BIT != 0 => {
                self.favicon_arrived(key, done.requested_url, done.result, events);
            }
            ResourceKind::Image { key } => self.image_arrived(key, done.requested_url, done.result, events),
            ResourceKind::Media { media_id } => {
                self.outstanding = self.outstanding.saturating_sub(1);
                self.media_arrived(media_id, done.result, events);
            }
        }
    }

    pub(super) fn document_arrived(&mut self, result: Result<DecodedPayload, String>, document_net: Option<(makepad_web_net::NetTiming, u8, u64)>, events: &mut Events) {
        let Some(Pending { url, intent, restore, referrer, referrer_policy }) = self.pending.take() else { return };
        let address = url.to_string();
        let (bytes, headers, content_type, final_url, status) = match result {
            Ok(DecodedPayload::Bytes { bytes, headers, content_type, final_url, status, .. }) => {
                (bytes, headers, content_type, final_url, status)
            }
            Ok(_) => return self.show_error(url, &address, "not a document", intent, events),
            Err(err) => return self.show_error(url, &address, &err, intent, events),
        };
        if status >= 400 && bytes.is_empty() {
            let reason = format!("the server answered with HTTP status {status}");
            return self.show_error(final_url, &address, &reason, intent, events);
        }
        let content_type = content_type.as_deref();
        let mime = content_type
            .map(|t| t.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
            .unwrap_or_default();
        let disposition = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-disposition")).map(|(_, v)| v.as_str());
        let hint = self.host.input.download_hint.take()
            .filter(|(asked, _)| *asked == address || *asked == final_url.to_string()).map(|(_, name)| name);
        if let Some(filename) = download_name(disposition, hint, &mime, &final_url) {
            return self.start_download(final_url, filename, mime, bytes, events);
        }
        let html = match mime.as_str() {
            "" | "text/html" | "application/xhtml+xml" => charset::decode_html(&bytes, content_type),
            "image/svg+xml" | "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp"
            | "image/x-icon" => {
                format!("<!doctype html><body style=\"margin:0\"><img src=\"{}\">", escape(&final_url.to_string()))
            }
            m if m.starts_with("text/") || m.ends_with("json") || m.ends_with("javascript") || m.ends_with("xml") => {
                format!("<!doctype html><pre>\n{}</pre>", escape(&charset::decode_text(&bytes, content_type)))
            }
            other => {
                let reason = format!("this browser cannot show content of type {other}");
                return self.show_error(final_url, &address, &reason, intent, events);
            }
        };
        let shown = final_url.to_string();
        if shown != self.url {
            self.url = shown.clone();
            page_event(events, PageEvent::UrlChanged(shown));
        }
        let mut meta = DocMeta::from_response(&headers, &bytes, content_type, referrer.as_ref(), referrer_policy, &final_url);
        meta.nav_timing = document_net.map(|(nt, redirects, _)| (nt, redirects));
        self.next_nav_meta = Some(super::NavDocMeta {
            initial_url: final_url.to_string(), nav_type: super::nav_type_for_intent(intent), status,
            encoded_body_size: document_net.map_or(bytes.len() as u64, |(_, _, encoded)| encoded),
            decoded_body_size: bytes.len() as u64,
        });
        self.next_doc = Some(meta);
        self.install(&html, final_url, intent, None, restore, events);
    }

    /// Hands a response to the host to save, keeping the document on screen: the address
    /// goes back to it and the load ends, with no error page.
    fn start_download(&mut self, url: Url, filename: String, mime: String, bytes: Vec<u8>, events: &mut Events) {
        let id = self.handle();
        events.push(RuntimeEvent::DownloadRequested { id, url: url.to_string(), filename, mime, bytes });
        let shown = self.history.current().map_or_else(|| about_blank().to_string(), |e| e.url.clone());
        if shown != self.url {
            self.url = shown.clone();
            page_event(events, PageEvent::UrlChanged(shown));
        }
        self.loading = false;
        self.restore = None;
        page_event(events, PageEvent::LoadingChanged(false));
    }

    /// A page that says why `address` is not shown, in its place in history.
    pub(super) fn show_error(&mut self, url: Url, address: &str, reason: &str, intent: Intent, events: &mut Events) {
        let html = format!(
            "<!doctype html><meta charset=utf-8><title>Could not load page</title><style>\
             body{{font-family:sans-serif;margin:48px;background:#ffffff;color:#202124}}\
             h1{{font-size:22px}}p{{color:#5f6368}}code{{font-family:monospace}}\
             @media (prefers-color-scheme: dark){{body{{background:#202124;color:#e8eaed}}p{{color:#9aa0a6}}}}\
             </style><h1>Could not load this page</h1><p><code>{}</code></p><p>{}</p>",
            escape(address),
            escape(reason),
        );
        let shown = address.to_string();
        self.install(&html, url, intent, None, None, events);
        // The address stays the one asked for, so a reload tries it again.
        self.url = shown.clone();
        if let Some(entry) = self.history.current_mut() {
            entry.url = shown;
        }
    }
}

/// The file name a navigation response is saved under, when it is a download: an
/// `attachment` disposition, an `<a download>` link (`hint`) or a type no page shows.
fn download_name(disposition: Option<&str>, hint: Option<String>, mime: &str, url: &Url) -> Option<String> {
    let attachment = disposition.and_then(|d| d.split(';').next()).is_some_and(|t| t.trim().eq_ignore_ascii_case("attachment"));
    let unshowable = matches!(mime, "application/octet-stream" | "application/zip" | "application/pdf" | "application/gzip"
        | "application/x-gzip" | "application/x-tar") || mime.starts_with("application/vnd.") || mime.starts_with("audio/") || mime.starts_with("video/");
    if !attachment && hint.is_none() && !unshowable { return None; }
    let from_url = || url.path().rsplit('/').next().map(crate::session::percent_decoded);
    let name = disposition.and_then(disposition_filename)
        .or(hint)
        .map(|n| n.rsplit(['/', '\\']).next().unwrap_or("").to_string())
        .filter(|n| !n.trim().is_empty())
        .or_else(from_url)
        .map(|n| n.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string())
        .filter(|n| !n.is_empty() && n != "." && n != "..");
    Some(name.unwrap_or_else(|| "download".into()))
}

/// The `filename*` (RFC 8187 `charset'lang'%xx`) or else `filename` parameter of a
/// `Content-Disposition` value (RFC 6266 §4.3).
fn disposition_filename(value: &str) -> Option<String> {
    let (mut plain, mut extended) = (None, None);
    let mut rest = value.split_once(';')?.1;
    while !rest.is_empty() {
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let (raw, next) = if let Some(quoted) = after.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = quoted.char_indices();
            let mut end = quoted.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => if let Some((_, e)) = chars.next() { out.push(e) },
                    '"' => { end = i + 1; break; }
                    c => out.push(c),
                }
            }
            (out, quoted[end..].split_once(';').map_or("", |(_, r)| r))
        } else {
            let (v, r) = after.split_once(';').unwrap_or((after, ""));
            (v.trim().to_string(), r)
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "filename" => plain = Some(raw),
            "filename*" => {
                let mut parts = raw.splitn(3, '\'');
                let (charset, _, encoded) = (parts.next().unwrap_or(""), parts.next(), parts.next().unwrap_or(""));
                let bytes = crate::data_url::percent_decode_bytes(encoded);
                extended = if charset.eq_ignore_ascii_case("utf-8") {
                    String::from_utf8(bytes).ok()
                } else if charset.eq_ignore_ascii_case("iso-8859-1") {
                    Some(bytes.into_iter().map(char::from).collect())
                } else { None };
            }
            _ => {}
        }
        rest = next;
    }
    extended.or(plain)
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_net::MockTransport;
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

    fn load(page: &mut PageSession, html: &str) {
        page.handle_command(PageCommand::LoadHtml { base_url: "https://n.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    }

    #[test]
    fn navigation_clears_timers_observers_and_canvas_buffers() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        load(&mut page, "<canvas id=c width=64 height=64></canvas><div id=d></div>");
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: "
            setTimeout(() => {}, 60000); setInterval(() => {}, 1000); requestAnimationFrame(() => {});
            window.mo = new MutationObserver(() => {}); mo.observe(d, { attributes: true });
            c.getContext('2d').fillRect(0, 0, 64, 64);
            d.animate([{ opacity: 0 }, { opacity: 1 }], 100000); 1".into() }, &mut FixedTextMeasurer);
        assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: true, .. }))));
        page.collect_garbage();
        let h = &page.host;
        assert!(h.timers.next_wakeup(h.clock.now()).is_some(), "timers armed");
        assert!(!h.raf_queue.is_empty(), "a frame callback queued");
        assert!(!h.observers.is_empty() && !h.observer_by_target.is_empty(), "an observer indexed by its target");
        assert!(!h.canvases.is_empty(), "a canvas backing store");
        assert!(h.animations.has_active() || !h.web_anim.anim_to_target.is_empty(), "an animation running");
        load(&mut page, "<p>next</p>");
        let h = &page.host;
        assert!(h.timers.next_wakeup(h.clock.now()).is_none(), "no timer survives the navigation");
        assert!(h.raf_queue.is_empty() && h.raf_running.is_empty(), "no frame callback survives");
        assert!(h.observers.is_empty() && h.observer_by_target.is_empty(), "no observer survives");
        assert!(h.canvases.is_empty() && h.page.pictures.canvases.is_empty(), "no canvas buffer survives");
        assert!(h.pending_fetches.is_empty() && h.websockets.is_empty(), "no fetch or socket survives");
        assert!(!h.animations.has_active() && h.web_anim.anim_to_target.is_empty(), "no animation survives");
    }
}
