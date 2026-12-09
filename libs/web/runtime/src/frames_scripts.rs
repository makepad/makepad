#![forbid(unsafe_code)]
//! Loading a child browsing context's document: the response becomes a document, the HTML
//! parser runs with the frame's classic scripts (parser-blocking, `defer` and `async`), then
//! `DOMContentLoaded` and the frame's `load` once its scripts and pictures are in.
//!
//! Cost: every step is O(1) bookkeeping per script element besides the parse and the scripts
//! themselves; deferred scripts drain in document order once parsing is done.
use super::{discover_iframes, eval_in_frame, install_frame_window};
use crate::charset;
use crate::dom_bindings::reserve;
use crate::dom_extra_js::parse_xml;
use crate::events_js::EventInit;
use crate::fetch_worker::{DecodedPayload, ResourceKind};
use crate::frames_nav::reset_frame_doc_static;
use crate::js_host::with_host;
use crate::page::DocMeta;
use crate::scripts::ReadyState;
use crate::session::{Events, PageSession};
use crate::session_ext::CorsSetting;
use crate::shadow_js::node_id;
use makepad_web_dom::{HtmlParser, Namespace, NodeId, ParseStep};
use makepad_web_net::{RequestMode, Url};

/// What an arrived frame script was waiting as.
enum ScriptSlot {
    Blocking(NodeId),
    Async(NodeId),
    Defer,
}

/// A script's text and final URL, or why it could not be loaded.
type ScriptSource = Result<(String, String), String>;

impl PageSession {
    pub(crate) fn complete_frame_doc(&mut self, iframe_id: u64, load_id: u64, result: Result<DecodedPayload, String>, events: &mut Events) {
        let iframe = node_id(iframe_id);
        let valid = self.host.frames.by_iframe.get(&iframe)
            .is_some_and(|f| f.active && f.load_id == load_id);
        // Superseding or detaching the frame already released the stale load.
        if !valid { return; }
        if makepad_web_net::diag::diag_enabled() {
            match &result {
                Err(err) => if let Some(url) = self.host.frames.by_iframe.get(&iframe).and_then(|f| f.pending_doc_url.as_ref()) {
                    makepad_web_net::diag::resource_failure("frame-doc", url, err);
                },
                Ok(DecodedPayload::Bytes { status, final_url, .. }) if *status >= 400 =>
                    makepad_web_net::diag::resource_failure("frame-doc", final_url, &status.to_string()),
                Ok(_) => {}
            }
        }
        // Keep counting_load true until parsing & child scripts finish (don't decrement yet!).
        let Ok(DecodedPayload::Bytes { bytes, headers, content_type, final_url, .. }) = result else {
            self.release_frame_load(iframe);
            self.fire_node(iframe, "load", "Event", false, false, EventInit::default(), events);
            return;
        };
        let mime = crate::frames_nav::sniff_mime(content_type.as_deref(), &final_url);
        let meta = DocMeta::from_response(&headers, &bytes, content_type.as_deref(), None, Default::default(), &final_url);
        let is_xml = matches!(mime.as_str(), "application/xml" | "text/xml" | "application/xhtml+xml" | "image/svg+xml");
        let text = if is_xml || mime == "text/html" || mime.is_empty() {
            charset::decode_html(&bytes, content_type.as_deref())
        } else if crate::frames_nav::image_doc::is_image_document_mime(&mime) {
            crate::frames_nav::image_doc::image_document_html(&final_url)
        } else {
            format!("<!doctype html><pre>{}</pre>", crate::session::escape(&charset::decode_text(&bytes, content_type.as_deref())))
        };
        self.install_frame_doc(iframe, load_id, &text, final_url, &mime, meta.charset_name, is_xml, Some(meta.referrer_policy), events);
    }

    pub(crate) fn install_frame_doc(
        &mut self,
        iframe: NodeId,
        load_id: u64,
        source: &str,
        url: Url,
        mime: &str,
        charset_name: &'static str,
        is_xml: bool,
        policy: Option<makepad_web_net::ReferrerPolicy>,
        events: &mut Events,
    ) {
        let page_doc = self.document;
        let reset = if let Some(js) = &mut self.js {
            js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, h| {
                let Some(parent) = h.frames.by_iframe.get(&iframe).and_then(|f| f.js).map(|r| r.parent_window)
                    else { return Ok(None) };
                reserve(vm, h, 1)?;
                let doc = reset_frame_doc_static(h, iframe, load_id, url, mime, charset_name, is_xml);
                if let Some(doc) = doc { install_frame_window(vm, h, iframe, doc, parent); }
                Ok(doc)
            })).ok().flatten()
        } else {
            reset_frame_doc_static(&mut self.host, iframe, load_id, url, mime, charset_name, is_xml)
        };
        let Some(doc) = reset else {
            self.release_frame_load(iframe);
            return;
        };
        if let Some(policy) = policy {
            self.host.frames.by_iframe.get_mut(&iframe).unwrap().referrer_policy = policy;
        }
        if is_xml {
            let max = self.config.max_dom_nodes;
            if let Err(msg) = parse_xml(&mut self.host.page.dom, &mut self.host.documents, doc, source, max) {
                let freed = self.host.page.dom.descendants(doc).collect();
                self.host.documents.prune(&freed);
                while let Some(c) = self.host.page.dom.first_child(doc) {
                    self.host.page.dom.detach(c);
                    self.host.page.dom.free_subtree(c);
                }
                let err_el = self.host.page.dom.create_element(Namespace::Html, "parsererror");
                let text = self.host.page.dom.create_text(&msg);
                let _ = self.host.page.dom.append_child(err_el, text);
                let _ = self.host.page.dom.append_child(doc, err_el);
            }
            crate::frames::parser_meta_checkpoint(&mut self.host, iframe, true);
            self.finish_frame_load(iframe, load_id, page_doc, events);
            return;
        }
        let mut parser = HtmlParser::new(doc);
        parser.set_max_nodes(Some(self.config.max_dom_nodes));
        parser.set_scripting(self.config.enable_js && self.host.scripts_allowed(doc));
        parser.feed(source);
        parser.set_eof();
        if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
            frame.parser = Some(parser);
        }
        self.resume_frame_parser(iframe, load_id, events);
    }

    pub(crate) fn resume_frame_parser(&mut self, iframe: NodeId, load_id: u64, events: &mut Events) {
        let page_doc = self.document;
        while self.document == page_doc {
            let step = {
                let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) else { return };
                if !frame.active || frame.load_id != load_id || frame.blocking_script.is_some() {
                    return;
                }
                let Some(parser) = frame.parser.as_mut() else { return };
                parser.step(&mut self.host.page.dom)
            };
            let frame_doc = self.host.frames.by_iframe[&iframe].doc;
            crate::events_js::parser_handlers_for(&mut self.host, frame_doc);
            match step {
                ParseStep::NeedInput => break,
                ParseStep::Done => {
                    crate::frames::parser_meta_checkpoint(&mut self.host, iframe, true);
                    if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
                        frame.parser = None;
                    }
                    self.finish_frame_load(iframe, load_id, page_doc, events);
                    break;
                }
                ParseStep::ExecuteScript(n) => {
                    crate::frames::parser_meta_checkpoint(&mut self.host, iframe, false);
                    if self.prepare_frame_script(iframe, load_id, n, events) || self.document != page_doc { return; }
                    crate::frames::after_frame_script(&mut self.host, iframe, load_id);
                    if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) {
                        if let Some(p) = f.parser.as_mut() { p.script_done(); }
                    }
                }
            }
        }
    }

    /// Prepares a parser-inserted `<script>` of the frame: an inline classic script runs now,
    /// `defer` and `async` sources are fetched without blocking the parser, any other external
    /// classic script blocks it. Returns whether the parser now waits for that script.
    fn prepare_frame_script(&mut self, iframe: NodeId, load_id: u64, n: NodeId, events: &mut Events) -> bool {
        let already = self.host.page.dom.element_data(n).is_some_and(|e| e.already_started);
        // A sandbox without `allow-scripts` on the way up keeps every script of the frame inert.
        if !self.config.enable_js || already || !self.host.scripts_allowed(self.host.owner_document(n)) { return false; }
        self.host.page.dom.set_script_flags(n, true, true);
        let dom = &self.host.page.dom;
        let ty = dom.get_attr(n, "type").map(str::trim);
        if ty.is_some_and(|t| t.eq_ignore_ascii_case("importmap")) {
            self.parse_import_map_script(n, events);
            return false;
        }
        if ty.is_some_and(|t| t.eq_ignore_ascii_case("module")) {
            // Fetched without blocking the parser; it runs with the deferred scripts, or as
            // soon as its graph is in when `async`.
            let (src, is_async) = (dom.get_attr(n, "src").map(|s| s.trim().to_owned()), dom.has_attr(n, "async"));
            self.prepare_module_script(n, true, is_async, src.as_deref(), events);
            return false;
        }
        if !crate::scripts::is_classic_script(dom, n) || dom.has_attr(n, "nomodule") { return false; }
        let Some(src) = dom.get_attr(n, "src").map(|s| s.trim().to_owned()) else {
            let code = dom.text_content(n);
            self.run_frame_script(iframe, n, &code, None, events);
            return false;
        };
        let (is_async, defer_attr) = (dom.has_attr(n, "async"), dom.has_attr(n, "defer"));
        let is_defer = !is_async && defer_attr;
        let cors = CorsSetting::from_attr(dom.get_attr(n, "crossorigin"));
        let (doc, url) = {
            let f = &self.host.frames.by_iframe[&iframe];
            (f.doc, f.url.clone())
        };
        let base = crate::frames_nav::frame_base(&self.host.page.dom, doc, &url);
        let Some(script_url) = (!src.is_empty()).then(|| Url::parse_with_base(&src, &base).ok()).flatten() else {
            self.host.page.pending_script_errors.push_back(n);
            return false;
        };
        let script_id = self.handle();
        let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) else { return false };
        if is_defer {
            f.defer_scripts.push_back(crate::frames::FrameDeferItem::Classic { id: script_id, node: n, url: script_url.clone() });
        } else if is_async {
            f.async_scripts.insert(script_id, (n, script_url.clone()));
        } else {
            f.blocking_script = Some((script_id, n, script_url.clone()));
        }
        let kind = ResourceKind::FrameScript { iframe_id: u64::from(iframe.0.get()), load_id, script_id };
        if self.fetch_subresource_for(doc, kind, script_url, RequestMode::NoCors, cors, events) {
            return !is_defer && !is_async;
        }
        let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) else { return false };
        if is_defer {
            // The drain still runs it in order, as an error.
            f.script_sources.insert(script_id, Err("Could not load script".into()));
            return false;
        }
        if is_async { f.async_scripts.remove(&script_id); } else { f.blocking_script = None; }
        self.host.page.pending_script_errors.push_back(n);
        false
    }

    fn run_frame_script(&mut self, iframe: NodeId, script_node: NodeId, source: &str, source_url: Option<&str>, events: &mut Events) {
        self.set_fuel(self.config.script_ops_budget);
        let Some(js) = &mut self.js else { return };
        let (doc, frame_url) = self.host.frames.by_iframe.get(&iframe).map(|f| (f.doc, f.url.to_string()))
            .unwrap_or((self.host.page.doc, String::new()));
        let url = source_url.map_or(frame_url, str::to_owned);
        let old = self.host.current_script.replace((doc, script_node));
        if let Some((_, p)) = old { self.host.pinned_nodes.push(p); }
        let prev_ip = self.host.frames.insertion_point_doc.replace(doc);
        self.stats.scripts_executed += 1;
        let result = js.with_context(Some(&mut self.host), |cx| eval_in_frame(cx, iframe, source, &url));
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.host.frames.insertion_point_doc = prev_ip;
        self.host.current_script = old;
        if old.is_some() { self.host.pinned_nodes.pop(); }
        self.microtasks(events);
        self.after_turn(events);
    }

    /// Runs an arrived external frame script (or reports its failure), then fires `load` or
    /// `error` at the element in the frame's realm.
    fn exec_frame_script(&mut self, iframe: NodeId, node: NodeId, source: ScriptSource, events: &mut Events) {
        let page_doc = self.document;
        self.host.pinned_nodes.push(node);
        let event = match source {
            Ok((text, url)) => {
                self.run_frame_script(iframe, node, &text, Some(&url), events);
                "load"
            }
            Err(error) => {
                self.host.console(3, error);
                "error"
            }
        };
        if self.document != page_doc { return; }
        if self.host.page.dom.node(node).is_some() {
            let doc = self.host.owner_document(node);
            let prev_ip = self.host.frames.insertion_point_doc.replace(doc);
            self.fire_node(node, event, "Event", false, false, EventInit::default(), events);
            self.host.frames.insertion_point_doc = prev_ip;
        }
        if self.document != page_doc { return; }
        self.host.pinned_nodes.pop();
    }

    pub(crate) fn complete_frame_script(
        &mut self, iframe_id: u64, load_id: u64, script_id: u64, result: Result<DecodedPayload, String>, events: &mut Events,
    ) {
        // A stale completion still gives its load back.
        self.outstanding = self.outstanding.saturating_sub(1);
        let iframe = node_id(iframe_id);
        let (slot, requested) = {
            let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) else { return };
            if !frame.active || frame.load_id != load_id { return; }
            if frame.blocking_script.as_ref().is_some_and(|b| b.0 == script_id) {
                let (_, node, url) = frame.blocking_script.take().unwrap();
                (ScriptSlot::Blocking(node), url)
            } else if let Some((node, url)) = frame.async_scripts.remove(&script_id) {
                (ScriptSlot::Async(node), url)
            } else if let Some(url) = frame.defer_scripts.iter().find_map(|d| match d {
                crate::frames::FrameDeferItem::Classic { id, url, .. } if *id == script_id => Some(url.clone()),
                _ => None,
            }) {
                (ScriptSlot::Defer, url)
            } else {
                return;
            }
        };
        let source = match result {
            Ok(DecodedPayload::Bytes { bytes, content_type, final_url, .. }) =>
                Ok((charset::decode_text(&bytes, content_type.as_deref()), final_url.to_string())),
            Ok(_) => Err("Could not load script".into()),
            Err(err) => {
                if makepad_web_net::diag::diag_enabled() {
                    makepad_web_net::diag::resource_failure("frame-script", &requested, &err);
                }
                Err(err)
            }
        };
        let page_doc = self.document;
        let parsed = |s: &PageSession| s.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.parser.is_none());
        match slot {
            ScriptSlot::Blocking(node) => {
                self.exec_frame_script(iframe, node, source, events);
                if self.document != page_doc { return; }
                crate::frames::after_frame_script(&mut self.host, iframe, load_id);
                if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
                    if frame.active && frame.load_id == load_id {
                        if let Some(p) = frame.parser.as_mut() { p.script_done(); }
                    }
                }
                self.resume_frame_parser(iframe, load_id, events);
            }
            ScriptSlot::Async(node) => {
                self.exec_frame_script(iframe, node, source, events);
                if self.document == page_doc && parsed(self) { self.finish_frame_load(iframe, load_id, page_doc, events); }
            }
            ScriptSlot::Defer => {
                if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) { frame.script_sources.insert(script_id, source); }
                if parsed(self) { self.finish_frame_load(iframe, load_id, page_doc, events); }
            }
        }
    }

    /// Parsing is done: runs the arrived deferred scripts in order, then fires
    /// `DOMContentLoaded`, then the frame's `load` once no script or picture is outstanding.
    pub(crate) fn finish_frame_load(&mut self, iframe: NodeId, load_id: u64, page_doc: u64, events: &mut Events) {
        let live = |s: &PageSession| s.document == page_doc
            && s.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.load_id == load_id);
        {
            let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe)
                .filter(|f| f.active && f.load_id == load_id && f.parser.is_none()) else { return };
            if frame.ready_state == ReadyState::Loading { frame.ready_state = ReadyState::Interactive; }
            if frame.pending_defer_drain { return; }
            frame.pending_defer_drain = true;
        }
        // Classic and module scripts in document order; a module script waits for its graph,
        // and the next one for its evaluation (a top-level `await`) to settle.
        enum Next { Classic(NodeId, ScriptSource), Module(u64, NodeId), Gone }
        loop {
            let next = self.host.frames.by_iframe.get_mut(&iframe).and_then(|f| {
                let (id, node, classic) = match f.defer_scripts.front()? {
                    crate::frames::FrameDeferItem::Classic { id, node, .. } => (*id, *node, true),
                    crate::frames::FrameDeferItem::Module { graph_id, node } => (*graph_id, *node, false),
                };
                if f.modules.evaluating_defer { return None; }
                let next = if classic {
                    Next::Classic(node, f.script_sources.remove(&id)?)
                } else if f.modules.is_ready(id) {
                    Next::Module(id, node)
                } else if f.modules.has_graph(id) {
                    return None;
                } else { Next::Gone };
                f.defer_scripts.pop_front();
                Some(next)
            });
            match next {
                None => break,
                Some(Next::Classic(node, source)) => self.exec_frame_script(iframe, node, source, events),
                Some(Next::Module(id, node)) => { self.run_deferred_module(id, node, events); }
                Some(Next::Gone) => {}
            }
            if !live(self) { return; }
        }
        let (doc, waiting, dcl_fired) = {
            let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) else { return };
            f.pending_defer_drain = false;
            (f.doc, !f.defer_scripts.is_empty() || f.modules.evaluating_defer, f.dcl_fired)
        };
        if waiting { return; }
        if !dcl_fired {
            if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) { f.dcl_fired = true; }
            crate::events_js::parser_handlers_for(&mut self.host, doc);
            discover_iframes(&mut self.host, doc);
            self.fire_node(doc, "DOMContentLoaded", "Event", true, false, EventInit::default(), events);
            if !live(self) { return; }
            if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.responsive_opted_in) {
                f.needs_responsive_measure = true;
                self.host.dirty.layout = true;
            }
            crate::media_js::discover_frame_images(self, iframe, doc, load_id, events);
            // Discovering pictures runs a turn, which may navigate or detach the frame.
            if !live(self) { return; }
        }
        let Some(f) = self.host.frames.by_iframe.get(&iframe) else { return };
        if !f.async_scripts.is_empty() || f.modules.has_script_loads() || self.host.frames.pending_images.contains_key(&iframe) { return; }
        let win = f.window();
        crate::frames_nav::complete_frame_load(self, iframe, load_id, win, page_doc, events);
    }
}
