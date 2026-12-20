#![forbid(unsafe_code)]

use super::*;
use crate::csp::{Destination, Inline, Request};
use crate::session_ext::CorsSetting;

impl PageSession {
    /// Why the response with `headers` from `url` is no classic script, going by its type alone: by
    /// that type a document, style sheet, picture or recording, or not JavaScript where the server
    /// asked for no guessing (`X-Content-Type-Options: nosniff`).
    pub(crate) fn refused_script_type(headers: &makepad_web_net::Headers, content_type: Option<&str>, url: &Url) -> Option<String> {
        let extracted = makepad_web_net::MimeType::extract_from_headers(headers)
            .or_else(|| content_type.and_then(makepad_web_net::MimeType::parse));
        let mime = extracted.as_ref().map(|m| m.essence()).unwrap_or_default();
        let refused = matches!(mime.as_str(), "text/html" | "application/xhtml+xml" | "text/css" | "text/csv")
            || extracted.as_ref().is_some_and(|m| m.is_image() || m.is_audio_or_video())
            || makepad_web_net::has_nosniff(headers) && !extracted.as_ref().is_some_and(makepad_web_net::MimeType::is_javascript);
        refused.then(|| format!("Cannot execute {url} as a script (Content-Type: {mime})"))
    }

    pub(super) fn external_ready(&mut self,id: u64,n: NodeId,events: &mut Events) {
        let Some(result)=self.host.page.script_sources.remove(&id) else {return};
        // HTML "execute the script element": moved out of its preparation-time
        // document (or that document went away), it neither runs nor fires.
        if let Some(prepared) = self.host.modules.classic.prepared_in.remove(&id) {
            if self.host.page.dom.node(n).is_some()
                && (self.host.owner_document(n) != prepared || !self.host.is_active_doc(prepared)) { return; }
        }
        let doc = self.document;
        self.host.pinned_nodes.push(n);
        let event=match result {
            Ok(ExternalScript { source, url, permit }) => {
                self.run_script(n, &source, Some(&url), events);
                if let (Some(cache), Some(permit)) = (&self.config.script_cache, permit) { cache.compiled(&permit); }
                "load"
            }
            Err(error)=>{
                if makepad_web_net::diag::diag_enabled() {
                    let base = self.host.document_base(self.host.owner_document(n));
                    if let Some(url) = script_src(&self.host,n).and_then(|s| Url::parse_with_base(&s,&base).ok()) { makepad_web_net::diag::resource_failure("script", &url, &error); }
                }
                self.host.console(3,error);self.host.js_errors+=1;"error"}
        };
        if self.document != doc { return; }
        if self.host.page.dom.node(n).is_some() {
            let parser_doc = self.host.page.dom.element_data(n).is_some_and(|e| e.parser_inserted)
                .then(|| self.host.owner_document(n));
            let prev_ip = if let Some(pd) = parser_doc { self.host.frames.insertion_point_doc.replace(pd) } else { self.host.frames.insertion_point_doc };
            self.fire_node(n,event,"Event",false,false,Default::default(),events);
            self.host.frames.insertion_point_doc = prev_ip;
        }
        if self.document != doc { return; }
        self.host.pinned_nodes.pop();
    }
    pub(crate) fn script_arrived(&mut self, id: u64, result: Result<DecodedPayload, String>,
        permit: Option<Box<crate::script_cache::Permit>>, events: &mut Events) {
        let doc = self.document;
        let node = self.prepared_script(id);
        let asked_cors = self.host.modules.classic.asked_cors.remove(&id);
        if !asked_cors && self.reload_with_cors(id, node, &result, events) { return; }
        let integrity = self.host.page.script_integrity.remove(&id);
        let script_cs = self.host.page.script_charset.remove(&id);
        let source=result.and_then(|payload| match payload {
            DecodedPayload::Bytes {bytes,content_type,headers,final_url,status,redirected,same_origin_chain,..} => {
                if let Some(n) = node.filter(|_| redirected) {
                    if !self.host.csp_allows_script(n, &final_url, true) { return Err(format!("Content-Security-Policy refused the script {final_url}")); }
                }
                if !crate::modules_js::ok_status(status) {
                    return Err(format!("HTTP status {status} for {final_url}"));
                }
                if let Some(expected) = integrity.as_deref() {
                    let mode = if asked_cors { RequestMode::Cors } else { RequestMode::NoCors };
                    crate::fetch_worker::url_fetch_meta::check_integrity(expected, mode, same_origin_chain, &bytes).map_err(|e| format!("{final_url}: {e}"))?;
                }
                if let Some(refused) = Self::refused_script_type(&headers, content_type.as_deref(), &final_url) { return Err(refused); }
                let (source, encoding) = charset::decode_script(bytes, content_type.as_deref(), script_cs.as_deref());
                let permit = permit.filter(|_| encoding == charset::Charset::Utf8);
                Ok(ExternalScript { source, url: final_url.to_string(), permit })
            }
            _=>Err("Invalid script resource".into()),
        });
        self.host.page.script_sources.insert(id,source);
        if self.host.page.parser_blocked_on==Some(id) {
            if self.host.page.parser_sheet_script.take() == Some(id) && self.script_blocking_sheet_pending() {
                self.host.page.style_blocked = Some(StyleBlocked::External(id));
                return;
            }
            self.finish_parser_blocking_script(id, events);
        } else if let Some(n)=self.host.page.async_scripts.remove(&id) {self.external_ready(id,n,events);}
        else {
            self.drain_ordered(events);
            if self.document == doc && self.host.page.parser.is_none() { self.drain_defer(events); }
        }
    }

    /// Asks again for a script of another origin whose integrity is to be checked, when its
    /// element says the request was a CORS one and nothing vouches for that: script may have
    /// changed the attribute since, and a digest must not tell what the page may not read.
    fn reload_with_cors(&mut self, id: u64, node: Option<NodeId>, result: &Result<DecodedPayload, String>, events: &mut Events) -> bool {
        let (Some(n), Ok(DecodedPayload::Bytes { same_origin_chain: false, .. })) = (node, result) else { return false };
        let dom = &self.host.page.dom;
        let cors = CorsSetting::from_attr(dom.get_attr(n, "crossorigin"));
        if cors == CorsSetting::NoCors || !self.host.page.script_integrity.contains_key(&id) { return false; }
        let doc = self.host.owner_document(n);
        let Some(url) = script_src(&self.host, n).and_then(|src| Url::parse_with_base(&src, &self.host.document_base(doc)).ok())
            .filter(|url| self.host.csp_allows_script(n, url, false)) else { return false };
        self.host.modules.classic.asked_cors.insert(id);
        self.fetch_subresource_for(doc, ResourceKind::Script { script_id: id }, url, cors, events)
    }

    /// The element whose external script `id` is.
    fn prepared_script(&self, id: u64) -> Option<NodeId> {
        let page = &self.host.page;
        if page.parser_blocked_on == Some(id) { return page.blocking_script; }
        page.async_scripts.get(&id).copied().or_else(|| page.ordered_scripts.iter().chain(&page.defer_queue).find_map(|item| match item {
            DeferItem::Classic { script_id, node } if *script_id == id => Some(*node),
            _ => None,
        }))
    }

    /// Whether the policies of its document let inline classic script `n` run.
    pub(super) fn allows_inline_script(&mut self, n: NodeId) -> bool {
        let (doc, code) = (self.host.owner_document(n), child_text_content(&self.host.page.dom, n));
        self.host.csp_allows_inline(None, doc, Some(n), Inline::Script, &code)
    }

    /// Prepares a script its document's policies allow. A refused external one fails to load; a
    /// refused inline one does nothing.
    pub(super) fn prepare_allowed_script(&mut self, mut options: ScriptOptions, events: &mut Events) {
        let (n, cors) = (options.node, options.cors != CorsSetting::NoCors);
        if options.kind == ScriptKind::Classic && options.src.is_none() && !self.allows_inline_script(n) { return; }
        // One that waits for the parser's fetch slot is checked when it has it.
        let waits = options.parser && self.host.page.parser_blocked_on.is_some() && options.src.is_some() && !options.asynchronous && !options.defer;
        if let Some(src) = options.src.as_deref().filter(|src| options.kind == ScriptKind::Classic && !waits && !src.is_empty()) {
            let doc = self.host.owner_document(n);
            self.host.settle_meta_policies(doc);
            let mut url = Url::parse_with_base(src, &self.host.document_base(doc)).ok();
            let upgraded = url.as_mut().is_some_and(|url| self.host.upgrade_insecure(doc, url));
            if url.as_ref().is_some_and(|url| !self.host.csp_allows_script(n, url, false)) {
                let page = &mut self.host.page;
                page.pending_script_errors.push_back(n);
                // The parser does not wait for it, so what was written after it comes next.
                if page.parser_blocked_on.is_none() && page.blocking_script == Some(n) {
                    page.blocking_script = None;
                    if let (Some(p), Some(after)) = (page.parser.as_mut(), page.pending_writes.remove(&n)) { p.insert_at_cursor(&after); }
                }
                return;
            }
            if upgraded { options.src = url.map(|url| url.to_string()); }
        }
        self.prepare_script(options, events);
        if cors {
            let page = &self.host.page;
            let queued = page.ordered_scripts.iter().chain(&page.defer_queue).filter_map(|item| match item { DeferItem::Classic { script_id, node } => Some((*script_id, *node)), _ => None });
            let id = page.async_scripts.iter().map(|(&id, &node)| (id, node)).chain(queued).chain(page.parser_blocked_on.zip(page.blocking_script)).find(|s| s.1 == n);
            self.host.modules.classic.asked_cors.extend(id.map(|s| s.0));
        }
    }

    /// Asks for a passive resource of a document, or fails it when that document's policies
    /// refuse it.
    fn load_resource(&mut self, kind: ResourceKind, mut url: Url, events: &mut Events) {
        let Some((doc, cors)) = self.host.resource_initiator(kind) else { return };
        if doc != self.host.page.doc { self.host.settle_meta_policies(doc); }
        let (destination, node) = match kind {
            ResourceKind::Stylesheet { slot, .. } => (Destination::Style, self.host.page.sheets.slots.get(slot).and_then(|s| s.origin)),
            ResourceKind::FrameStylesheet { .. } => (Destination::Style, self.host.linked_sheet(doc, &url)),
            ResourceKind::Font { .. } => (Destination::Font, None),
            ResourceKind::Media { media_id } => (Destination::Media, self.host.media_playback.pending_fetches.get(&media_id).map(|f| f.0)),
            // A picture was checked when its entry was made.
            _ => { self.host.upgrade_insecure(doc, &mut url); self.fetch_subresource_for(doc, kind, url, cors, events); return; }
        };
        let doc = if destination == Destination::Media { node.map_or(doc, |n| self.host.owner_document(n)) } else { doc };
        // The page knows its style sheets by their addresses.
        if !matches!(kind, ResourceKind::Stylesheet { .. }) { self.host.upgrade_insecure(doc, &mut url); }
        let request = Request { nonce: node.map_or("", |n| self.host.element_nonce(n)), ..Request::new(&url, destination) };
        let allowed = self.host.csp_allows_request(doc, &request, None);
        let refused = Err("refused by Content-Security-Policy".to_owned());
        match kind {
            ResourceKind::Stylesheet { slot, .. } if !allowed => {
                self.outstanding += 1;
                self.pending_stylesheets += 1;
                self.stylesheet_arrived(slot, url, refused, events);
            }
            ResourceKind::FrameStylesheet { iframe_id, load_id, .. } if !allowed => {
                self.outstanding += 1;
                crate::frames_nav::complete_frame_stylesheet(self, iframe_id, load_id, &url, refused, events);
            }
            _ => {
                let url = if allowed { url } else { crate::csp::refused_url() };
                self.fetch_subresource_for(doc, kind, url, cors, events);
            }
        }
    }

    /// A preload may have followed redirects under an earlier policy. Recheck
    /// the chain for its consumer, even if a decoder has already used the head.
    pub(crate) fn csp_allows_redirects(&mut self, done: &crate::fetch_worker::FetchCompleted) -> bool {
        let Ok(payload) = &done.result else { return true };
        let hops = match done.telemetry.as_ref().and_then(|t| t.redirects.as_deref()) {
            Some(urls) => urls,
            None => match payload {
                DecodedPayload::Bytes { redirected: true, final_url, .. } => std::slice::from_ref(final_url),
                _ => return true,
            }
        };
        let Some((_, earlier)) = hops.split_last() else { return true };
        let kind = done.kind;
        let asked = &done.requested_url;
        let h = &self.host;
        let (doc, destination) = match kind {
            // Script and module delivery check their final address.
            ResourceKind::Script { script_id } => return self.prepared_script(script_id)
                .is_none_or(|n| earlier.iter().all(|url| h.csp_allows_script(n, url, true))),
            ResourceKind::Module { url_id, .. } => return earlier.iter()
                .all(|url| self.csp_allows_module_redirect(url_id, asked, url)),
            ResourceKind::Stylesheet { .. } | ResourceKind::FrameStylesheet { .. } => (h.resource_initiator(kind).map(|i| i.0), Destination::Style),
            ResourceKind::Font { .. } => (h.resource_initiator(kind).map(|i| i.0), Destination::Font),
            ResourceKind::Image { key, .. } => (h.page.image_meta.get(&(key as usize)).map(|m| m.0), Destination::Image),
            ResourceKind::Media { media_id } => (h.media_playback.pending_fetches.get(&media_id).map(|f| h.owner_document(f.0)), Destination::Media),
            ResourceKind::JsFetch { fetch_id, .. } => (h.pending_fetches.get(&fetch_id).map(|p| p.capability.owner().frame
                .and_then(|f| h.frames.by_iframe.get(&f)).map_or(h.page.doc, |f| f.doc)), Destination::Connect),
            ResourceKind::Xhr { id, .. } => (h.xhrs.document_of(id), Destination::Connect),
            _ => return true,
        };
        let Some(doc) = doc.filter(|&doc| h.csp(doc).is_some()) else { return true };
        let nonce = match kind {
            ResourceKind::Stylesheet { slot, .. } => h.page.sheets.slots.get(slot).and_then(|s| s.origin),
            ResourceKind::FrameStylesheet { .. } => h.linked_sheet(doc, asked),
            _ => None,
        }.map_or("", |n| h.element_nonce(n));
        hops.iter().all(|url| h.csp_allows_request(doc, &Request {
            nonce, redirected_to: Some(url), ..Request::new(asked, destination)
        }, None))
    }

    pub(super) fn finish_parser_blocking_script(&mut self, id: u64, events: &mut Events) {
        let doc = self.document;
        self.host.page.parser_blocked_on=None;
        let finished = self.host.page.blocking_script.take();
        let after_writes = finished.and_then(|n| self.host.page.pending_writes.remove(&n));
        if let Some(n)=finished {self.external_ready(id,n,events);}
        if self.document != doc { return; }
        while self.host.page.parser_blocked_on.is_none() {
            let Some(next) = self.host.page.written_scripts.pop_front() else { break };
            self.prepare_allowed_script(next,events);
            if self.document != doc { return; }
        }
        if self.host.page.parser_blocked_on.is_some() {
            if let (Some(blk), Some(after)) = (self.host.page.blocking_script, after_writes) {
                self.host.page.pending_writes.entry(blk).or_default().push_str(&after);
            }
            return;
        }
        if let Some(p)=self.host.page.parser.as_mut(){
            p.script_done();
            if let Some(after) = after_writes { p.insert_at_cursor(&after); }
        }
        self.resume_parser(events);
    }

    pub(crate) fn resume_style_blocked(&mut self, events: &mut Events) {
        match self.host.page.style_blocked.take() {
            Some(StyleBlocked::Inline(n)) => {
                let doc = self.document;
                if self.host.page.dom.node(n).is_some() && self.host.owner_document(n) == self.host.page.doc {
                    self.prepare_script(ScriptOptions::new(&self.host, n, true), events);
                }
                if self.document != doc || self.host.page.parser_blocked_on.is_some() { return; }
                if let Some(p) = self.host.page.parser.as_mut() { p.script_done(); }
                self.resume_parser(events);
            }
            // With the parser gone, it is the deferred scripts that waited.
            Some(StyleBlocked::External(_)) if self.host.page.parser.is_none() => self.drain_defer(events),
            Some(StyleBlocked::External(id)) => self.finish_parser_blocking_script(id, events),
            None => {}
        }
    }

    pub(crate) fn drain_ordered(&mut self,events: &mut Events) {
        if self.host.page.draining_ordered { return; }
        self.host.page.draining_ordered = true;
        let doc = self.document;
        while self.document == doc && self.pending.is_none() {
            match self.host.page.ordered_scripts.front().copied() {
                Some(DeferItem::Classic { script_id,node }) if self.host.page.script_sources.contains_key(&script_id) => {
                    self.host.page.ordered_scripts.pop_front();
                    self.external_ready(script_id,node,events);
                }
                // A frame document's graph may wait here too; a frame that went away took it along.
                Some(DeferItem::Module { graph_id,.. }) if self.host.module_graph_ready(graph_id) != Some(false) => {
                    self.host.page.ordered_scripts.pop_front();
                    if self.host.module_graph_ready(graph_id).is_some() { self.run_graph(graph_id,events); }
                }
                _ => break,
            }
        }
        if self.document == doc { self.host.page.draining_ordered = false; }
    }

    pub(crate) fn drain_defer(&mut self,events: &mut Events) {
        if self.host.modules.draining_defer { return; }
        self.host.modules.draining_defer = true;
        let doc = self.document;
        while self.document == doc && self.pending.is_none() && self.host.page.parser.is_none() && !self.host.modules.evaluating_defer {
            // Deferred scripts wait for script-blocking style sheets; the id is unused.
            if !self.host.page.defer_queue.is_empty() && self.script_blocking_sheet_pending() {
                self.host.page.style_blocked.get_or_insert(StyleBlocked::External(0));
                break;
            }
            match self.host.page.defer_queue.front().copied() {
                Some(DeferItem::Classic { script_id, node }) if self.host.page.script_sources.contains_key(&script_id) => {
                    self.host.page.defer_queue.pop_front();
                    self.external_ready(script_id,node,events);
                }
                Some(DeferItem::Module { graph_id, node }) if self.host.modules.is_ready(graph_id) => {
                    self.host.page.defer_queue.pop_front();
                    self.run_deferred_module(graph_id,node,events);
                }
                _ => break,
            }
        }
        if self.document == doc { self.host.modules.draining_defer = false; }
    }

    pub(crate) fn finish_parsing_events(&mut self,events: &mut Events) {
        let doc = self.document;
        // A handler may insert another empty script. Give that element its
        // own turn and leave pending elements rooted until dispatch.
        for _ in 0..self.host.page.pending_script_errors.len() {
            if self.pending.is_some() { return; }
            let node = self.host.page.pending_script_errors.pop_front().unwrap();
            self.fire_node(node,"error","Event",false,false,Default::default(),events);
            if self.document != doc { return; }
        }
        if self.pending.is_some() || self.document==0 || self.host.ready_state!=ReadyState::Interactive || !self.host.page.defer_queue.is_empty() || self.host.modules.evaluating_defer {return;}
        if !self.host.page.dom_content_loaded {
            self.host.page.dom_content_loaded=true;
            self.host.page.timing.dcl_start(self.host.clock.now());
            self.fire(Some(self.host.page.doc),"DOMContentLoaded","Event",true,false,Default::default(),events);
            if self.document == doc { self.host.page.timing.dcl_end(self.host.clock.now()); }
        }
        if self.document != doc || self.pending.is_some() { return; }
        if self.outstanding==0 && self.host.page.ordered_scripts.is_empty() && !self.host.modules.has_script_loads() {
            // This transition also latches window.load for this document:
            // later resource completions no longer enter the Interactive arm.
            self.host.ready_state=ReadyState::Complete;
            self.host.page.timing.complete(self.host.clock.now());
            self.fire(Some(self.host.page.doc),"readystatechange","Event",false,false,Default::default(),events);
            if self.document != doc || self.pending.is_some() { return; }
            self.host.page.timing.load_start(self.host.clock.now());
            self.fire(None,"load","Event",false,false,Default::default(),events);
            if self.document == doc { self.host.page.timing.load_end(self.host.clock.now()); }
            if self.document != doc || self.pending.is_some() { return; }
            let shown = crate::events_extra::EventInit { flags: &[("persisted", false)], ..Default::default() };
            self.fire(None,"pageshow","PageTransitionEvent",false,false,shown,events);
            if self.document == doc && self.pending.is_none() && std::mem::take(&mut self.popstate_after_load) {
                let state = self.history.current().and_then(|e|e.state_json.clone());
                self.fire_popstate(state.as_deref(),events);
            }
        }
    }

    pub(crate) fn after_turn(&mut self,events: &mut Events) {
        // Only a guard against a script that never stops asking: pages queue thousands at once.
        const MAX_HOST_ACTIONS_PER_TURN: usize = 1 << 16;
        // Passive loads (images, style sheets, fonts, media) have a budget of their own: a page
        // of many images never uses up the one that stops a runaway script.
        const MAX_RESOURCE_ACTIONS_PER_TURN: usize = 1024;
        if self.in_after_turn { return; }
        self.custom_element_checkpoint(events);
        self.in_after_turn = true;
        let doc = self.document;
        let mut scripts = 0;
        let mut actions = 0;
        let mut resources = 0usize;
        while self.document == doc {
            self.host.reconcile_dom();
            let Some(first) = self.host.actions.first() else { break };
            if matches!(first,HostAction::Resource(..)) {
                resources += 1;
                if resources > MAX_RESOURCE_ACTIONS_PER_TURN {
                    // Only the loads go; scripts, fetches and navigations queued with them still run.
                    let mut fonts = Vec::new();
                    self.host.actions.retain(|a| match a {
                        HostAction::Resource(ResourceKind::Font { face_id },_) => { fonts.push(*face_id); false }
                        HostAction::Resource(..) => false,
                        _ => true,
                    });
                    if resources == MAX_RESOURCE_ACTIONS_PER_TURN + 1 {
                        self.host.console(2,"Resource loads left out: more than 1024 in one turn".into());
                    }
                    for face_id in fonts { self.font_arrived(face_id,Err("resource limit".into()),events); }
                    continue;
                }
            } else {
                if matches!(first,HostAction::RunDynamicScript(_)) { scripts += 1; }
                actions += 1;
            }
            if scripts > MAX_DYNAMIC_SCRIPTS_PER_TURN || actions > MAX_HOST_ACTIONS_PER_TURN {
                let nav = self.nav_id;
                let mut fetches = Vec::new();
                for action in std::mem::take(&mut self.host.actions) {
                    if self.nav_id != nav { break; }
                    match action {
                        HostAction::JsFetch(job) => fetches.push(job.id),
                        HostAction::ModuleFetch { url_id, .. } => self.module_arrived(url_id,Err("Host action limit exceeded".into()),events),
                        HostAction::ModuleAdvance => self.advance_module_graphs(events),
                        HostAction::ModuleDeferContinue => self.drain_defer(events),
                        HostAction::ModuleFrameProgress(doc) => self.frame_module_progress(doc, events),
                        _ => {}
                    }
                }
                if !fetches.is_empty() && self.nav_id == nav { self.cancel_js_fetches(fetches,"Host action limit exceeded"); }
                self.host.js_errors += 1;
                self.host.console(3,"Script aborted: host action limit exceeded".into());
                break;
            }
            // Keep the remaining nodes visible to the collector while callbacks run.
            match self.host.actions.remove(0) {
                HostAction::Resource(kind,url)=>self.load_resource(kind,url,events),
                HostAction::RunDynamicScript(script)=>self.prepare_allowed_script(script,events),
                HostAction::JsFetch(job) => self.submit_js_fetch(job, events),
                HostAction::ModuleFetch { url_id, url, credentials, blocks_load, blob } => self.submit_module_fetch(url_id,url,credentials,blocks_load,blob,events),
                HostAction::ModuleAdvance => self.advance_module_graphs(events),
                HostAction::ModuleDeferContinue => self.drain_defer(events),
                HostAction::ModuleFrameProgress(doc) => self.frame_module_progress(doc, events),
                HostAction::FrameNavigate(iframe) => self.navigate_iframe(iframe, events),
                HostAction::FrameNavigateUrl(iframe, url) => self.navigate_iframe_url(iframe, url, events),
                HostAction::FrameReload(iframe) => self.reload_frame(iframe, events),
                HostAction::FrameLoadRelease => { self.outstanding = self.outstanding.saturating_sub(1); }
                HostAction::FramePushState(iframe) => self.push_frame_state(iframe, events),
                HostAction::WindowStop(frame) => crate::frames_nav::stop_window(self, frame),
                action => self.apply_history_action(action, events),
            }
        }
        self.in_after_turn = false;
        if self.document != doc { return; }
        self.host.xhrs.submit_pending(&self.worker);
        self.host.reconcile_dom();
        self.host.reap_detached_dom();
        self.title.clone_from(&self.host.title);
        self.stats.js_errors=self.host.js_errors;
        events.append(&mut self.host.events_out);
        if self.host.local_storage.is_dirty() { let _ = self.host.local_storage.flush_if_dirty(); }
        self.report_violations(events);
    }
}

impl WebHost {
    /// Whether the policies of its document let script element `n` load `url`, which is where a
    /// redirect led when `redirected`.
    pub(crate) fn csp_allows_script(&self, n: NodeId, url: &Url, redirected: bool) -> bool {
        let doc = self.owner_document(n);
        if self.csp(doc).is_none() { return true; }
        let written = script_src(self, n).unwrap_or_default();
        let asked = Url::parse_with_base(&written, &self.document_base(doc)).ok();
        self.csp_allows_request(doc, &Request {
            written: written.split('#').next().unwrap_or_default(),
            nonce: self.element_nonce(n), integrity: self.page.dom.get_attr(n, "integrity").unwrap_or_default(),
            parser_inserted: self.page.dom.element_data(n).is_some_and(|e| e.parser_inserted),
            redirected_to: redirected.then_some(url),
            ..Request::new(asked.as_ref().filter(|_| redirected).unwrap_or(url), Destination::Script)
        }, None)
    }

    /// Whether `bytes`, which came for a CORS request or not, are what the `integrity` of script
    /// element `n` asks for.
    pub(crate) fn script_is_intact(&self, n: NodeId, asked_cors: bool, same_origin_chain: bool, bytes: &[u8]) -> bool {
        let mode = if asked_cors { RequestMode::Cors } else { RequestMode::NoCors };
        self.page.dom.get_attr(n, "integrity").filter(|s| !s.trim().is_empty()).is_none_or(|expected|
            crate::fetch_worker::url_fetch_meta::check_integrity(expected, mode, same_origin_chain, bytes).is_ok())
    }

    /// The `<link>` of `doc` whose style sheet `url` is.
    fn linked_sheet(&self, doc: NodeId, url: &Url) -> Option<NodeId> {
        let (dom, base) = (&self.page.dom, self.document_base(doc));
        dom.descendants(doc).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("link")
            && e.attr("href").and_then(|href| Url::parse_with_base(href, &base).ok()).is_some_and(|u| &u == url)))
    }

    /// `upgrade-insecure-requests`: what the document asks for over HTTP goes over HTTPS. True
    /// when that changed `url`.
    pub(crate) fn upgrade_insecure(&self, doc: NodeId, url: &mut Url) -> bool {
        let upgrades = url.scheme() == "http" && self.csp(doc).is_some_and(|csp| csp.enforces("upgrade-insecure-requests"));
        if upgrades { url.set_protocol("https:"); }
        upgrades
    }
}
