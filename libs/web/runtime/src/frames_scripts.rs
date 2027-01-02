#![forbid(unsafe_code)]
//! Loading a child browsing context's document: the response becomes a document, the HTML
//! parser runs with the frame's classic scripts (parser-blocking, `defer` and `async`), then
//! `DOMContentLoaded` and the frame's `load` once its scripts and pictures are in.
//!
//! Cost: every step is O(1) bookkeeping per script element besides the parse and the scripts
//! themselves; deferred scripts drain in document order once parsing is done.
use super::{discover_iframes, install_frame_window};
use crate::charset;
use crate::csp::{Destination, RedirectCheck, Request};
use crate::doc_policy::has_token;
use crate::dom_bindings::reserve;
use crate::events_js::EventInit;
use crate::fetch_worker::{DecodedPayload, FetchId, FetchJob, ResourceKind};
use crate::frames_nav::reset_frame_doc_static;
use crate::js_host::with_host;
use crate::page::DocMeta;
use crate::scripts::{ClassicScript, ExternalScript, ReadyState, ScriptInput, ScriptKind, ScriptOptions};
use crate::session::{Events, PageSession};
use crate::session_ext::CorsSetting;
use crate::shadow_js::node_id;
use crate::timers::{AsyncScript, ScriptQueue};
use makepad_compact_str::CompactStr;
use makepad_web_dom::{HtmlParser, NodeId, ParseStep};
use makepad_web_net::{CredentialsMode, FetchMetadata, Origin, RedirectMode, ReferrerPolicy, RequestDestination, RequestMode, Url};

/// What an arrived frame script was waiting as.
enum ScriptSlot {
    Blocking,
    Async,
    Defer,
}

/// A script's text and final URL, or why it could not be loaded.
type ScriptSource = Result<ExternalScript, String>;

impl PageSession {
    pub(crate) fn complete_frame_doc(&mut self, iframe_id: u64, load_id: u64, result: Result<DecodedPayload, String>, events: &mut Events) {
        let iframe = node_id(iframe_id);
        let valid = self.host.frames.by_iframe.get(&iframe)
            .is_some_and(|f| f.active && f.load_id == load_id);
        let request = crate::embedded_navigation::FrameRequestId { navigation: self.nav_id.0, iframe: iframe_id, load: load_id };
        let inbox = self.config.frame_responses.clone();
        // Superseding or detaching the frame already released the stale load.
        if !valid {
            if let Some(inbox) = &inbox { inbox.discard(request); }
            return;
        }
        let remote = inbox.as_ref().is_some_and(|i| i.contains(request));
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
        // "No Content" leaves the frame showing what it showed.
        if matches!(result, Ok(DecodedPayload::Bytes { status: 204 | 205, .. })) {
            if let Some(inbox) = &inbox { inbox.discard(request); }
            self.abandon_frame_load(iframe);
            return;
        }
        // A local file shows in local documents only, whatever page they are all in.
        let refused_file = matches!(&result, Ok(DecodedPayload::Bytes { final_url, .. }) if final_url.scheme() == "file")
            && !self.host.frames.popups.contains_key(&iframe) && !self.host.opens_local_files(self.host.owner_document(iframe));
        let result = if refused_file { Err("access to local files is not allowed".into()) } else { result };
        let failed = match &result {
            Ok(DecodedPayload::Bytes { status, .. }) => *status >= 400,
            Err(_) => true,
            Ok(_) => false,
        };
        if failed && self.host.page.dom.element_data(iframe).is_some_and(|e| e.is_html("object")) {
            if let Some(inbox) = &inbox { inbox.discard(request); }
            crate::frames::object_failed(&mut self.host, iframe);
            self.fire_node(iframe, "error", "Event", false, false, EventInit::default(), events);
            return;
        }
        // What a redirect led to is checked like what the parent asked for.
        let result = match (result, self.host.frames.by_iframe.get(&iframe).and_then(|f| f.pending_doc_url.clone())) {
            (Ok(DecodedPayload::Bytes { redirected: true, final_url, .. }), Some(asked)) if !self.host.frames.popups.contains_key(&iframe)
                && !self.host.csp_allows_frame(iframe, &asked, Some(&final_url)) => Err("refused by Content-Security-Policy".into()),
            (result, _) => result,
        };
        let Ok(DecodedPayload::Bytes { bytes, headers, content_type, final_url, .. }) = result else {
            if let Some(inbox) = &inbox { inbox.discard(request); }
            // A network error over HTTP shows an error page, which is no document of the parent's
            // origin; other schemes leave the frame as it was.
            let network_error = self.host.frames.by_iframe.get(&iframe).and_then(|f| f.pending_doc_url.as_ref())
                .is_some_and(|url| matches!(url.scheme(), "http" | "https"));
            if network_error {
                self.install_blocked_frame_doc(iframe, load_id, events);
            } else {
                self.release_frame_load(iframe);
                self.fire_frame_element_load(iframe, events);
            }
            return;
        };
        // Repeated `Content-Type` fields decide together, as `fetch()` reads them.
        let content_type = Some(crate::form_data::extract_mime_type(&headers)).filter(|s| !s.is_empty()).or(content_type);
        let mime = crate::frames_nav::sniff_mime(content_type.as_deref(), &final_url);
        let parent = self.host.owner_document(iframe);
        let inherited = (!self.host.frames.popups.contains_key(&iframe) && self.host.document_origin(parent).same_origin(&final_url.origin()))
            .then(|| self.host.document_charset(parent));
        let encoding = charset::document_encoding(&bytes, &mime, content_type.as_deref(), inherited);
        let meta = DocMeta::from_response(&headers, encoding, content_type.as_deref(), None, Default::default(), &final_url);
        if let Some(reason) = self.iframe_embed_block_reason(iframe, &final_url, &meta) {
            crate::session::console(events, format!("Blocked iframe {}: {reason}", final_url));
            if let Some(inbox) = &inbox { inbox.discard(request); }
            self.install_blocked_frame_doc(iframe, load_id, events);
            return;
        }
        let secure = self.host.secure_in(iframe, &final_url);
        let policy = crate::doc_policy::DocPolicy::new(secure, meta.origin_agent_cluster, meta.csp);
        if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) {
            f.coep = meta.coep;
            f.next.seed = Some(crate::doc_policy::DocSeed { policy, last_modified: meta.last_modified, ..Default::default() });
        }
        if remote {
            // Install the cross-origin WindowProxy target in the parent. Only the child site
            // parses the response or executes its scripts.
            if self.prepare_frame_document(iframe, load_id, final_url, &mime, meta.charset_name, false, events).is_some() {
                let f = self.host.frames.by_iframe.get_mut(&iframe).unwrap();
                f.referrer_policy = meta.referrer_policy;
                f.remote = Some((request, None));
            } else {
                if let Some(inbox) = &inbox { inbox.discard(request); }
                self.release_frame_load(iframe);
            }
            return;
        }
        let is_xml = matches!(mime.as_str(), "application/xml" | "text/xml" | "application/xhtml+xml" | "image/svg+xml");
        let text = if is_xml || mime == "text/html" || mime.is_empty() {
            charset::decode_document(&bytes, &mime, encoding)
        } else if crate::frames_nav::image_doc::is_image_document_mime(&mime) {
            crate::frames_nav::image_doc::image_document_html(&final_url)
        } else {
            format!("<!doctype html><pre>{}</pre>", crate::session::escape(&charset::decode_document(&bytes, &mime, encoding)))
        };
        match headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("refresh")) {
            Some((_, value)) => self.host.frames.refresh_headers.insert(iframe, value.to_string()),
            None => self.host.frames.refresh_headers.remove(&iframe),
        };
        self.fetch_header_links(&headers, &final_url, meta.referrer_policy, iframe, load_id);
        self.install_frame_doc(iframe, load_id, &text, final_url, &mime, meta.charset_name, is_xml, Some(meta.referrer_policy), events);
    }

    /// Fetches what the `Link` header of a frame's response asks to have ready (HTML §4.6.7).
    /// What uses the resource asks for it again, from the cache. The frame's `load` waits for its
    /// icons and style sheets, and nothing for the rest. The document is not there yet, but its
    /// policies are, and hold for these requests and for where redirects lead them.
    fn fetch_header_links(&mut self, headers: &[(CompactStr, CompactStr)], base: &Url, referrer_policy: ReferrerPolicy, iframe: NodeId, load_id: u64) {
        let Some((doc, csp)) = self.host.frames.by_iframe.get(&iframe)
            .map(|f| (f.doc, f.next.seed.as_ref().map(|s| s.policy.csp.clone()).unwrap_or_default())) else { return };
        let no_origin = |list: &str| !has_token(list, "allow-same-origin");
        let sandboxed = csp.sandbox.as_deref().is_some_and(no_origin) || self.host.page.dom.get_attr(iframe, "sandbox").is_some_and(no_origin)
            || self.host.in_opaque_sandbox(self.host.owner_document(iframe));
        let origin = if sandboxed { Origin::opaque() } else { base.origin() };
        let upgrades = csp.enforces("upgrade-insecure-requests");
        for link in crate::link_header::links(headers) {
            let param = |name: &str| link.param(name);
            let rel = param("rel").unwrap_or_default().to_ascii_lowercase();
            let destination = rel.split_ascii_whitespace().find_map(|rel| match rel {
                "icon" => Some((RequestDestination::Image, Destination::Image)),
                "stylesheet" => Some((RequestDestination::Style, Destination::Style)),
                "prefetch" => Some((RequestDestination::Empty, Destination::Prefetch)),
                "preload" => match param("as").map(str::to_ascii_lowercase).as_deref() {
                    Some("image") => Some((RequestDestination::Image, Destination::Image)),
                    Some("style") => Some((RequestDestination::Style, Destination::Style)),
                    Some("script") => Some((RequestDestination::Script, Destination::Script)),
                    Some("font") => Some((RequestDestination::Font, Destination::Font)),
                    Some("fetch") => Some((RequestDestination::Empty, Destination::Connect)),
                    _ => None,
                },
                _ => None,
            });
            let (Some((destination, checked)), Ok(mut url)) = (destination, Url::parse_with_base(link.target, base)) else { continue };
            if !matches!(url.scheme(), "http" | "https") { continue; }
            if upgrades && url.scheme() == "http" { url.set_protocol("https:"); }
            let check = Request { nonce: param("nonce").unwrap_or_default(), integrity: param("integrity").unwrap_or_default(), ..Request::new(&url, checked) };
            if !csp.check_request(&check, |_| {}) {
                self.host.console(3, format!("Content-Security-Policy refused {url} of a Link header"));
                continue;
            }
            let redirects = RedirectCheck::new(&csp, &check);
            let meta = FetchMetadata {
                destination,
                referrer: Some(base.clone()),
                referrer_policy,
                user_activated: false,
                top_level: self.host.fetch_top_level(doc),
                embedder_policy: self.host.document_coep(doc),
                ..Default::default()
            };
            let held = rel.split_ascii_whitespace().any(|rel| matches!(rel, "icon" | "stylesheet"));
            // No request has id 0, so the answer is dropped on arrival.
            let kind = if held { ResourceKind::FrameLink { iframe_id: u64::from(iframe.0.get()), load_id } }
                else { ResourceKind::Xhr { id: 0, upload_listeners: false } };
            let job = FetchJob {
                nav_id: self.nav_id, fetch_id: FetchId(self.host.worker.handle()), kind,
                url, origin: Some(origin.clone()), allow_file: false, method: "GET".into(), headers: Vec::new(), body: Vec::new(),
                mode: RequestMode::NoCors, credentials: CredentialsMode::Include, redirect: RedirectMode::Follow,
            };
            if let Err(error) = self.host.worker.submit_checked(job, meta, Some(redirects)) {
                makepad_web_net::diag::resource_failure("link-header", base, &error);
            } else if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe).filter(|_| held) {
                let count = if frame.held_links.0 == load_id { frame.held_links.1 } else { 0 };
                frame.held_links = (load_id, count + 1);
            }
        }
    }

    /// Checks `Content-Security-Policy` `frame-ancestors`, `X-Frame-Options`, and parent COEP/CORP
    /// across the full ancestor chain before committing an iframe response.
    fn iframe_embed_block_reason(&self, iframe: NodeId, final_url: &Url, meta: &DocMeta) -> Option<&'static str> {
        let mut ancestors = Vec::new();
        let mut cur_doc = self.host.owner_document(iframe);
        for _ in 0..=crate::frames::MAX_IFRAME_DEPTH + 1 {
            let anc_url = self.host.document_url(cur_doc);
            let anc_origin = self.host.document_origin(cur_doc);
            ancestors.push((anc_url, anc_origin));
            if cur_doc == self.host.page.doc {
                break;
            }
            let Some(parent_iframe) = self.host.frames.frame_of_doc(cur_doc) else { break };
            cur_doc = self.host.owner_document(parent_iframe);
        }
        let doc_origin = final_url.origin();
        if !makepad_web_net::check_frame_embedding(&meta.frame_ancestors, meta.x_frame_options, final_url, &doc_origin, &ancestors) {
            return Some(if meta.frame_ancestors.is_present() {
                "refused by Content-Security-Policy frame-ancestors"
            } else {
                "refused by X-Frame-Options"
            });
        }
        let parent_doc = self.host.owner_document(iframe);
        let parent_coep = self.host.document_coep(parent_doc);
        let parent_origin = self.host.document_origin(parent_doc);
        if !makepad_web_net::check_iframe_coep_adherence(
            parent_coep,
            meta.coep,
            meta.corp,
            &parent_origin,
            &doc_origin,
            parent_origin.same_site(&doc_origin),
        ) {
            return Some("refused by Cross-Origin-Embedder-Policy / Cross-Origin-Resource-Policy");
        }
        None
    }

    /// Installs an empty opaque-origin error document into `iframe` when embedding is blocked
    /// or the load failed, leaking zero bytes or scripts from any response.
    fn install_blocked_frame_doc(&mut self, iframe: NodeId, load_id: u64, events: &mut Events) {
        let page_doc = self.document;
        let url = crate::session::about_blank();
        self.frame_document_arrived(iframe, &url, events);
        let opaque = makepad_web_net::Origin::opaque();
        let reset = if let Some(js) = &mut self.js {
            js.with_context(Some(&mut self.host), |cx| {
                let Some(parent) = with_host(cx, |vm, h| {
                    let Some(parent) = h.frames.by_iframe.get(&iframe).and_then(|f| f.js).map(|r| r.parent_window)
                        else { return Ok(None) };
                    reserve(vm, h, 1)?;
                    Ok(Some(parent))
                })? else { return Ok(None) };
                let doc = with_host(cx, |_, h| {
                    // The error document has an origin of its own, which no window is kept for.
                    if let Some(f) = h.frames.by_iframe.get_mut(&iframe) { f.window_reusable = false; }
                    let doc = reset_frame_doc_static(h, iframe, load_id, url, "text/html", "UTF-8", false);
                    if let Some(d) = doc {
                        h.documents.given_origins.insert(d, opaque.clone());
                        if let Some(f) = h.frames.by_iframe.get_mut(&iframe) {
                            f.origin = opaque.clone();
                            f.coep = makepad_web_net::CrossOriginEmbedderPolicy::UnsafeNone;
                        }
                    }
                    Ok(doc)
                })?;
                if let Some(doc) = doc {
                    install_frame_window(cx, iframe, doc, parent)?;
                }
                Ok(doc)
            }).ok().flatten()
        } else {
            let doc = reset_frame_doc_static(&mut self.host, iframe, load_id, url, "text/html", "UTF-8", false);
            if let Some(d) = doc {
                self.host.documents.given_origins.insert(d, opaque.clone());
                if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) {
                    f.origin = opaque;
                    f.coep = makepad_web_net::CrossOriginEmbedderPolicy::UnsafeNone;
                }
            }
            doc
        };
        if reset.is_none() {
            self.release_frame_load(iframe);
            return;
        }
        self.finish_frame_load(iframe, load_id, page_doc, events);
    }

    pub(crate) fn prepare_frame_document(&mut self, iframe: NodeId, load_id: u64, url: Url, mime: &str,
        charset_name: &'static str, is_xml: bool, events: &mut Events) -> Option<NodeId> {
        self.frame_document_arrived(iframe, &url, events);
        if let Some(js) = &mut self.js {
            js.with_context(Some(&mut self.host), |cx| {
                let Some(parent) = with_host(cx, |vm, h| {
                    let Some(parent) = h.frames.by_iframe.get(&iframe).and_then(|f| f.js).map(|r| r.parent_window)
                        else { return Ok(None) };
                    reserve(vm, h, 1)?;
                    Ok(Some(parent))
                })? else { return Ok(None) };
                let doc = with_host(cx, |_, h| {
                    Ok(reset_frame_doc_static(h, iframe, load_id, url, mime, charset_name, is_xml))
                })?;
                if let Some(doc) = doc {
                    install_frame_window(cx, iframe, doc, parent)?;
                }
                Ok(doc)
            }).ok().flatten()
        } else {
            reset_frame_doc_static(&mut self.host, iframe, load_id, url, mime, charset_name, is_xml)
        }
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
        self.unload_frame_tree(iframe, events);
        if self.document != page_doc { return; }
        let reset = self.prepare_frame_document(iframe, load_id, url, mime, charset_name, is_xml, events);
        let Some(doc) = reset else {
            self.release_frame_load(iframe);
            return;
        };
        let frame = self.host.frames.by_iframe.get_mut(&iframe).unwrap();
        if let Some(policy) = policy { frame.referrer_policy = policy; }
        // The parent's `load` waits for a document that came without a request too: its parser
        // and scripts may go on in later turns.
        if !std::mem::replace(&mut frame.counting_load, true) { self.outstanding += 1; }
        let mut parser = HtmlParser::new(doc);
        parser.set_max_nodes(Some(self.config.max_dom_nodes));
        parser.set_scripting(self.config.enable_js && self.host.scripts_allowed(doc));
        if is_xml {
            self.parse_xml_page(doc, source);
        } else {
            parser.feed(source);
            parser.set_eof();
        }
        if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
            frame.parser = Some(parser);
        }
        self.resume_frame_parser(iframe, load_id, events);
    }

    pub(crate) fn resume_frame_parser(&mut self, iframe: NodeId, load_id: u64, events: &mut Events) {
        let page_doc = self.document;
        // What is parsed before the first script counts too.
        self.task_slice_spent();
        while self.document == page_doc {
            if self.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.load_id == load_id && f.blocking_script.is_none() && f.parser.is_some())
                && self.script_waits(ScriptQueue::Frame { iframe, load_id }) { return; }
            let step = {
                let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) else { return };
                if !frame.active || frame.load_id != load_id || frame.blocking_script.is_some() {
                    return;
                }
                let Some(parser) = frame.parser.as_mut() else { return };
                if self.host.documents.xml.contains(&frame.doc) {
                    let doc = frame.doc;
                    self.next_xml_step(doc)
                } else {
                    parser.step(&mut self.host.page.dom)
                }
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
                    let options = self.parser_script_options(frame_doc, n, events);
                    if self.document != page_doc || !self.host.frames.by_iframe.get(&iframe)
                        .is_some_and(|f| f.active && f.load_id == load_id && f.parser.is_some()) { return; }
                    if let Some(options) = options {
                        self.note_script();
                        if self.prepare_frame_script(iframe, load_id, options, events) || self.document != page_doc { return; }
                    }
                    crate::frames::after_frame_script(&mut self.host, iframe, load_id);
                    let leaves = self.host.leaves_document(iframe);
                    if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) {
                        // A document its script navigates away from is not parsed to its end.
                        if leaves {
                            f.parser = None;
                            self.host.documents.xml_steps.remove(&frame_doc);
                            return;
                        }
                        if let Some(p) = f.parser.as_mut() { p.script_done(); }
                    }
                }
            }
        }
    }

    /// Prepares a parser-inserted `<script>` of the frame: an inline classic script runs now,
    /// `defer` and `async` sources are fetched without blocking the parser, any other external
    /// classic script blocks it. Returns whether the parser now waits for that script.
    fn prepare_frame_script(&mut self, iframe: NodeId, load_id: u64, options: ScriptOptions, events: &mut Events) -> bool {
        let n = options.node;
        match options.kind {
            ScriptKind::ImportMap => {
                self.parse_import_map_script(n, &options.input, events);
                return false;
            }
            ScriptKind::Module => {
                self.prepare_module_script(n, true, options.asynchronous, options.input, events);
                return false;
            }
            ScriptKind::Inert => return false,
            ScriptKind::Classic => {}
        }
        let src = match options.input {
            ScriptInput::Inline(code) => {
                let doc = self.host.owner_document(n);
                if !self.host.csp_allows_inline(None, doc, Some(n), crate::csp::Inline::Script, &code) { return false; }
                self.run_script(n, ClassicScript::Inline(&code), events);
                return false;
            }
            ScriptInput::External(src) => src,
        };
        let (is_async, cors) = (options.asynchronous, options.cors);
        let is_defer = !is_async && options.defer;
        let doc = self.host.frames.by_iframe[&iframe].doc;
        // A srcdoc document inherits its container's fallback base, including
        // when sandboxing gives it an opaque origin.
        let base = self.host.document_base(doc);
        let Some(mut script_url) = (!src.is_empty()).then(|| Url::parse_with_base(&src, &base).ok()).flatten() else {
            self.host.page.dom_tasks.push_back(crate::events_extra::DomTask::ScriptError(n));
            return false;
        };
        self.host.settle_meta_policies(doc);
        self.host.upgrade_insecure(doc, &mut script_url);
        if !self.host.csp_allows_script(n, &script_url, false) {
            self.host.page.dom_tasks.push_back(crate::events_extra::DomTask::ScriptError(n));
            return false;
        }
        if self.pending.is_some() { return false; }
        let script_id = self.handle();
        let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) else { return false };
        if cors != CorsSetting::NoCors { f.modules.classic.asked_cors.insert(script_id); }
        if is_defer {
            f.defer_scripts.push_back(crate::frames::FrameDeferItem::Classic { id: script_id, node: n, url: script_url.clone() });
        } else if is_async {
            f.async_scripts.insert(script_id, (n, script_url.clone()));
        } else {
            f.blocking_script = Some((script_id, n, script_url.clone()));
        }
        let kind = ResourceKind::FrameScript { iframe_id: u64::from(iframe.0.get()), load_id, script_id };
        if self.fetch_subresource_for(doc, kind, script_url, cors, events) {
            return !is_defer && !is_async;
        }
        let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) else { return false };
        if is_defer {
            // The drain still runs it in order, as an error.
            f.script_sources.insert(script_id, Err("Could not load script".into()));
            return false;
        }
        if is_async { f.async_scripts.remove(&script_id); } else { f.blocking_script = None; }
        self.host.page.dom_tasks.push_back(crate::events_extra::DomTask::ScriptError(n));
        false
    }

    /// Runs an arrived external frame script (or reports its failure), then fires `load` or
    /// `error` at the element in the frame's realm.
    fn exec_frame_script(&mut self, iframe: NodeId, node: NodeId, source: ScriptSource, events: &mut Events) {
        let page_doc = self.document;
        // Moved out of the frame's document since preparation: no run, no events.
        if self.host.page.dom.node(node).is_some()
            && self.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.doc != self.host.owner_document(node)) { return; }
        self.host.pinned_nodes.push(node);
        let event = match source {
            Ok(script) => {
                self.run_script(node, ClassicScript::External(&script), events);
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
        let mut asked_cors = false;
        let (slot, node, requested) = {
            let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) else { return };
            if !frame.active || frame.load_id != load_id { return; }
            asked_cors |= frame.modules.classic.asked_cors.remove(&script_id);
            if let Some((_, node, url)) = frame.blocking_script.clone().filter(|b| b.0 == script_id) {
                (ScriptSlot::Blocking, node, url)
            } else if let Some((node, url)) = frame.async_scripts.get(&script_id).cloned() {
                (ScriptSlot::Async, node, url)
            } else if let Some((node, url)) = frame.defer_scripts.iter().find_map(|d| match d {
                crate::frames::FrameDeferItem::Classic { id, node, url } if *id == script_id => Some((*node, url.clone())),
                _ => None,
            }) {
                (ScriptSlot::Defer, node, url)
            } else {
                return;
            }
        };
        let source = match result {
            Ok(DecodedPayload::Bytes { status, final_url, .. }) if !crate::modules_js::ok_status(status) =>
                Err(format!("HTTP status {status} for {final_url}")),
            Ok(DecodedPayload::Bytes { redirected: true, final_url, .. }) if !self.host.csp_allows_script(node, &final_url, true) =>
                Err(format!("Content-Security-Policy refused the script {final_url}")),
            Ok(DecodedPayload::Bytes { bytes, same_origin_chain, final_url, .. }) if !self.host.script_is_intact(node, asked_cors, same_origin_chain, &bytes) =>
                Err(format!("Failed integrity check for {final_url}")),
            Ok(DecodedPayload::Bytes { bytes, content_type, headers, final_url, same_origin_chain, .. }) =>
                match Self::refused_script_type(&headers, content_type.as_deref(), &final_url) {
                    Some(refused) => Err(refused),
                    None => Ok(ExternalScript { source: charset::decode_text(&bytes, content_type.as_deref()),
                        url: final_url.to_string(), permit: None, muted_errors: !asked_cors && !same_origin_chain }),
                },
            Ok(_) => Err("Could not load script".into()),
            Err(err) => {
                if makepad_web_net::diag::diag_enabled() {
                    makepad_web_net::diag::resource_failure("frame-script", &requested, &err);
                }
                Err(err)
            }
        };
        if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) { frame.script_sources.insert(script_id, source); }
        match slot {
            ScriptSlot::Blocking => self.finish_frame_blocking_script(iframe, load_id, events),
            ScriptSlot::Async => self.run_async_script(AsyncScript::Frame { iframe, load_id, script_id }, events),
            ScriptSlot::Defer => self.finish_frame_load(iframe, load_id, self.document, events),
        }
    }

    /// Runs the script the frame's parser waits for, if it is there and there is time for it.
    fn finish_frame_blocking_script(&mut self, iframe: NodeId, load_id: u64, events: &mut Events) {
        let page_doc = self.document;
        if !self.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.load_id == load_id
            && f.blocking_script.as_ref().is_some_and(|b| f.script_sources.contains_key(&b.0))) { return; }
        if !self.takes_script(ScriptQueue::Frame { iframe, load_id }) { return; }
        let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) else { return };
        let Some((id, node, _)) = frame.blocking_script.take() else { return };
        let Some(source) = frame.script_sources.remove(&id) else { return };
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

    pub(crate) fn run_async_frame_script(&mut self, iframe: NodeId, load_id: u64, script_id: u64, events: &mut Events) {
        let page_doc = self.document;
        let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.active && f.load_id == load_id) else { return };
        let (Some((node, _)), Some(source)) = (frame.async_scripts.remove(&script_id), frame.script_sources.remove(&script_id)) else { return };
        self.exec_frame_script(iframe, node, source, events);
        if self.document == page_doc { self.finish_frame_load(iframe, load_id, page_doc, events); }
    }

    /// Goes on with a frame's document that an earlier slice left, if it still shows that one.
    pub(crate) fn resume_frame(&mut self, iframe: NodeId, load_id: u64, events: &mut Events) {
        let Some(frame) = self.host.frames.by_iframe.get(&iframe).filter(|f| f.active && f.load_id == load_id) else { return };
        if frame.blocking_script.is_some() { self.finish_frame_blocking_script(iframe, load_id, events); }
        else if frame.parser.is_some() { self.resume_frame_parser(iframe, load_id, events); }
        else { self.finish_frame_load(iframe, load_id, self.document, events); }
    }

    /// A navigation of the page that never came canceled what its frames were asking for. Documents
    /// on their way are dropped. In those that are there, classic scripts still to come have failed,
    /// nothing else that was asked for is waited for, and the page's `load` waits for them again.
    pub(crate) fn go_on_with_frames(&mut self) {
        let mut frames: Vec<NodeId> = self.host.frames.by_iframe.iter().filter(|(_, f)| f.active).map(|(&iframe, _)| iframe).collect();
        frames.sort_unstable_by_key(|iframe| iframe.0);
        for iframe in frames {
            self.cancel_frame_modules(iframe);
            let frame = self.host.frames.by_iframe.get_mut(&iframe).unwrap();
            if frame.pending_doc_url.is_some() {
                // The count it held went with the requests.
                frame.counting_load = false;
                self.abandon_frame_load(iframe);
                continue;
            }
            if frame.ready_state == ReadyState::Complete || frame.remote.is_some() {
                frame.counting_load = false;
                continue;
            }
            let load_id = frame.load_id;
            let mut late: Vec<u64> = frame.async_scripts.keys().copied().filter(|id| !frame.script_sources.contains_key(id)).collect();
            late.sort_unstable();
            self.host.timers.async_ready.extend(late.iter().map(|&script_id| AsyncScript::Frame { iframe, load_id, script_id }));
            let deferred = frame.defer_scripts.iter().filter_map(|item| match item {
                crate::frames::FrameDeferItem::Classic { id, .. } => Some(*id),
                crate::frames::FrameDeferItem::Module { .. } => None,
            });
            for id in late.into_iter().chain(deferred).chain(frame.blocking_script.as_ref().map(|b| b.0)) {
                frame.script_sources.entry(id).or_insert_with(|| Err("The request was canceled by a navigation".to_owned()));
            }
            frame.held_links = (0, 0);
            self.outstanding += usize::from(frame.counting_load);
            self.host.frames.pending_images.remove(&iframe);
            self.yield_scripts(ScriptQueue::Frame { iframe, load_id });
        }
    }

    /// Something a frame's `Link` header named arrived, or failed to.
    pub(crate) fn complete_frame_link(&mut self, iframe_id: u64, load_id: u64, events: &mut Events) {
        let iframe = node_id(iframe_id);
        let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.held_links.0 == load_id) else { return };
        frame.held_links.1 -= 1;
        if frame.held_links.1 == 0 { self.finish_frame_load(iframe, load_id, self.document, events); }
    }

    /// Hand off a script-created parser to the normal frame loader. A
    /// subsequent open or navigation can supersede an already queued step.
    pub(crate) fn continue_written_frame(&mut self, doc: NodeId, serial: u64, script: Option<ScriptOptions>, events: &mut Events) {
        let Some(iframe) = self.host.frames.frame_of_doc(doc) else { return };
        let Some(frame) = self.host.frames.by_iframe.get(&iframe)
            .filter(|f| f.open_serial == serial && f.pending_doc_url.is_none()) else { return };
        if self.host.leaves_document(iframe) { return; }
        let load_id = frame.load_id;
        if let Some(script) = script {
            let blocking = !script.asynchronous && !script.defer;
            if self.prepare_frame_script(iframe, load_id, script, events) || !blocking { return; }
            if let Some(p) = self.host.frames.by_iframe.get_mut(&iframe).and_then(|f| f.parser.as_mut()) { p.script_done(); }
        }
        if self.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.parser.is_some()) {
            self.resume_frame_parser(iframe, load_id, events);
        } else {
            self.finish_frame_load(iframe, load_id, self.document, events);
        }
    }

    /// Parsing is done: runs the arrived deferred scripts in order, then fires
    /// `DOMContentLoaded`, then the frame's `load` once no script or picture is outstanding.
    pub(crate) fn finish_frame_load(&mut self, iframe: NodeId, load_id: u64, page_doc: u64, events: &mut Events) {
        let (serial, parsed) = {
            let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe)
                .filter(|f| f.active && f.load_id == load_id && f.parser.is_none()) else { return };
            if self.host.documents.open_parsers.contains_key(&frame.doc) { return; }
            let parsed = frame.ready_state == ReadyState::Loading;
            if parsed {
                frame.ready_state = ReadyState::Interactive;
                frame.timing.interactive(self.host.clock.now());
            }
            if frame.pending_defer_drain { return; }
            frame.pending_defer_drain = true;
            (frame.open_serial, parsed.then_some(frame.doc))
        };
        let live = |s: &PageSession| s.document == page_doc && s.host.frames.by_iframe.get(&iframe)
            .is_some_and(|f| f.active && f.load_id == load_id && f.open_serial == serial);
        if let Some(doc) = parsed {
            self.fire_readiness_change(doc, crate::documents::DocumentPhase::Parsed, events);
            if !live(self) { return; }
        }
        // Classic and module scripts in document order; a module script waits for its graph,
        // and the next one for its evaluation (a top-level `await`) to settle.
        enum Next { Classic(NodeId, ScriptSource), Module(u64, NodeId), Gone }
        loop {
            let ready = self.host.frames.by_iframe.get(&iframe).is_some_and(|f| !f.modules.evaluating_defer && match f.defer_scripts.front() {
                Some(crate::frames::FrameDeferItem::Classic { id, .. }) => f.script_sources.contains_key(id),
                Some(crate::frames::FrameDeferItem::Module { graph_id, .. }) => f.modules.is_ready(*graph_id),
                None => false,
            });
            if ready && !self.takes_script(ScriptQueue::Frame { iframe, load_id }) {
                if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) { f.pending_defer_drain = false; }
                return;
            }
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
            if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) { f.timing.dcl_start(self.host.clock.now()); }
            self.fire_content_loaded(doc, events);
            if !live(self) { return; }
            if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) {
                f.timing.dcl_end(self.host.clock.now());
                if f.responsive_opted_in {
                    f.needs_responsive_measure = true;
                    self.host.dirty.layout = true;
                }
            }
            crate::media_js::discover_frame_images(self, iframe, doc, load_id, events);
            crate::frames_nav::image_doc::hold_load_for_css_images(self, iframe, doc, load_id, events);
            // Discovering pictures runs a turn, which may navigate or detach the frame.
            if !live(self) { return; }
        }
        let Some(f) = self.host.frames.by_iframe.get(&iframe) else { return };
        if !f.async_scripts.is_empty() || f.modules.has_script_loads() || self.host.frames.pending_images.contains_key(&iframe) { return; }
        let win = f.window();
        crate::frames_nav::complete_frame_load(self, iframe, load_id, win, page_doc, events);
    }
}
