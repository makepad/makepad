#![forbid(unsafe_code)]

use super::*;

impl PageSession {
    pub(super) fn external_ready(&mut self,id: u64,n: NodeId,events: &mut Events) {
        let Some(result)=self.host.page.script_sources.remove(&id) else {return};
        let doc = self.document;
        self.host.pinned_nodes.push(n);
        let event=match result {
            Ok((source, url))=>{self.run_script(n,&source,Some(&url),events);"load"}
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
    pub(crate) fn script_arrived(&mut self,id: u64,result: Result<DecodedPayload,String>,events: &mut Events) {
        let doc = self.document;
        let integrity = self.host.page.script_integrity.remove(&id);
        let script_cs = self.host.page.script_charset.remove(&id);
        let source=result.and_then(|payload| match payload {
            DecodedPayload::Bytes {bytes,content_type,headers,final_url,..} => {
                if let Some(expected) = integrity.as_deref() {
                    if !crate::sri::matches_integrity(expected, &bytes) {
                        return Err(format!("Failed integrity check for {final_url}"));
                    }
                }
                let extracted = makepad_web_net::MimeType::extract_from_headers(&headers)
                    .or_else(|| content_type.as_deref().and_then(makepad_web_net::MimeType::parse));
                let mime = extracted.as_ref().map(|m| m.essence()).unwrap_or_default();
                let nosniff = makepad_web_net::has_nosniff(&headers);
                if matches!(mime.as_str(), "text/html" | "application/xhtml+xml" | "text/css" | "text/csv")
                    || extracted.as_ref().is_some_and(|m| m.is_image() || m.is_audio_or_video())
                    || (nosniff && !extracted.as_ref().is_some_and(makepad_web_net::MimeType::is_javascript)) {
                    return Err(format!("Cannot execute {final_url} as a script (Content-Type: {mime})"));
                }
                Ok((charset::decode_text_with_fallback(&bytes,content_type.as_deref(),script_cs.as_deref()), final_url.to_string()))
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

    pub(super) fn finish_parser_blocking_script(&mut self, id: u64, events: &mut Events) {
        let doc = self.document;
        self.host.page.parser_blocked_on=None;
        let finished = self.host.page.blocking_script.take();
        let after_writes = finished.and_then(|n| self.host.page.pending_writes.remove(&n));
        if let Some(n)=finished {self.external_ready(id,n,events);}
        if self.document != doc { return; }
        while self.host.page.parser_blocked_on.is_none() {
            let Some(next) = self.host.page.written_scripts.pop_front() else { break };
            self.prepare_script(next,events);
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
                if self.host.page.dom.node(n).is_some() {
                    self.prepare_script(ScriptOptions::new(&self.host, n, true), events);
                }
                if self.document != doc || self.host.page.parser_blocked_on.is_some() { return; }
                if let Some(p) = self.host.page.parser.as_mut() { p.script_done(); }
                self.resume_parser(events);
            }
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
            let owner_doc = self.host.owner_document(node);
            if self.host.frames.frame_of_doc(owner_doc).is_some() {
                if let Some(js) = &mut self.js {
                    let _ = js.with_context(Some(&mut self.host), |cx| crate::frames::wrap_frame_globals(cx, None));
                }
            }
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
            if self.document == doc && self.pending.is_none() && std::mem::take(&mut self.popstate_after_load) {
                let state = self.history.current().and_then(|e|e.state_json.clone());
                self.fire_popstate(state.as_deref(),events);
            }
        }
    }

    pub(crate) fn after_turn(&mut self,events: &mut Events) {
        const MAX_HOST_ACTIONS_PER_TURN: usize = 128;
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
                HostAction::Resource(kind,url)=>{ if let Some((d,c))=self.host.resource_initiator(kind) { self.fetch_subresource_for(d,kind,url,RequestMode::NoCors,c,events); } }
                HostAction::RunDynamicScript(script)=>self.prepare_script(script,events),
                HostAction::JsFetch(job) => self.submit_js_fetch(job, events),
                HostAction::ModuleFetch { url_id, url, credentials, blocks_load, blob } => self.submit_module_fetch(url_id,url,credentials,blocks_load,blob,events),
                HostAction::ModuleAdvance => self.advance_module_graphs(events),
                HostAction::ModuleDeferContinue => self.drain_defer(events),
                HostAction::ModuleFrameProgress(doc) => self.frame_module_progress(doc, events),
                HostAction::FrameNavigate(iframe) => self.navigate_iframe(iframe, events),
                HostAction::FrameNavigateUrl(iframe, url) => self.navigate_iframe_url(iframe, url, events),
                HostAction::FrameLoadRelease => { self.outstanding = self.outstanding.saturating_sub(1); }
                HostAction::WindowStop => crate::frames_nav::stop_window(self, events),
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
    }
}
