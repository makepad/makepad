#![forbid(unsafe_code)]

use super::*;

impl PageSession {
    pub(crate) fn advance_module_graphs(&mut self, events: &mut Events) {
        let nav = self.nav_id;
        for fetch in self.update_module_graphs(events) {
            if self.nav_id != nav { break; }
            self.submit_module_fetch(fetch.id, fetch.url, fetch.credentials, fetch.blocks_load, None, events);
        }
    }

    /// Reserve each missing URL once, even when several roots share a frontier.
    /// Submit after the walk so immediate worker failures cannot reenter it.
    pub(super) fn update_module_graphs(&mut self, events: &mut Events) -> Vec<ModuleFetch> {
        let mut fetches = Vec::new();
        if self.host.modules.advancing {
            self.host.modules.advance_again = true;
            return fetches;
        }
        self.host.modules.advancing = true;
        let nav = self.nav_id;
        loop {
            self.host.modules.advance_again = false;
            let ids: Vec<_> = self.host.modules.graphs.keys().copied().collect();
            for id in ids {
                if self.nav_id != nav { return Vec::new(); }
                let mods = &self.host.modules;
                let Some(graph) = mods.graphs.get(&id) else { continue };
                if graph.ready_to_run { continue; }
                let credentials = graph.credentials;
                let target = graph.target;
                let blocks_load = target.node().is_some();
                let state = match &graph.error {
                    Some(e) => Err(e.clone()),
                    None => mods.inspect(&graph.root_url, self.config.max_module_graph_depth),
                };
                let error = match state {
                    Ok(GraphState::Loading(missing)) => {
                        if missing.len() <= self.config.max_modules_per_document.saturating_sub(mods.entries.len()) {
                            for (key, url) in missing {
                                let url_id = self.host.fresh_id();
                                if self.host.modules.reserve(&key, url_id, self.config.max_modules_per_document) == Ok(true) {
                                    fetches.push(ModuleFetch { id: url_id, url, credentials, blocks_load });
                                }
                            }
                            continue;
                        }
                        Some(LoadError::Message("Document module count limit exceeded".into()))
                    }
                    Ok(GraphState::Ready(edges)) => {
                        let js = self.js.as_mut().unwrap();
                        for (parent, i, child) in edges { js.set_module_dependency(parent, i, child); }
                        None
                    }
                    Err(e) => Some(e),
                };
                let graph = self.host.modules.graphs.get_mut(&id).unwrap();
                graph.ready_to_run = true;
                graph.error = error;
                if !matches!(target, GraphTarget::DeferredScript { .. } | GraphTarget::OrderedScript { .. }) { self.run_graph(id, events); }
            }
            if self.nav_id != nav { return Vec::new(); }
            self.drain_ordered(events);
            if self.nav_id != nav { return Vec::new(); }
            self.drain_defer(events);
            if self.nav_id != nav { return Vec::new(); }
            if !self.host.modules.advance_again { break; }
        }
        self.host.modules.advancing = false;
        fetches
    }

    pub(crate) fn run_deferred_module(&mut self, id: u64, node: NodeId, events: &mut Events) -> bool {
        debug_assert_eq!(self.host.modules.graphs[&id].target.node(), Some(node));
        self.host.modules.evaluating_defer = true;
        self.run_graph(id, events);
        !self.host.modules.evaluating_defer
    }

    pub(crate) fn run_graph(&mut self, id: u64, events: &mut Events) {
        self.set_fuel(self.config.script_ops_budget);
        // Keep the graph (including its promise capability or DOM node) rooted
        // through Link, namespace creation and Evaluate, all of which may fail.
        let graph = &self.host.modules.graphs[&id];
        let target = graph.target;
        let result = if let Some(e) = graph.error.clone() { Err(e) } else {
            let Some(ModuleEntry::Ready { id: root, .. }) = self.host.modules.entries.get(&graph.root_url) else { unreachable!() };
            let root = *root;
            let root_url = self.host.modules.url_by_module.get(&root).map(ToString::to_string);
            let js = self.js.as_mut().unwrap();
            (|| -> JsResult<()> {
                if let Err(e) = js.link_module(root, Some(&mut self.host)) {
                    if let (JsException::Thrown(val), Some(u)) = (e, root_url.as_deref()) {
                        let _ = js.with_context(None, |cx| {
                            if let Some(obj) = val.as_obj() {
                                let key = cx.vm.atoms.intern("message");
                                if let Ok(cur) = cx.get_v(val, key) {
                                    if let Ok(msg) = cx.to_string(cur) {
                                        if !msg.contains(u) {
                                            let tagged = cx.vm.new_string(&format!("{msg} ({u})"));
                                            field(cx.vm, obj, "message", tagged);
                                        }
                                    }
                                }
                            }
                            Ok(())
                        });
                    }
                    return Err(e);
                }
                match target {
                    GraphTarget::DynamicImport { cap } => {
                        let ns = js.module_namespace(root)?;
                        self.host.modules.dynamic_waiters.insert(id, (cap, ns));
                    }
                    GraphTarget::AsyncScript { node, external }
                    | GraphTarget::OrderedScript { node, external }
                    | GraphTarget::DeferredScript { node, external } => {
                        self.host.modules.script_waiters.insert(id, (node, matches!(target, GraphTarget::DeferredScript { .. }), external));
                        self.stats.scripts_executed += 1;
                    }
                }
                let evaluation = js.evaluate_module(root, Some(&mut self.host));
                self.stats.js_ops = self.stats.js_ops.saturating_add(js.last_ops_used());
                let promise = evaluation?;
                let (yes, no) = js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, host| {
                    let cb = *host.modules.settled_cb.get_or_insert_with(|| vm.new_native_fn("", 1, settled, false));
                    let waiter = JsValue::number(id as f64);
                    Ok((bound(vm, cb, vec![waiter, JsValue::FALSE]), bound(vm, cb, vec![waiter, JsValue::TRUE])))
                }))?;
                js.observe_promise(promise, yes, no);
                Ok(())
            })().map_err(|e| LoadError::Exception(e, root_url))
        };
        if let Err(error) = result { self.fail_graph(id, target, error, events); }
        else { self.host.modules.graphs.remove(&id); }
        self.microtasks(events);
        self.after_turn(events);
    }

    fn fail_graph(&mut self, id: u64, target: GraphTarget, error: LoadError, events: &mut Events) {
        self.host.modules.dynamic_waiters.remove(&id);
        self.host.modules.script_waiters.remove(&id);
        let (is_js_err, err_url) = match &error {
            LoadError::Exception(_, u) => (true, u.clone()),
            LoadError::Message(_) => (false, None),
        };
        let js = self.js.as_mut().unwrap();
        let result = js.with_context(Some(&mut self.host), |cx| {
            let e = error.exception(cx.vm);
            let mark = cx.root_mark();
            if let JsException::Thrown(v) = e { cx.root(v); }
            let reported = (|| {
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
                            None => with_host(cx, |_, h| Ok(h.page.url.to_string()))?,
                        };
                        crate::events_extra::report_exception_at(cx, v, &url, 1, 1)
                    }
                    JsException::Thrown(v) => report_throw(cx, v),
                    other => Err(other),
                }
            })();
            cx.root_reset(mark);
            reported
        });
        if let Err(e) = result { self.report_error(e); }
        self.host.modules.graphs.remove(&id);
        if matches!(target, GraphTarget::DeferredScript { .. }) { self.host.modules.evaluating_defer = false; }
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
        mods.entries.retain(|_, entry| !matches!(entry, ModuleEntry::Fetching));
        mods.script_waiters.clear();
        mods.evaluating_defer = false;
        mods.draining_defer = false;
        mods.advancing = false;
        mods.advance_again = false;
        self.host.page.ordered_scripts.retain(|item| matches!(item, DeferItem::Classic { .. }));
        self.host.page.defer_queue.retain(|item| matches!(item, DeferItem::Classic { .. }));
        self.host.actions.retain(|a| !matches!(a, HostAction::ModuleFetch { .. } | HostAction::ModuleAdvance | HostAction::ModuleDeferContinue));
        if mods.graphs.is_empty() && mods.dynamic_waiters.is_empty() { return; }
        let Some(js) = &mut self.js else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            let caps = with_host(cx, |_, host| {
                let mods = &mut host.modules;
                let mut caps = BTreeMap::new();
                for (id, graph) in std::mem::take(&mut mods.graphs) {
                    if let GraphTarget::DynamicImport { cap } = graph.target { caps.insert(id, cap); }
                }
                caps.extend(mods.dynamic_waiters.drain().map(|(id, (cap, _))| (id, cap)));
                // All capabilities remain rooted while previous rejections settle.
                Ok(caps)
            })?;
            let error = cx.vm.type_error("Module load canceled");
            if let JsException::Thrown(v) = error { cx.root(v); }
            for cap in caps.values() { cap.root(cx); }
            let r = caps.values().try_for_each(|cap| cap.settle(cx, Err(error)).map(|_| ()));
            cx.root_reset(mark);
            r
        });
        if let Err(e) = result { self.report_error(e); }
    }
}

pub(super) fn js_str_lit(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
