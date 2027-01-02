#![forbid(unsafe_code)]

use super::*;
use crate::timers::AsyncScript;

impl PageSession {
    /// Moves every document's module graphs on: the page's, and those of its frames that have any.
    pub(crate) fn advance_module_graphs(&mut self, events: &mut Events) {
        let page = self.host.page.doc;
        let docs: Vec<NodeId> = self.host.module_maps()
            .filter(|(doc, m)| *doc == page || !m.graphs.is_empty()).map(|(doc, _)| doc).collect();
        let nav = self.nav_id;
        for doc in docs {
            if self.nav_id != nav { break; }
            self.advance_doc_modules(doc, events);
        }
    }

    pub(super) fn advance_doc_modules(&mut self, doc: NodeId, events: &mut Events) {
        let nav = self.nav_id;
        for fetch in self.update_module_graphs(doc, events) {
            if self.nav_id != nav { break; }
            self.submit_module_fetch(fetch.id, fetch.url, fetch.credentials, fetch.blocks_load, None, events);
        }
    }

    /// Reserves the `missing` modules of graph `id`, each once even when several roots share a
    /// frontier. They are submitted after the walk, so immediate worker failures cannot reenter it.
    fn reserve_modules(&mut self, doc: NodeId, id: u64, missing: Vec<(ModuleKey, Url, ModuleId)>, fetches: &mut Vec<ModuleFetch>) {
        for (key, url, importer) in missing {
            let url_id = self.host.fresh_id();
            let Some(mods) = doc_mods!(self.host, doc) else { return };
            let Some(graph) = mods.graphs.get(&id) else { return };
            let (credentials, blocks_load) = (graph.credentials, graph.target.node().is_some());
            if mods.reserve(&key, url_id) {
                mods.graph_by_fetch.insert(url_id, (id, importer));
                fetches.push(ModuleFetch { id: url_id, url, credentials, blocks_load });
            }
        }
    }

    /// Moves the graphs on with what arrived. A graph follows each of its modules once as it
    /// comes, and is walked as a whole when the last one is in.
    fn update_module_graphs(&mut self, doc: NodeId, events: &mut Events) -> Vec<ModuleFetch> {
        let mut fetches = Vec::new();
        let Some(mods) = doc_mods!(self.host, doc) else { return fetches };
        if mods.advancing {
            mods.advance_again = true;
            return fetches;
        }
        mods.advancing = true;
        let nav = self.nav_id;
        loop {
            // A frame that navigated away took its map, and the fetches reserved in it, along.
            let Some(mods) = doc_mods!(self.host, doc) else { return Vec::new() };
            mods.advance_again = false;
            for key in std::mem::take(&mut mods.arrived) {
                let Some(mods) = doc_mods!(self.host, doc) else { return Vec::new() };
                let waiting: Vec<_> = mods.graphs.iter_mut().filter_map(|(&id, g)| g.waits_for.remove(&key).then_some(id)).collect();
                for id in waiting {
                    let Some(mods) = doc_mods!(self.host, doc) else { return Vec::new() };
                    let missing = mods.graphs.get_mut(&id).map(|g| g.follow(&key, &mods.entries)).unwrap_or_default();
                    self.reserve_modules(doc, id, missing, &mut fetches);
                }
            }
            let Some(mods) = doc_mods!(self.host, doc) else { return Vec::new() };
            let ids: Vec<_> = mods.graphs.keys().copied().collect();
            for id in ids {
                if self.nav_id != nav { return Vec::new(); }
                let Some(mods) = doc_mods!(self.host, doc) else { return Vec::new() };
                let Some(graph) = mods.graphs.get(&id) else { continue };
                if graph.ready_to_run { continue; }
                let target = graph.target;
                let state = match &graph.error {
                    Some(e) => Err(e.clone()),
                    None if !graph.waits_for.is_empty() => continue,
                    None => mods.inspect(&graph.root_url),
                };
                let error = match state {
                    Ok(GraphState::Loading { seen, waits_for, missing }) => {
                        let graph = mods.graphs.get_mut(&id).unwrap();
                        (graph.seen, graph.waits_for) = (seen, waits_for);
                        self.reserve_modules(doc, id, missing, &mut fetches);
                        continue;
                    }
                    Ok(GraphState::Ready(edges)) => {
                        let js = self.js.as_mut().unwrap();
                        for (parent, i, child) in edges { js.set_module_dependency(parent, i, child); }
                        None
                    }
                    Err(e) => Some(e),
                };
                let Some(graph) = doc_mods!(self.host, doc).and_then(|m| m.graphs.get_mut(&id)) else { continue };
                graph.ready_to_run = true;
                graph.error = error;
                match target {
                    GraphTarget::DeferredScript { .. } | GraphTarget::OrderedScript { .. } => {}
                    GraphTarget::Worker => self.run_graph(id, events),
                    GraphTarget::AsyncScript { .. } | GraphTarget::DynamicImport { .. } => self.run_async_script(AsyncScript::Module(id), events),
                }
            }
            if self.nav_id != nav { return Vec::new(); }
            self.drain_ordered(events);
            if self.nav_id != nav { return Vec::new(); }
            if doc == self.host.page.doc { self.drain_defer(events); } else { self.frame_module_progress(doc, events); }
            if self.nav_id != nav { return Vec::new(); }
            match doc_mods!(self.host, doc) {
                Some(mods) if mods.advance_again => {}
                Some(mods) => { mods.advancing = false; break; }
                None => return Vec::new(),
            }
        }
        fetches
    }

    pub(crate) fn run_deferred_module(&mut self, id: u64, node: NodeId, events: &mut Events) -> bool {
        let Some(doc) = self.host.modules_doc(|m| m.graphs.contains_key(&id)) else { return true };
        let mods = doc_mods!(self.host, doc).expect("the graph's document");
        debug_assert_eq!(mods.graphs[&id].target.node(), Some(node));
        mods.evaluating_defer = true;
        self.run_graph(id, events);
        doc_mods!(self.host, doc).is_none_or(|m| !m.evaluating_defer)
    }

    /// A frame document's module script ran, settled or failed: once its parser is done, its
    /// remaining deferred scripts, then `DOMContentLoaded` and `load`, may go on.
    pub(crate) fn frame_module_progress(&mut self, doc: NodeId, events: &mut Events) {
        let Some(iframe) = self.host.frames.frame_of_doc(doc) else { return };
        let Some(load_id) = self.host.frames.by_iframe.get(&iframe).filter(|f| f.parser.is_none()).map(|f| f.load_id) else { return };
        self.finish_frame_load(iframe, load_id, self.document, events);
    }

    /// Makes `to`'s realm (`None` = the page's) the running one and returns the one before.
    fn module_realm(&mut self, to: Option<NodeId>) -> Option<NodeId> {
        let js = self.js.as_mut()?;
        js.with_context(Some(&mut self.host), |cx| {
            with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, to)))
        }).ok().flatten()
    }

    pub(crate) fn run_graph(&mut self, id: u64, events: &mut Events) {
        let Some(doc) = self.host.modules_doc(|m| m.graphs.contains_key(&id)) else { return };
        // HTML "execute the script element": a script moved out of its
        // preparation-time document neither runs nor fires `load` or `error`.
        let target = doc_mods!(self.host, doc).and_then(|m| m.graphs.get(&id)).map(|g| g.target);
        if let Some(node) = target.and_then(GraphTarget::node) { self.host.page.render_scripts.remove(&node); }
        if target.and_then(GraphTarget::node).is_some_and(|n| self.host.owner_document(n) != doc) {
            if let Some(mods) = doc_mods!(self.host, doc) {
                mods.graphs.remove(&id);
                if matches!(target, Some(GraphTarget::DeferredScript { .. })) { mods.evaluating_defer = false; }
            }
            if doc != self.host.page.doc { self.host.actions.push(HostAction::ModuleFrameProgress(doc)); }
            self.after_turn(events);
            return;
        }
        let frame = if doc == self.host.page.doc { None } else { self.host.frames.frame_of_doc(doc) };
        self.set_fuel(self.config.script_ops_budget);
        if let Some(js) = &mut self.js { install_import_hook(js); }
        // A frame document's module links and runs in the frame's realm, and so do the
        // reactions its evaluation queues right away.
        let prev = frame.map(|iframe| self.module_realm(Some(iframe)));
        // Dynamic imports run without a script element. For an element, writes
        // stay non-destructive through cleanup, not through later promise jobs.
        let element = target.and_then(GraphTarget::node).is_some();
        if element { self.host.enter_external_or_module_script(doc); }
        // Keep the graph (including its promise capability or DOM node) rooted
        // through Link, namespace creation and Evaluate, all of which may fail.
        let mods = doc_mods!(self.host, doc).expect("the graph's document");
        let graph = &mods.graphs[&id];
        let target = graph.target;
        let result = if let Some(e) = graph.error.clone() { Err(e) } else {
            let Some(ModuleEntry::Ready { id: root, .. }) = mods.entries.get(&graph.root_url) else { unreachable!() };
            let root = *root;
            let root_url = mods.url_by_module.get(&root).map(ToString::to_string);
            let js = self.js.as_mut().unwrap();
            (|| -> JsResult<()> {
                js.link_module(root, Some(&mut self.host))?;
                match target {
                    GraphTarget::DynamicImport { cap } => {
                        let ns = js.module_namespace(root)?;
                        if let Some(mods) = doc_mods!(self.host, doc) { mods.dynamic_waiters.insert(id, (cap, ns)); }
                    }
                    script => {
                        if let Some(mods) = doc_mods!(self.host, doc) { mods.script_waiters.insert(id, script); }
                        self.stats.scripts_executed += 1;
                    }
                }
                let evaluation = js.evaluate_module(root, Some(&mut self.host));
                self.stats.js_ops = self.stats.js_ops.saturating_add(js.last_ops_used());
                let promise = evaluation?;
                let (yes, no) = js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, host| {
                    let cb = *host.modules.settled_cb.get_or_insert_with(|| crate::frames::shared_native(vm, "", 1, settled));
                    let waiter = JsValue::number(id as f64);
                    Ok((bound(vm, cb, vec![waiter, JsValue::FALSE]), bound(vm, cb, vec![waiter, JsValue::TRUE])))
                }))?;
                js.observe_promise(promise, yes, no);
                Ok(())
            })().map_err(|e| LoadError::Exception(e, root_url))
        };
        let failed = result.is_err();
        if let Err(error) = result { self.fail_graph(doc, id, target, error, events); }
        else if let Some(mods) = doc_mods!(self.host, doc) { mods.graphs.remove(&id); }
        self.microtasks(events);
        if element { self.host.leave_external_or_module_script(doc); }
        if let Some(prev) = prev { self.module_realm(prev); }
        // A failed frame module script settles nothing: its document moves on from here.
        if failed && frame.is_some() && target.node().is_some() { self.host.actions.push(HostAction::ModuleFrameProgress(doc)); }
        self.after_turn(events);
    }

    fn fail_graph(&mut self, doc: NodeId, id: u64, target: GraphTarget, error: LoadError, events: &mut Events) {
        if let Some(mods) = doc_mods!(self.host, doc) {
            mods.dynamic_waiters.remove(&id);
            mods.script_waiters.remove(&id);
        }
        // Loading or linking failed. Evaluation failures instead come from the module promise.
        if matches!(target, GraphTarget::Worker) {
            self.host.modules.graphs.remove(&id);
            self.config.worker_scope.as_ref().expect("worker graph").fail_startup();
            return;
        }
        let (is_js_err, err_url) = match &error {
            LoadError::Exception(_, u) => (true, u.clone()),
            LoadError::Message(_) => (false, None),
        };
        let js = self.js.as_mut().unwrap();
        let result = js.with_context(Some(&mut self.host), |cx| {
            let e = error.exception(cx.vm);
            cx.with_temp_roots(|cx| {
                if let JsException::Thrown(v) = e { cx.root(v); }
                if let GraphTarget::DynamicImport { cap } = target {
                    cap.root(cx);
                    let rejection = match e {
                        JsException::BudgetExceeded => cx.vm.type_error("Module execution budget exceeded"),
                        other => other,
                    };
                    cap.settle(cx, Err(rejection))?;
                }
                match e {
                    JsException::Thrown(_) if matches!(target, GraphTarget::DynamicImport { .. }) => Ok(()),
                    JsException::Thrown(v) if is_js_err => {
                        let url = match err_url.as_deref() {
                            Some(u) => u.to_owned(),
                            None => with_host(cx, |_, h| Ok(if doc == h.page.doc { h.page.url.to_string() } else { h.document_url(doc).to_string() }))?,
                        };
                        crate::events_extra::report_exception_at(cx, v, &url, 1, 1)
                    }
                    JsException::Thrown(v) => report_throw(cx, v),
                    other => Err(other),
                }
            })
        });
        if let Err(e) = result { self.report_error(e); }
        if let Some(mods) = doc_mods!(self.host, doc) {
            mods.graphs.remove(&id);
            if matches!(target, GraphTarget::DeferredScript { .. }) { mods.evaluating_defer = false; }
        }
        if let Some(node) = target.node() {
            if !is_js_err {
                self.fire(Some(node), "error", "Event", false, false, Default::default(), events);
            } else if target.is_external() {
                self.fire(Some(node), "load", "Event", false, false, Default::default(), events);
            }
        }
    }

    pub(crate) fn cancel_module_loads(&mut self) {
        let mods = &mut self.host.modules;
        mods.url_by_fetch.clear();
        mods.integrity_by_fetch.clear();
        mods.graph_by_fetch.clear();
        mods.arrived.clear();
        mods.entries.retain(|_, entry| !matches!(entry, ModuleEntry::Fetching));
        mods.script_waiters.clear();
        mods.evaluating_defer = false;
        mods.draining_defer = false;
        mods.advancing = false;
        mods.advance_again = false;
        self.host.page.ordered_scripts.retain(|item| matches!(item, DeferItem::Classic { .. }));
        self.host.page.defer_queue.retain(|item| matches!(item, DeferItem::Classic { .. }));
        self.host.actions.retain(|a| !matches!(a, HostAction::ModuleFetch { .. } | HostAction::ModuleAdvance
            | HostAction::ModuleDeferContinue | HostAction::ModuleFrameProgress(_)));
        if mods.graphs.is_empty() && mods.dynamic_waiters.is_empty() { return; }
        self.reject_imports(|host| {
            let mods = &mut host.modules;
            let mut caps = BTreeMap::new();
            for (id, graph) in std::mem::take(&mut mods.graphs) {
                if let GraphTarget::DynamicImport { cap } = graph.target { caps.insert(id, cap); }
            }
            caps.extend(mods.dynamic_waiters.drain().map(|(id, (cap, _))| (id, cap)));
            caps.into_values().collect()
        });
    }

    /// A canceled navigation took the module requests of `iframe`'s document along: nothing waits
    /// for them any more, and its `import()` calls still on their way reject.
    pub(crate) fn cancel_frame_modules(&mut self, iframe: NodeId) {
        self.reject_imports(|host| host.frames.by_iframe.get_mut(&iframe).map(|f| f.modules.drop_loads()).unwrap_or_default());
    }

    /// Rejects the `import()` calls that `take` takes out of their module map.
    fn reject_imports(&mut self, take: impl FnOnce(&mut WebHost) -> Vec<Capability>) {
        let Some(js) = &mut self.js else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            let caps = with_host(cx, |_, host| Ok(take(host)))?;
            if caps.is_empty() { return Ok(()); }
            // All capabilities remain rooted while previous rejections settle.
            for cap in &caps { cap.root(cx); }
            let error = cx.vm.type_error("Module load canceled");
            if let JsException::Thrown(v) = error { cx.root(v); }
            let r = caps.iter().try_for_each(|cap| cap.settle(cx, Err(error)).map(|_| ()));
            cx.root_reset(mark);
            r
        });
        if let Err(e) = result { self.report_error(e); }
    }
}

/// `s` as a JavaScript string literal that is JSON too.
pub(crate) fn js_str_lit(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0'..=' ' | '\u{2028}' | '\u{2029}' if c != ' ' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
