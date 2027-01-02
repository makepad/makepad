//! [`PageSession`]'s navigation commands: leaving a document, fetching and
//! revisiting history entries, reload, traversal, stop, and the answers of the
//! fetch worker (the document that arrives, or the page that says why not).
#![forbid(unsafe_code)]

use super::{about_blank, escape, page_event, Events, Intent, Markup, Pending, Restore, StreamingDocument};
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
        self.site_navigation = None;
        self.host.page.pending_form_submits.clear();
        self.host.page.pending_link_clicks.clear();
        self.host.page.pending_refresh = None;
        if let Some(js) = &mut self.js { js.clear_microtasks(); }
        // Release the outgoing realm's promises without cancelling keepalive transfers.
        self.host.pending_fetches.retain(|_, pending| !pending.keepalive);
        self.cancel_page_requests();
        self.host.xhrs.abandon(self.nav_id);
        self.host.discard_mutations();
        self.popstate_after_load = false;
    }

    /// Retire the navigation and all its speculative work together. A stop
    /// originating in the page keeps the realm and its queued XHR abort events.
    pub(crate) fn cancel_page_requests(&mut self) {
        self.devtools.net.cancel_pending();
        self.nav_id = NavId(self.nav_id.0 + 1);
        self.worker.cancel_before(self.nav_id);
        self.worker.drop_heads_before(self.nav_id);
        if !self.host.pending_fetches.is_empty() {
            self.cancel_js_fetches(self.host.pending_fetches.keys().copied().collect(),"Navigation canceled the request");
        }
        self.pending = None;
        if self.streaming_document.take().is_some() {
            self.host.page.parser = None;
            self.host.ready_state = crate::scripts::ReadyState::Complete;
        }
        self.next_nav_meta = None;
        self.outstanding = 0;
        self.host.page.render_scripts.clear();
        self.host.page.expected_elements = None;
        self.resume_fetches = false;
        self.pending_stylesheets = 0;
        self.host.page.sheet_inflight.clear();
        self.host.page.sheet_queue.clear();
    }

    /// The start of a navigation.
    pub(super) fn leave(&mut self, events: &mut Events) {
        // Judged before the page lets go of anything: kept in place by the browser when the
        // navigation leaves the site, kept here when it stays.
        self.bfcache.in_place = !self.loading && self.can_freeze_in_place();
        self.bfcache.candidate = self.bfcache.in_place && self.host.can_replay_resources();
        self.host.smooth_scrolls.clear();
        self.host.sub.webtransport.shutdown();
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
        if self.config.embedded_document {
            if matches!(job.url.scheme(), "http" | "https") {
                self.frame_navigation = Some(crate::site_wire::FrameNavigation { url: job.url, method: job.method,
                    content_type: job.headers.into_iter().find(|(k,_)| k.eq_ignore_ascii_case("content-type")).map(|(_,v)|v.into()),
                    body: job.body });
            }
            return;
        }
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
        let id = job.fetch_id.0;
        self.devtools_net_asked(id, ResourceKind::Document, &url).method.clone_from(&job.method);
        let hint = self.host.input.download_hint.as_ref()
            .filter(|(asked, _)| *asked == url.as_str()).map(|(_, name)| name.clone());
        use makepad_web_net::fetch::CacheMode;
        let cache = if intent == Intent::Replace { CacheMode::NoCache } else { CacheMode::Default };
        if let Err(err) = self.worker.submit_navigation_with_hint(job, hint, cache) {
            self.devtools.net.failed(id, &err);
            self.pending = None;
            let address = url.to_string();
            return self.show_error(url, &address, &err, intent, events);
        }
        // Where the site's pages took their subresources from before: connected while the
        // document is on its way.
        if url.scheme() == "https" {
            let (top, network) = (url.origin(), self.worker.network());
            let site = makepad_web_net::origin::SchemefulSite::from_origin(&top).map(std::sync::Arc::new);
            for origin in network.predictor().predicted(&top) {
                let Ok(target) = Url::parse(&origin.to_string()) else { continue };
                self.worker.warm_connection(self.nav_id, top.clone(), target, makepad_web_net::ConnectionHint::Preconnect, site.clone());
            }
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
                self.install(Markup::Complete(&html), url, intent, Some(html.clone()), restore, events);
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
        self.traverse_to(index, events);
    }

    pub(crate) fn traverse_to(&mut self, index: usize, events: &mut Events) {
        if index >= self.history.len() { return; }
        let Some(entry) = self.history.get(index).cloned() else {
            self.leave(events);
            self.site_navigation = Some(crate::site_wire::SiteLoad::Traverse(index));
            return;
        };
        if entry.document != self.document {
            self.save_scroll();
            if let Some(mut page) = self.bfcache.take(entry.document) {
                self.leave(events);
                self.bfcache.in_place = false;
                let freeze = std::mem::take(&mut self.bfcache.candidate);
                if freeze { self.transition("pagehide", events); }
                let frozen = (freeze && self.can_freeze()).then_some(self.document);
                page.host.timers.resume_after((page.host.clock.now() - page.frozen_ms) as u64);
                page.host.xhrs.navigation = Some(self.nav_id);
                page.host.js_abort = self.host.js_abort.clone();
                page.host.dpi = self.host.dpi;
                page.host.viewport = self.host.viewport;
                page.host.set_user_dark(self.host.color_preference.user_dark);
                page.host.dirty.layout = true;
                self.swap_document(page.host, page.js, frozen);
                crate::sw_js::bind_client(&self.host);
                self.bfcache.no_store = false;
                self.stats = page.stats;
                self.title = page.title;
                self.documents += 1;
                self.document = self.documents;
                self.history.renumber(entry.document, self.document);
                self.history.go(index);
                self.url = entry.url;
                if let Ok(url) = Url::parse(&self.url) { self.host.set_document_url(url); }
                self.restore = Some(Restore::Offset(entry.scroll));
                self.loading = false;
                self.a11y.on_document_installed();
                self.site_frame_gen = None;
                self.site_opacity.clear();
                events.push(RuntimeEvent::Resource(crate::ResourceOp::Clear));
                // The renderer gets the restored document's fonts and pictures back before its first frame.
                self.host.replay_resources(events);
                page_event(events, PageEvent::UrlChanged(self.url.clone()));
                page_event(events, PageEvent::TitleChanged(self.title.clone()));
                page_event(events, PageEvent::LoadingChanged(false));
                self.history_changed(events);
                let document = self.document;
                self.transition("pageshow", events);
                if self.document == document && self.pending.is_none() {
                    self.fire_popstate(entry.state_json.as_deref(), events);
                }
                return;
            }
            self.revisit(index, Intent::Traverse(index), entry.scroll, events);
            return;
        }
        // Another place in the document on screen.
        self.save_scroll();
        if self.pending.is_some() {
            self.abandon();
            self.go_on_with_scripts();
            self.loading = false;
            page_event(events, PageEvent::LoadingChanged(false));
        }
        let old_url = self.url.clone();
        self.history.go(index);
        self.url = entry.url.clone();
        if let Ok(url) = Url::parse(&entry.url) {
            self.host.set_document_url(url);
        }
        self.host.follow_target();
        self.restore = Some(Restore::Offset(entry.scroll));
        self.host.dirty.paint = true;
        page_event(events, PageEvent::UrlChanged(entry.url.clone()));
        self.history_changed(events);
        self.traversal_events(&old_url, &entry, events);
    }

    /// Another site's page takes the tab while this one is kept on its thread: it is hidden, hears
    /// `pagehide` (persisted) and its clocks stop. A page that already began leaving counts as
    /// it was then. False, the page left as it is, when it cannot be kept.
    pub(crate) fn freeze_in_place(&mut self, measurer: &mut dyn makepad_web_types::TextMeasurer, events: &mut Events) -> bool {
        let began = std::mem::take(&mut self.bfcache.in_place);
        if (self.loading && !began) || !self.can_freeze_in_place() { return false; }
        events.extend(self.set_visibility(false, measurer));
        self.transition("pagehide", events);
        if !self.can_freeze_in_place() { return false; }
        self.bfcache.frozen_at = Some(self.host.clock.now());
        true
    }

    /// The page kept by [`Self::freeze_in_place`] is shown again at history entry `index`, its own
    /// document: its clocks go on from where they stopped and it hears `pageshow` (persisted),
    /// then `popstate`. False, with nothing done, when the entry is another document's.
    pub(crate) fn thaw_in_place(&mut self, index: usize, events: &mut Events) -> bool {
        let Some(frozen_ms) = self.bfcache.frozen_at else { return false };
        let Some(entry) = self.history.get(index).filter(|e| e.document == self.document).cloned() else { return false };
        self.bfcache.frozen_at = None;
        self.host.timers.resume_after((self.host.clock.now() - frozen_ms).max(0.) as u64);
        self.host.xhrs.navigation = Some(self.nav_id);
        self.host.dirty.layout = true;
        self.history.go(index);
        self.url = entry.url;
        if let Ok(url) = Url::parse(&self.url) { self.host.set_document_url(url); }
        self.restore = Some(Restore::Offset(entry.scroll));
        self.loading = false;
        page_event(events, PageEvent::UrlChanged(self.url.clone()));
        page_event(events, PageEvent::TitleChanged(self.title.clone()));
        page_event(events, PageEvent::LoadingChanged(false));
        self.history_changed(events);
        let document = self.document;
        self.transition("pageshow", events);
        if self.document == document && self.pending.is_none() {
            self.fire_popstate(entry.state_json.as_deref(), events);
        }
        true
    }

    /// Ends the page's parser where it is and drops the scripts that wait for it, for a response,
    /// for each other or for the next time slice. Gives whether the page was being parsed.
    pub(crate) fn drop_parser_and_scripts(&mut self) -> bool {
        self.forget_yielded_scripts();
        self.host.documents.xml_steps.remove(&self.host.page.doc);
        let page = &mut self.host.page;
        page.parser_blocked_on = None;
        page.style_blocked = None;
        page.parser_sheets.clear();
        page.render_scripts.clear();
        page.expected_elements = None;
        page.parser_sheet_script = None;
        page.blocking_script = None;
        page.written_scripts.clear();
        page.pending_writes.clear();
        page.script_sources.clear();
        page.defer_queue.clear();
        page.ordered_scripts.clear();
        page.async_scripts.clear();
        page.parser.take().is_some()
    }

    pub(super) fn stop(&mut self, events: &mut Events) {
        let was_pending = self.pending.is_some();
        self.cancel_font_loads(events);
        self.abandon();
        self.cancel_module_loads();
        self.loading = false;
        self.restore = None;
        // A navigation that never came leaves the page it would have replaced to go on.
        if was_pending { self.go_on_with_scripts(); } else {
            let deferred = !self.host.page.defer_queue.is_empty();
            if self.drop_parser_and_scripts() || deferred { self.host.ready_state = crate::scripts::ReadyState::Complete; }
        }
        if was_pending {
            let shown = self.history.current().map_or_else(String::new, |e| e.url.clone());
            self.url = shown.clone();
            page_event(events, PageEvent::UrlChanged(shown));
        }
        page_event(events, PageEvent::LoadingChanged(false));
    }

    // ----- answers -----

    /// While the document's first load runs, what it takes from other origins: the critical
    /// resources and pictures the network predictor learns of as the load ends.
    fn learn_load(&mut self, done: &FetchCompleted) {
        use makepad_web_net::predictor::SubresourceWeight;
        let weight = match done.kind {
            ResourceKind::Stylesheet { .. } | ResourceKind::Script { .. } | ResourceKind::Module { .. } | ResourceKind::Font { .. } =>
                SubresourceWeight::Critical,
            ResourceKind::Image { key, .. } if key & crate::favicon::FAVICON_KEY_BIT == 0 => SubresourceWeight::Image,
            _ => return,
        };
        let origin = done.requested_url.origin();
        if !self.loading || done.result.is_err() || origin == self.host.page.origin { return; }
        match self.learned.iter_mut().find(|(known, _)| *known == origin) {
            Some((_, known)) => if weight == SubresourceWeight::Critical { *known = weight; },
            None => self.learned.push((origin, weight)),
        }
    }

    pub(super) fn complete(&mut self, done: FetchCompleted, document_net: Option<(makepad_web_net::NetTiming, u8, u64)>, events: &mut Events) {
        let streamed = done.kind == ResourceKind::Document && self.worker.take_download(done.fetch_id);
        if done.nav_id != self.nav_id {
            return;
        }
        self.record_net_complete(&done);
        self.learn_load(&done);
        if streamed {
            self.pending = None;
            self.host.input.download_hint = None;
            return self.restore_after_download(events);
        }
        match done.kind {
            ResourceKind::Document if self.streaming_document.is_some_and(|stream| stream.fetch_id == done.fetch_id) => self.html_finished(done.result, document_net, events),
            ResourceKind::Document => self.document_arrived(done.result, document_net, events),
            ResourceKind::Stylesheet { slot, .. } => self.stylesheet_arrived(slot, done.requested_url, done.result, events),
            ResourceKind::Script { script_id } => {
                self.outstanding = self.outstanding.saturating_sub(1);
                self.script_arrived(script_id, done.result, done.script_permit, events);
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
            ResourceKind::FrameLink { iframe_id, load_id } => self.complete_frame_link(iframe_id, load_id, events),
            ResourceKind::JsFetch { fetch_id, .. } => self.js_fetch_arrived(fetch_id, done.result, events),
            ResourceKind::Xhr { id, .. } => self.xhr_arrived(id, done.fetch_id, done.result, events),
            ResourceKind::Font { face_id } => {
                self.outstanding = self.outstanding.saturating_sub(1);
                self.font_arrived(face_id, done.result, events);
            }
            // The browser's own icon load: never one of the page's outstanding loads.
            ResourceKind::Image { key, .. } if key & crate::favicon::FAVICON_KEY_BIT != 0 => {
                self.favicon_arrived(key, done.requested_url, done.result, events);
            }
            ResourceKind::Image { key, .. } => self.image_arrived(key, done.requested_url, done.result, events),
            ResourceKind::Media { media_id } => {
                self.outstanding = self.outstanding.saturating_sub(1);
                self.media_arrived(media_id, done.result, events);
            }
        }
    }

    fn can_commit_here(&self, destination: &Url) -> bool {
        self.config.storage_client.as_ref().is_none_or(|s| s.allows(&destination.origin()))
            && self.site.as_ref().is_none_or(|s| s.matches(&crate::SiteKey::from_parsed_url(destination)))
    }

    pub(super) fn html_arrived(&mut self, progress: crate::fetch_worker::HtmlProgress, events: &mut Events) {
        let crate::fetch_worker::HtmlProgress { nav_id, fetch_id, head, encoding, bytes } = progress;
        if nav_id != self.nav_id { return; }
        if let Some(mut head) = head {
            // A cross-site redirect is committed only by the destination site, which takes this
            // response, without another navigation request: at once when its body can follow it
            // there, else once it is complete.
            let here = self.can_commit_here(&head.final_url);
            if !here && head.rest.is_none() { return; }
            let Some(pending) = self.pending.take() else { return };
            self.host.input.download_hint = None;
            if !here {
                self.worker.settle_early_hints(None);
                let transfer = crate::site_wire::NavigationTransfer { pending, response: Ok(head), started: Some(self.load_started) };
                self.site_navigation = Some(crate::site_wire::SiteLoad::Transfer(std::sync::Arc::new(transfer)));
                return;
            }
            self.streaming_document = Some(StreamingDocument { fetch_id, encoding });
            head.bytes = bytes;
            return self.commit_response(crate::site_wire::NavigationTransfer { pending, response: Ok(head), started: Some(self.load_started) }, events);
        }
        let Some(stream) = self.streaming_document.as_mut().filter(|s| s.fetch_id == fetch_id) else { return };
        if let Some(enc) = encoding.filter(|_| stream.encoding.is_none()) {
            self.host.page.charset_name = enc.name();
            stream.encoding = Some(enc);
        }
        self.feed_parser(&bytes, false, events);
    }

    fn html_finished(&mut self, result: Result<DecodedPayload, String>, net: Option<(makepad_web_net::NetTiming, u8, u64)>, events: &mut Events) {
        let Some(stream) = self.streaming_document.take() else { return };
        match result {
            Ok(DecodedPayload::Bytes { bytes, content_type, .. }) => {
                let meta = &mut self.host.sub.wiz.perf.nav_meta;
                meta.decoded_body_size = bytes.len() as u64;
                meta.encoded_body_size = net.map_or(meta.decoded_body_size, |(_, _, encoded)| encoded);
                if let Some((timing, redirects, _)) = net {
                    self.host.page.timing.net_timing = Some(timing);
                    self.host.page.timing.redirect_count = redirects;
                }
                // An entirely ASCII prefix may have used every byte of a
                // short body. EOF confirms the default without another chunk.
                let encoding = stream.encoding.or_else(|| charset::meta_prescan(&bytes)).unwrap_or(charset::Charset::Utf8);
                self.host.page.charset_name = encoding.name();
                let text = if encoding == charset::Charset::Utf8 {
                    String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
                } else {
                    std::borrow::Cow::Owned(charset::decode_html(&bytes, content_type.as_deref()))
                };
                if encoding == charset::Charset::Replacement {
                    // A late replacement declaration invalidates even ASCII.
                    // No tree construction or script has run on that prefix.
                    self.start_parser(Markup::FirstChunk(text.as_bytes()), false);
                }
                self.host.page.raw_document_html = Some(crate::devtools_resources::kept_html(&text));
            }
            // The realm may already have run script. End this parser exactly
            // once, keeping the partial document and the failed network entry.
            Err(reason) => {
                if stream.encoding.is_none() { self.start_parser(Markup::FirstChunk(&[]), false); }
                self.host.console(3, format!("Document transfer interrupted: {reason}"));
            }
            _ => {}
        }
        self.feed_parser(&[], true, events);
    }

    pub(super) fn document_arrived(&mut self, result: Result<DecodedPayload, String>, document_net: Option<(makepad_web_net::NetTiming, u8, u64)>, events: &mut Events) {
        let Some(pending) = self.pending.take() else { return };
        let response = match result {
            Ok(DecodedPayload::Bytes { bytes, headers, content_type, final_url, status, .. }) => {
                let mime = content_type.as_deref().map(|t| t.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let disposition = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-disposition")).map(|(_, v)| v.as_str());
                let hint = self.host.input.download_hint.take()
                    .filter(|(asked, _)| *asked == pending.url.as_str() || *asked == final_url.as_str()).map(|(_, name)| name);
                if status < 400 || !bytes.is_empty() {
                    if let Some(filename) = Self::download_name(disposition, hint, &mime, &final_url) {
                        return self.start_download(final_url, filename, mime, bytes, events);
                    }
                }
                Ok(crate::site_wire::FetchedDocument { bytes, headers, content_type, mime, final_url, status, timing: document_net, rest: None })
            }
            Ok(_) => Err("not a document".into()),
            Err(err) => Err(err),
        };
        let navigation = crate::site_wire::NavigationTransfer { pending, response, started: Some(self.load_started) };
        if !self.can_commit_here(navigation.destination()) {
            self.worker.settle_early_hints(None);
            self.site_navigation = Some(crate::site_wire::SiteLoad::Transfer(std::sync::Arc::new(navigation)));
        } else {
            self.commit_response(navigation, events);
        }
    }

    pub(super) fn commit_response(&mut self, navigation: crate::site_wire::NavigationTransfer, events: &mut Events) {
        let answered = navigation.response.as_ref().ok().filter(|d| (200..300).contains(&d.status)).map(|d| &d.final_url);
        self.worker.settle_early_hints(answered);
        let Pending { url, intent, restore, referrer, referrer_policy } = navigation.pending;
        let address = url.to_string();
        let document = match navigation.response {
            Ok(document) => document,
            Err(reason) => return self.show_error(url, &address, &reason, intent, events),
        };
        let crate::site_wire::FetchedDocument { bytes, headers, content_type, mime, final_url, status, timing: document_net, rest } = document;
        if let Some(rest) = rest {
            let fetch_id = FetchId(self.handle());
            self.streaming_document = Some(StreamingDocument { fetch_id, encoding: None });
            self.worker.take_over(rest, self.nav_id, fetch_id);
        }
        if status >= 400 && bytes.is_empty() && self.streaming_document.is_none() {
            let reason = format!("the server answered with HTTP status {status}");
            return self.show_error(final_url, &address, &reason, intent, events);
        }
        let content_type = content_type.as_deref();
        let encoding = charset::document_encoding(&bytes, &mime, content_type, None);
        let html = match mime.as_str() {
            "text/html" if self.streaming_document.is_some() => String::new(),
            "" | "text/html" | "application/xhtml+xml" => charset::decode_document(&bytes, &mime, encoding),
            "image/svg+xml" | "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp"
            | "image/x-icon" => {
                format!("<!doctype html><body style=\"margin:0\"><img src=\"{}\">", escape(&final_url.to_string()))
            }
            m if m.starts_with("text/") || m.ends_with("json") || m.ends_with("javascript") || m.ends_with("xml") => {
                format!("<!doctype html><pre>\n{}</pre>", escape(&charset::decode_document(&bytes, &mime, encoding)))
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
        let mut meta = DocMeta::from_response(&headers, encoding, content_type, referrer.as_ref(), referrer_policy, &final_url);
        // Streaming input is already UTF-8. Preserve the wire encoding for
        // document.characterSet, URL queries and form submissions.
        if let Some(enc) = self.streaming_document.and_then(|stream| stream.encoding) { meta.charset_name = enc.name(); }
        meta.nav_timing = document_net.map(|(nt, redirects, _)| (nt, redirects));
        self.next_nav_meta = Some(super::NavDocMeta {
            initial_url: final_url.to_string(), nav_type: super::nav_type_for_intent(intent), status,
            encoded_body_size: document_net.map_or(bytes.len() as u64, |(_, _, encoded)| encoded),
            decoded_body_size: bytes.len() as u64,
        });
        self.bfcache.next_no_store = headers.iter().any(|(name, value)| name.eq_ignore_ascii_case("cache-control")
            && value.split(',').any(|directive| directive.trim().eq_ignore_ascii_case("no-store")));
        self.next_doc = Some(meta);
        let markup = if self.streaming_document.is_some() { Markup::FirstChunk(&bytes) } else { Markup::Complete(&html) };
        let (web, installed) = (matches!(final_url.scheme(), "http" | "https"), self.documents + 1);
        self.install(markup, final_url, intent, None, restore, events);
        if web && self.document == installed && self.pending.is_none() { self.document_links(&headers); }
    }

    /// Hands a response to the host to save, keeping the document on screen: the address
    /// goes back to it and the load ends, with no error page.
    fn start_download(&mut self, url: Url, filename: String, mime: String, bytes: Vec<u8>, events: &mut Events) {
        let id = self.handle();
        events.push(RuntimeEvent::DownloadRequested { id, url: url.to_string(), filename, mime, bytes });
        self.restore_after_download(events);
    }

    fn restore_after_download(&mut self, events: &mut Events) {
        self.worker.settle_early_hints(None);
        let shown = self.history.current().map_or_else(|| about_blank().to_string(), |e| e.url.clone());
        if shown != self.url {
            self.url = shown.clone();
            page_event(events, PageEvent::UrlChanged(shown));
        }
        self.go_on_with_scripts();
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
        self.install(Markup::Complete(&html), url, intent, None, None, events);
        // The address stays the one asked for, so a reload tries it again.
        self.url = shown.clone();
        if let Some(mut entry) = self.history.current().filter(|e| e.url != shown).cloned() {
            entry.url = shown;
            self.history.set_entry(self.history.cursor(), entry);
        }
    }

    /// The file name a navigation response is saved under, when it is a download: an
    /// `attachment` disposition, an `<a download>` link (`hint`) or a type no page shows.
    pub(crate) fn download_name(disposition: Option<&str>, hint: Option<String>, mime: &str, url: &Url) -> Option<String> {
        let attachment = disposition.and_then(|d| d.split(';').next()).is_some_and(|t| t.trim().eq_ignore_ascii_case("attachment"));
        let displayable = matches!(mime, "" | "text/html" | "application/xhtml+xml" | "image/svg+xml"
            | "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp" | "image/x-icon")
            || mime.starts_with("text/") || mime.ends_with("json") || mime.ends_with("javascript") || mime.ends_with("xml");
        if !attachment && hint.is_none() && displayable { return None; }
        let from_url = || url.path().rsplit('/').next().map(crate::session::percent_decoded);
        let name = disposition.and_then(makepad_web_net::mime::disposition_filename)
            .or(hint)
            .map(|n| n.rsplit(['/', '\\']).next().unwrap_or("").to_string())
            .filter(|n| !n.trim().is_empty())
            .or_else(from_url)
            .map(|n| n.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string())
            .filter(|n| !n.is_empty() && n != "." && n != "..");
        Some(name.unwrap_or_else(|| "download".into()))
    }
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
    fn download_keeps_the_document_and_cancels_the_right_stream() {
        use std::{io::{BufRead, BufReader, Write}, net::TcpListener, sync::{Arc, mpsc}, time::Duration};
        use crate::fetch_worker::PageCommand as DownloadCommand;

        let (send, receive) = mpsc::sync_channel(1);
        let config = RuntimeConfig {
            download_sink: Some(Arc::new(move |event, control| send.send((event, control.clone())).is_ok())),
            fetch_workers: 1, ..Default::default()
        };
        let mut page = PageSession::new(Size::new(300., 200.), config);
        load(&mut page, "<title>Keep this page</title>");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        page.handle_command(PageCommand::Navigate { url }, &mut FixedTextMeasurer);
        let (mut socket, _) = listener.accept().unwrap();
        let timeout = Duration::from_secs(1);
        socket.set_read_timeout(Some(timeout)).unwrap();
        for line in BufReader::new(&socket).lines() { if line.unwrap().is_empty() { break; } }
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4\r\nContent-Disposition: attachment; filename=save.html\r\n\r\n").unwrap();
        let (start, control) = receive.recv_timeout(timeout).unwrap();
        let RuntimeEvent::DownloadStarted { id, filename, .. } = start else { panic!("missing start") };
        assert_eq!(filename, "save.html");
        let events = page.poll_until_idle(&mut FixedTextMeasurer, timeout);
        assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::LoadingChanged(false)))));
        assert!(!events.iter().any(|e| matches!(e, RuntimeEvent::DownloadRequested { .. })));
        assert_eq!((page.url(), page.title()), ("https://n.test/", "Keep this page"));
        control.command(DownloadCommand::CancelDownload { id: id + 1 });
        assert!(!control.is_canceled());
        control.command(DownloadCommand::CancelDownload { id });
        drop(socket);
        assert!(control.is_canceled());
        assert!(matches!(receive.recv_timeout(timeout).unwrap().0, RuntimeEvent::DownloadFailed { id: current, .. } if current == id));
    }

    #[test]
    fn parser_blockers_jump_the_queued_background_requests_in_order() {
        use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
        use std::{sync::{Arc, Mutex}, time::Duration};

        struct Gated(Arc<Mutex<()>>);
        impl NetTransport for Gated {
            fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
                let _guard = self.0.lock().unwrap();
                Ok(RawHttpResponse::new(200, Vec::new()))
            }
        }

        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let config = RuntimeConfig { fetch_workers: 1, ..Default::default() };
        let mut page = PageSession::with_transport(Size::new(300., 200.), config, Gated(gate.clone()));
        load(&mut page, "<script>for (let i=0;i<8;i++) fetch('/data'+i)</script><script async src=async.js></script>\
            <link rel=stylesheet href=style.css><script src=blocking.js></script>");
        drop(held);
        let mut paths: Vec<_> = (0..11).map(|_| page.worker.recv_timeout(Duration::from_secs(2))
            .expect("all requests complete").requested_url.path().to_string()).collect();
        // The worker may already be processing the first request.
        let css = paths.iter().position(|p| p == "/style.css").unwrap();
        assert!(css <= 1, "{paths:?}");
        assert_eq!(paths[css + 1], "/blocking.js");
        paths.drain(css..css + 2);
        assert_eq!(paths.pop().as_deref(), Some("/async.js"));
        assert_eq!(paths, (0..8).map(|i| format!("/data{i}")).collect::<Vec<_>>());
    }

    #[test]
    fn first_styled_frame_precedes_an_already_fetched_async_bundle() {
        use makepad_web_net::{RawHttpResponse, Url};
        use std::{sync::{mpsc, Arc}, time::Duration};

        let mut transport = MockTransport::default();
        for (path, mime, body) in [("style.css", "text/css", "p{color:green}"),
            ("bundle.js", "text/javascript", "document.title='bundle ran'")] {
            let mut response = RawHttpResponse::new(200, body.as_bytes());
            response.headers.push(("Content-Type".into(), mime.into()));
            transport.insert("GET", &Url::parse(&format!("https://n.test/{path}")).unwrap(), response);
        }
        let (tx, rx) = mpsc::channel();
        let config = RuntimeConfig { fetch_workers: 1, wake: Some(Arc::new(move || { let _ = tx.send(()); })), ..Default::default() };
        let mut page = PageSession::with_transport(Size::new(300., 200.), config, transport);
        load(&mut page, "<title>ready</title><link rel=stylesheet href=style.css><p>First paint</p><script async src=bundle.js></script>");
        for _ in 0..2 { rx.recv_timeout(Duration::from_secs(2)).expect("the two mock responses are queued"); }
        let first = page.poll(&mut FixedTextMeasurer);
        assert!(first.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)))));
        assert_eq!(page.title(), "ready");
        assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(page.title(), "bundle ran");
        assert!(!page.is_loading());
    }

    #[test]
    fn navigation_clears_timers_observers_and_canvas_buffers() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        load(&mut page, "<canvas id=c width=64 height=64></canvas><div id=d></div>");
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: "
            setTimeout(() => {}, 60000); setInterval(() => {}, 1000); requestAnimationFrame(() => {});
            window.mo = new MutationObserver(() => {}); mo.observe(d, { attributes: true });
            window.loose = document.createElement('p');
            window.lo = new MutationObserver(() => {}); lo.observe(loose, { attributes: true });
            c.getContext('2d').fillRect(0, 0, 64, 64);
            d.animate([{ opacity: 0 }, { opacity: 1 }], 100000); 1".into() }, &mut FixedTextMeasurer);
        assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: true, .. }))));
        page.collect_garbage();
        let h = &page.host;
        assert!(h.timers.next_wakeup(h.clock.now()).is_some(), "timers armed");
        assert!(!h.raf_queue.is_empty(), "a frame callback queued");
        // An observer of a document node is a root; one of a detached node only is indexed by that node.
        assert!(h.observers.len() == 2 && !h.observer_by_target.is_empty(), "an observer indexed by its target");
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
