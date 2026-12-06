use crate::charset;
use crate::modules_js::DeferItem;
use crate::fetch_worker::{DecodedPayload,ResourceKind};
use crate::js_host::{with_host,HostAction,WebHost};
use crate::session::{Events,PageSession};
use makepad_js::error::JsResult;
use makepad_js::{ErrorKind,JsContext,JsException,JsValue,ObjectKind};
use makepad_web_dom::{Dom,HtmlParser,NodeId,ParseStep};
use makepad_web_net::{RequestMode,Url};

#[derive(Clone,Copy,PartialEq,Eq)]
pub(crate) enum ReadyState { Loading, Interactive, Complete }
impl ReadyState {
    pub fn as_str(self) -> &'static str { match self { Self::Loading=>"loading",Self::Interactive=>"interactive",Self::Complete=>"complete" } }
}

const MAX_DYNAMIC_SCRIPTS_PER_TURN: usize = 64;

fn classic(dom: &Dom,n: NodeId) -> bool {
    if let (Some(target),Some(event)) = (dom.get_attr(n,"for"),dom.get_attr(n,"event")) {
        let space = |c:char|matches!(c,' '|'\t'|'\n'|'\r'|'\x0c');
        let event=event.trim_matches(space);
        if !target.trim_matches(space).eq_ignore_ascii_case("window") ||
            !(event.eq_ignore_ascii_case("onload") || event.eq_ignore_ascii_case("onload()")) { return false; }
    }
    if let Some(ty) = dom.get_attr(n,"type") {
        return ty.is_empty() || crate::modules_js::javascript_mime(
            ty.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c')));
    }
    dom.get_attr(n,"language").filter(|s| !s.is_empty()).is_none_or(|language|
        crate::modules_js::javascript_mime(&format!("text/{language}")))
}

/// Script preparation captures these attributes before author code can change
/// the element again. A dynamic external script with async set to false
/// enters the execution-order queue shared by classic scripts and modules.
pub(crate) struct ScriptOptions {
    pub node: NodeId,
    parser: bool,
    asynchronous: bool,
    defer: bool,
    kind: ScriptKind,
    src: Option<String>,
    mode: RequestMode,
}
#[derive(Clone,Copy,PartialEq)]
enum ScriptKind { Classic, Module, ImportMap, Inert }

impl ScriptOptions {
    fn new(h: &WebHost, node: NodeId, parser: bool) -> Self {
        let dom = &h.page.dom;
        let ty = dom.get_attr(node,"type").unwrap_or("");
        let kind = if ty.eq_ignore_ascii_case("module") { ScriptKind::Module }
            else if ty.eq_ignore_ascii_case("importmap") { ScriptKind::ImportMap }
            else if classic(dom,node) && !dom.has_attr(node,"nomodule") { ScriptKind::Classic }
            else { ScriptKind::Inert };
        Self { node, parser, kind, src: dom.get_attr(node,"src").map(str::to_owned),
            asynchronous: dom.has_attr(node,"async") || (!parser && !h.page.non_force_async.contains(&node)),
            defer: dom.has_attr(node,"defer"), mode: if dom.has_attr(node,"crossorigin") { RequestMode::Cors } else { RequestMode::NoCors } }
    }
}

/// A connected classic inline script runs before the insertion API returns.
/// External scripts and modules keep their fetch and evaluation queues.
pub(crate) fn script_connected(h: &mut WebHost, n: NodeId) {
    let dom = &h.page.dom;
    if !dom.element_data(n).is_some_and(|e| e.is_html("script") && !e.already_started && !e.parser_inserted)
        || !dom.is_connected(h.page.doc,n) { return; }
    if !dom.has_attr(n,"src") && dom.text_content(n).is_empty() { return; }
    let options = ScriptOptions::new(h,n,false);
    if options.kind == ScriptKind::Inert { return; }
    h.page.dom.set_script_flags(n,false,true);
    if options.kind == ScriptKind::Classic && options.src.is_none() { h.inline_scripts.push(n); }
    else { h.actions.push(HostAction::RunDynamicScript(options)); }
}

fn eval_nested(cx: &mut JsContext, source: &str, filename: &str) -> JsResult<()> {
    let vm = &mut *cx.vm;
    let name = vm.heap.alloc_string(filename.into());
    let compiled = makepad_js::parser::parse_script(source,&mut vm.atoms)
        .and_then(|(ast,root)| makepad_js::compiler::compile_script(&ast,root,&vm.atoms,&mut vm.heap,name));
    let value = match compiled {
        Ok(func) => {
            let script = vm.alloc_object(Some(vm.realm.function_proto),ObjectKind::Closure {
                func,upvalues:vec![],home_object:None,field_init:None,is_arrow:false,
            });
            let global = JsValue::from_obj(vm.global);
            cx.call(JsValue::from_obj(script),global,&[])
        }
        Err(e) => Err(vm.throw_error(ErrorKind::SyntaxError,&e.message)),
    };
    match value {
        Err(JsException::Thrown(e)) => {
            let mark = cx.root_mark(); cx.root(e);
            let result = crate::js_host::report_throw(cx,e);
            cx.root_reset(mark); result
        }
        other => other.map(|_| ()),
    }
}

pub(crate) fn run_connected_scripts(cx: &mut JsContext) -> JsResult<()> {
    let (scripts, pins) = with_host(cx,|_,h| {
        let list = std::mem::take(&mut h.inline_scripts);
        let pins = h.pinned_nodes.len();
        h.pinned_nodes.extend_from_slice(&list);
        Ok((list,pins))
    })?;
    let result = scripts.into_iter().try_for_each(|n| {
        let job = with_host(cx,|_,h| {
            if !h.page.dom.is_connected(h.page.doc,n) { return Ok(None); }
            h.inline_script_count += 1;
            if h.inline_script_count > MAX_DYNAMIC_SCRIPTS_PER_TURN {
                if h.inline_script_count == MAX_DYNAMIC_SCRIPTS_PER_TURN + 1 {
                    h.console(3,"Script aborted: host action limit exceeded".into()); h.js_errors += 1;
                }
                return Ok(None);
            }
            let old = h.current_script;
            if let Some(old) = old { h.pinned_nodes.push(old); }
            h.current_script = (h.page.dom.subtree_root(n) == h.page.doc).then_some(n);
            Ok(Some((h.page.dom.text_content(n),h.page.url.to_string(),old)))
        })?;
        let Some((source,url,old)) = job else { return Ok(()) };
        let result = eval_nested(cx,&source,&url);
        with_host(cx,|_,h| {
            h.current_script = old;
            if old.is_some() { h.pinned_nodes.pop(); }
            Ok(())
        })?;
        result
    });
    with_host(cx,|_,h| { h.pinned_nodes.truncate(pins); Ok(()) })?;
    result
}
impl WebHost {
    fn truncated(&mut self) {
        if !self.page.write_truncated {
            self.page.write_truncated=true;
            self.console(3,"DOM node limit exceeded: HTML parsing truncated".into()); self.js_errors+=1;
        }
    }
}

/// Nested writes execute inline scripts in the active context, preserving the outer turn's fuel and roots.
pub(crate) fn document_write(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let mut html = String::new();
    for &v in a {
        let s = cx.to_string(v)?;
        if html.len().saturating_add(s.len()) > 1024*1024 { return Err(cx.vm.range_error("document.write limit exceeded")); }
        html.push_str(&s);
    }
    let active=with_host(cx,|vm,h| {
        if h.page.write_truncated { return Err(vm.range_error("DOM node limit exceeded")); }
        let Some(p) = h.page.parser.as_mut() else { return Ok(false); };
        if h.current_script.is_none() {return Ok(false);}
        if h.page.doc_write_depth>=20 || h.page.doc_write_bytes.saturating_add(html.len())>1024*1024 {
            return Err(vm.range_error("document.write limit exceeded"));
        }
        h.page.doc_write_bytes+=html.len(); h.page.doc_write_depth+=1;
        p.insert_at_cursor(&html);
        Ok(true)
    })?;
    if !active {return Ok(JsValue::UNDEFINED);}
    let result=(|| {
        loop {
            let job=with_host(cx,|vm,h| {
                let Some(p)=h.page.parser.as_mut() else {return Ok(None)};
                let step=p.step_inserted(&mut h.page.dom);
                if p.node_limit_exceeded() {
                    h.truncated();
                    return Err(vm.range_error("DOM node limit exceeded"));
                }
                crate::events_js::parser_handlers(h);
                let ParseStep::ExecuteScript(n)=step else {return Ok(None)};
                h.page.dom.set_script_flags(n,true,true);
                h.reconcile_dom();
                let ty = h.page.dom.get_attr(n,"type").unwrap_or("").trim();
                if ty.eq_ignore_ascii_case("importmap") {
                    // Merged now, so an import later in this script turn sees it.
                    match h.modules.parse_import_map_node(&h.page.dom,&h.page.base,n) {
                        Ok(warnings) => for msg in warnings { h.console(2,msg); },
                        Err(msg) => { h.console(3,msg); h.js_errors+=1; }
                    }
                    return Ok(Some((n,None,None)));
                }
                if ty.eq_ignore_ascii_case("module") {
                    h.actions.push(HostAction::RunDynamicScript(ScriptOptions::new(h,n,true)));
                    return Ok(Some((n,None,None)));
                }
                if !classic(&h.page.dom,n) || h.page.dom.has_attr(n,"nomodule") {return Ok(Some((n,None,None)));}
                if h.page.dom.has_attr(n,"src") {
                    h.actions.push(HostAction::RunDynamicScript(ScriptOptions::new(h,n,true)));
                    return Ok(Some((n,None,None)));
                }
                let prev=h.current_script.replace(n);
                if let Some(p) = prev { h.pinned_nodes.push(p); }
                Ok(Some((n,Some(h.page.dom.text_content(n)),prev)))
            })?;
            let Some((_,source,prev))=job else {break};
            let evaluated=if let Some(source)=source {
                let value = eval_nested(cx,&source,"<document.write>");
                with_host(cx,|_,h| {
                    h.current_script = prev;
                    if prev.is_some() { h.pinned_nodes.pop(); }
                    Ok(())
                })?;
                value
            } else {Ok(())};
            with_host(cx,|_,h| {if let Some(p)=h.page.parser.as_mut(){p.script_done();} Ok(())})?;
            evaluated?;
        }
        Ok(JsValue::UNDEFINED)
    })();
    with_host(cx,|_,h| {h.page.doc_write_depth-=1;Ok(())})?;
    result
}

impl PageSession {
    pub(crate) fn start_parser(&mut self,html: &str,events: &mut Events) {
        let mut p=HtmlParser::new(self.host.page.doc);
        p.set_max_nodes(Some(self.config.max_dom_nodes));
        p.set_scripting(self.config.enable_js);
        p.feed(html); p.set_eof();
        self.host.page.parser=Some(p);
        self.resume_parser(events);
    }

    fn resume_parser(&mut self,events: &mut Events) {
        let doc = self.document;
        while self.document == doc && self.host.page.parser_blocked_on.is_none() {
            let page=&mut self.host.page;
            let Some(p)=page.parser.as_mut() else {return};
            let step=p.step(&mut page.dom);
            if p.node_limit_exceeded() {self.host.truncated();}
            crate::events_js::parser_handlers(&mut self.host);
            match step {
                ParseStep::NeedInput=>break,
                ParseStep::Done=>{
                    self.host.page.parser=None;
                    self.host.reap_detached_dom();
                    self.host.ready_state=ReadyState::Interactive;
                    self.fire(Some(self.host.page.doc),"readystatechange","Event",false,false,Default::default(),events);
                    if self.document != doc || self.pending.is_some() { return; }
                    self.after_turn(events);
                    if self.document != doc { return; }
                    self.drain_defer(events);
                    break;
                }
                ParseStep::ExecuteScript(n)=>{
                    if self.config.enable_js && self.host.page.dom.element_data(n).is_some_and(|e| !e.already_started) {
                        self.host.page.dom.set_script_flags(n,true,true);
                        self.after_turn(events);
                        if self.document != doc { return; }
                        self.prepare_script(ScriptOptions::new(&self.host,n,true),events);
                        if self.document != doc { return; }
                    }
                    if self.host.page.parser_blocked_on.is_some() {break;}
                    if let Some(p)=self.host.page.parser.as_mut() {p.script_done();}
                }
            }
        }
    }

    fn prepare_script(&mut self,options: ScriptOptions,events: &mut Events) {
        // A running parser script can write several external scripts before
        // yielding. Only the first owns the parser's blocking fetch slot.
        if options.parser && options.kind == ScriptKind::Classic && options.src.is_some()
            && !options.asynchronous && !options.defer && self.host.page.parser_blocked_on.is_some() {
            self.host.page.written_scripts.push_back(options);
            return;
        }
        let ScriptOptions { node: n, parser, asynchronous, defer, kind, src, mode } = options;
        match kind {
            ScriptKind::Inert => return,
            ScriptKind::ImportMap => return self.parse_import_map_script(n,events),
            _ => {}
        }
        let page=&self.host.page;
        if src.as_deref().is_some_and(|s| s.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c')).is_empty()) {
            // An empty external URL queues an element error task. It is never
            // resolved against the base URL or treated as an inline script.
            self.host.page.pending_script_errors.push_back(n);
            return;
        }
        if kind == ScriptKind::Module { return self.prepare_module_script(n,parser,asynchronous,src.as_deref(),events); }
        let Some(src)=src.as_deref() else {
            let code=page.dom.text_content(n);
            self.run_script(n,&code,events);return;
        };
        let url=Url::parse_with_base(src,&page.base);
        let id=self.handle();
        if asynchronous {self.host.page.async_scripts.insert(id,n);}
        else if !parser {self.host.page.ordered_scripts.push_back(DeferItem::Classic { script_id: id, node: n });}
        else if defer {self.host.page.defer_queue.push_back(DeferItem::Classic { script_id: id, node: n });}
        else {self.host.page.parser_blocked_on=Some(id);self.host.page.blocking_script=Some(n);}
        let loaded=url.is_ok_and(|url| self.fetch_subresource(ResourceKind::Script {script_id:id},url,mode,events));
        if !loaded {
            self.host.page.script_sources.insert(id,Err("Could not load script".into()));
            if self.host.page.parser_blocked_on==Some(id) {
                self.host.page.parser_blocked_on=None;self.host.page.blocking_script=None;
                self.external_ready(id,n,events);
            } else if !parser && !asynchronous { self.drain_ordered(events); } else if asynchronous {
                self.host.page.async_scripts.remove(&id);self.external_ready(id,n,events);
            }
        }
    }

    fn run_script(&mut self,n: NodeId,source: &str,events: &mut Events) {
        self.set_fuel(self.config.script_ops_budget);
        let Some(js)=&mut self.js else {return};
        let old=self.host.current_script.replace(n);
        if let Some(p) = old { self.host.pinned_nodes.push(p); }
        self.stats.scripts_executed+=1;
        let result=js.eval_with_host(source,&self.url,&mut self.host);
        self.record_ops();
        if let Err(e)=result {self.report_error(e);}
        self.host.current_script=old;
        if old.is_some() { self.host.pinned_nodes.pop(); }
        self.microtasks(events);
        self.after_turn(events);
    }

    fn external_ready(&mut self,id: u64,n: NodeId,events: &mut Events) {
        let Some(result)=self.host.page.script_sources.remove(&id) else {return};
        let doc = self.document;
        self.host.pinned_nodes.push(n);
        let event=match result {
            Ok(source)=>{self.run_script(n,&source,events);"load"}
            Err(error)=>{self.host.console(3,error);self.host.js_errors+=1;"error"}
        };
        if self.document != doc { return; }
        self.fire(Some(n),event,"Event",false,false,Default::default(),events);
        if self.document != doc { return; }
        self.host.pinned_nodes.pop();
    }
    pub(crate) fn script_arrived(&mut self,id: u64,result: Result<DecodedPayload,String>,events: &mut Events) {
        let doc = self.document;
        let source=result.and_then(|payload| match payload {
            DecodedPayload::Bytes {bytes,content_type,headers,final_url,..} => {
                let mime = content_type.as_deref().unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                let nosniff = headers.iter().find(|(k,_)| k.eq_ignore_ascii_case("x-content-type-options"))
                    .is_some_and(|(_,v)| v.split(',').next().unwrap_or("").trim().eq_ignore_ascii_case("nosniff"));
                if matches!(mime.as_str(), "text/html" | "application/xhtml+xml" | "text/css" | "text/csv")
                    || ["image/", "audio/", "video/"].iter().any(|prefix| mime.starts_with(prefix))
                    || (nosniff && !crate::modules_js::is_js_mime(Some(&mime), final_url.scheme())) {
                    return Err(format!("Cannot execute {final_url} as a script (Content-Type: {mime})"));
                }
                Ok(charset::decode_text(&bytes,content_type.as_deref()))
            }
            _=>Err("Invalid script resource".into()),
        });
        self.host.page.script_sources.insert(id,source);
        if self.host.page.parser_blocked_on==Some(id) {
            self.host.page.parser_blocked_on=None;
            if let Some(n)=self.host.page.blocking_script.take() {self.external_ready(id,n,events);}
            if self.document != doc { return; }
            while self.host.page.parser_blocked_on.is_none() {
                let Some(next) = self.host.page.written_scripts.pop_front() else { break };
                self.prepare_script(next,events);
                if self.document != doc { return; }
            }
            if self.host.page.parser_blocked_on.is_some() { return; }
            if let Some(p)=self.host.page.parser.as_mut(){p.script_done();}
            self.resume_parser(events);
        } else if let Some(n)=self.host.page.async_scripts.remove(&id) {self.external_ready(id,n,events);}
        else {
            self.drain_ordered(events);
            if self.document == doc && self.host.page.parser.is_none() { self.drain_defer(events); }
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
                Some(DeferItem::Module { graph_id,.. }) if self.host.modules.is_ready(graph_id) => {
                    self.host.page.ordered_scripts.pop_front();
                    self.run_graph(graph_id,events);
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
            self.fire(Some(node),"error","Event",false,false,Default::default(),events);
            if self.document != doc { return; }
        }
        if self.pending.is_some() || self.document==0 || self.host.ready_state!=ReadyState::Interactive || !self.host.page.defer_queue.is_empty() || self.host.modules.evaluating_defer {return;}
        if !self.host.page.dom_content_loaded {
            self.host.page.dom_content_loaded=true;
            self.fire(Some(self.host.page.doc),"DOMContentLoaded","Event",true,false,Default::default(),events);
        }
        if self.document != doc || self.pending.is_some() { return; }
        if self.outstanding==0 && self.host.page.ordered_scripts.is_empty() && !self.host.modules.has_script_loads() {
            // This transition also latches window.load for this document:
            // later resource completions no longer enter the Interactive arm.
            self.host.ready_state=ReadyState::Complete;
            self.fire(Some(self.host.page.doc),"readystatechange","Event",false,false,Default::default(),events);
            if self.document != doc || self.pending.is_some() { return; }
            self.fire(None,"load","Event",false,false,Default::default(),events);
            if self.document == doc && self.pending.is_none() && std::mem::take(&mut self.popstate_after_load) {
                let state = self.history.current().and_then(|e|e.state_json.clone());
                self.fire_popstate(state.as_deref(),events);
            }
        }
    }

    pub(crate) fn after_turn(&mut self,events: &mut Events) {
        const MAX_HOST_ACTIONS_PER_TURN: usize = 128;
        if self.in_after_turn { return; }
        self.custom_element_checkpoint(events);
        self.in_after_turn = true;
        let doc = self.document;
        let mut scripts = 0;
        let mut actions = 0;
        while self.document == doc {
            self.host.reconcile_dom();
            let Some(first) = self.host.actions.first() else { break };
            if matches!(first,HostAction::RunDynamicScript(_)) { scripts += 1; }
            actions += 1;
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
                HostAction::Resource(kind,url)=>{self.fetch_subresource(kind,url,RequestMode::NoCors,events);}
                HostAction::RunDynamicScript(script)=>self.prepare_script(script,events),
                HostAction::JsFetch(job) => self.submit_js_fetch(job, events),
                HostAction::ModuleFetch { url_id, url, credentials, blocks_load } => self.submit_module_fetch(url_id,url,credentials,blocks_load,events),
                HostAction::ModuleAdvance => self.advance_module_graphs(events),
                HostAction::ModuleDeferContinue => self.drain_defer(events),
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
    }
}
