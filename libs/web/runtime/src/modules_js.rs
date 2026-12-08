#![forbid(unsafe_code)]
//! The document owns URL resolution, fetches and HTML scheduling. The realm owns
//! module records, including the live bindings and the evaluation promise.
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::Capability;
use crate::import_map::ImportMap;
use crate::js_host::{arg, field, report_throw, with_host, HostAction};
use crate::session::{Events, PageSession};
use crate::{DecodedPayload, FetchId, FetchJob, ResourceKind};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ModuleHooks, ModuleId, ModuleType, ObjId, ObjectKind};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_net::{CredentialsMode, RedirectMode, RequestMode, Url};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Copy)]
pub(crate) enum DeferItem {
    Classic { script_id: u64, node: NodeId },
    Module { graph_id: u64, node: NodeId },
}

impl DeferItem {
    pub fn node(&self) -> &NodeId {
        match self { Self::Classic { node, .. } | Self::Module { node, .. } => node }
    }
}

#[derive(Clone)]
enum LoadError {
    Message(String),
    Exception(JsException, Option<String>),
}

impl LoadError {
    fn exception(&self, vm: &mut Vm) -> JsException {
        match self {
            Self::Message(msg) => vm.type_error(msg),
            Self::Exception(e, _) => *e,
        }
    }

    fn trace(&self, tr: &mut GcTracer) {
        if let Self::Exception(JsException::Thrown(v), _) = self { tr.mark_value(*v); }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RuntimeModuleKind {
    JavaScript,
    Json,
    Text,
    Bytes,
    Css,
}

impl From<ModuleType> for RuntimeModuleKind {
    fn from(k: ModuleType) -> Self {
        match k {
            ModuleType::JavaScript => Self::JavaScript,
            ModuleType::Json => Self::Json,
            ModuleType::Text => Self::Text,
            ModuleType::Bytes => Self::Bytes,
        }
    }
}

impl RuntimeModuleKind {
    fn of_attribute(v: &str) -> Option<Self> {
        if v == "css" { Some(Self::Css) } else { ModuleType::of_attribute(v).map(Self::from) }
    }
}

// A fetched URL may literally end in "#inline-module-1". Its response must
// never alias an inline script with that diagnostic URL.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum ModuleKey {
    Inline(String),
    External(String, RuntimeModuleKind),
}

impl ModuleKey {
    fn kind(&self) -> RuntimeModuleKind {
        match self {
            Self::Inline(_) => RuntimeModuleKind::JavaScript,
            Self::External(_, kind) => *kind,
        }
    }
}

enum ModuleEntry {
    Fetching,
    Ready { id: ModuleId, dep_urls: Vec<(ModuleKey, Url)> },
    Failed(LoadError),
}

#[derive(Clone, Copy)]
enum GraphTarget {
    DeferredScript { node: NodeId, external: bool },
    AsyncScript { node: NodeId, external: bool },
    OrderedScript { node: NodeId, external: bool },
    DynamicImport { cap: Capability },
}

impl GraphTarget {
    fn node(self) -> Option<NodeId> {
        match self {
            Self::AsyncScript { node, .. } | Self::OrderedScript { node, .. } | Self::DeferredScript { node, .. } => Some(node),
            Self::DynamicImport { .. } => None,
        }
    }

    fn is_external(self) -> bool {
        match self {
            Self::AsyncScript { external, .. }
            | Self::OrderedScript { external, .. }
            | Self::DeferredScript { external, .. } => external,
            Self::DynamicImport { .. } => false,
        }
    }
}

struct PendingGraph {
    root_url: ModuleKey,
    target: GraphTarget,
    credentials: CredentialsMode,
    ready_to_run: bool,
    error: Option<LoadError>,
}

#[derive(Default)]
pub(crate) struct DocumentModules {
    import_map: ImportMap,
    resolved_specifiers: HashSet<String>,
    entries: HashMap<ModuleKey, ModuleEntry>,
    url_by_fetch: HashMap<u64, ModuleKey>,
    integrity_by_fetch: HashMap<u64, String>,
    url_by_module: HashMap<ModuleId, Url>,
    graphs: BTreeMap<u64, PendingGraph>,
    pub evaluating_defer: bool,
    pub draining_defer: bool,
    advancing: bool,
    advance_again: bool,
    resolve_cb: Option<ObjId>,
    settled_cb: Option<ObjId>,
    dynamic_waiters: HashMap<u64, (Capability, ObjId)>,
    script_waiters: HashMap<u64, (NodeId, bool, bool)>,
}

impl DocumentModules {
    pub fn trace(&self, tr: &mut GcTracer) {
        for target in [self.resolve_cb, self.settled_cb].into_iter().flatten() { tr.mark_obj(target); }
        for g in self.graphs.values() {
            if let GraphTarget::DynamicImport { cap } = g.target { cap.trace(tr); }
            if let Some(e) = &g.error { e.trace(tr); }
        }
        for &(cap, ns) in self.dynamic_waiters.values() { cap.trace(tr); tr.mark_obj(ns); }
        for e in self.entries.values() {
            if let ModuleEntry::Failed(error) = e { error.trace(tr); }
        }
    }

    pub fn pin_nodes(&self, pin: &mut impl FnMut(NodeId)) {
        for graph in self.graphs.values() { if let Some(n) = graph.target.node() { pin(n); } }
        for &(n, _, _) in self.script_waiters.values() { pin(n); }
    }

    pub fn is_ready(&self, id: u64) -> bool {
        self.graphs.get(&id).is_some_and(|g| g.ready_to_run)
    }

    pub fn has_script_loads(&self) -> bool {
        !self.script_waiters.is_empty() || self.graphs.values().any(|g| g.target.node().is_some())
    }

    fn resolve(&mut self, spec: &str, base: &Url) -> Result<Url, String> {
        self.import_map.resolve(spec, base, Some(&mut self.resolved_specifiers))
    }

    /// Merges an inline `<script type="importmap">` into the document's map.
    pub(crate) fn parse_import_map_node(&mut self, dom: &Dom, base: &Url, node: NodeId) -> Result<Vec<String>, String> {
        if dom.has_attr(node, "src") { return Err("Import maps must be inline".into()); }
        self.import_map.parse_and_merge(&dom.text_content(node), base, &self.resolved_specifiers)
    }

    fn reserve(&mut self, key: &ModuleKey, id: u64, limit: usize) -> Result<bool, String> {
        if self.entries.contains_key(key) { return Ok(false); }
        if self.entries.len() >= limit { return Err("Document module count limit exceeded".into()); }
        self.entries.insert(key.to_owned(), ModuleEntry::Fetching);
        self.url_by_fetch.insert(id, key.to_owned());
        Ok(true)
    }
}

fn bound(vm: &mut Vm, target: ObjId, args: Vec<JsValue>) -> ObjId {
    vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::BoundFn {
        target, bound_this: JsValue::UNDEFINED, bound_args: args,
    })
}

pub(crate) fn module_hooks() -> ModuleHooks {
    ModuleHooks { init_import_meta, dynamic_import }
}

fn resolve_meta(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mid = ModuleId(args[0].as_number().unwrap() as u32);
    let spec = cx.to_string(arg(args, 1))?;
    with_host(cx, |vm, host| {
        let base = host.modules.url_by_module[&mid].clone();
        let url = host.modules.resolve(&spec, &base).map_err(|s| vm.type_error(&s))?;
        Ok(vm.new_string(&url.to_string()))
    })
}

fn init_import_meta(cx: &mut JsContext, mid: ModuleId, meta: ObjId) -> JsResult<()> {
    with_host(cx, |vm, host| {
        let url = vm.new_string(&host.modules.url_by_module[&mid].to_string());
        field(vm, meta, "url", url);
        let cb = *host.modules.resolve_cb.get_or_insert_with(|| vm.new_native_fn("resolve", 1, resolve_meta, false));
        let resolve = bound(vm, cb, vec![JsValue::number(mid.0 as f64)]);
        field(vm, meta, "resolve", JsValue::from_obj(resolve));
        Ok(())
    })
}

fn dynamic_import(cx: &mut JsContext, referrer: Option<ModuleId>, spec: &str) -> JsResult<ObjId> {
    typed_dynamic_import(cx, referrer, spec, ModuleType::JavaScript)
}

pub(crate) fn typed_dynamic_import(cx: &mut JsContext, referrer: Option<ModuleId>, spec: &str, kind: ModuleType) -> JsResult<ObjId> {
    let url = with_host(cx, |vm, h| {
        let base = referrer.and_then(|m| h.modules.url_by_module.get(&m)).unwrap_or(&h.page.base).clone();
        h.modules.resolve(spec, &base).map_err(|e| vm.type_error(&e))
    })?;
    // The capability stays alive through its graph; drop the temporary roots.
    let mark = cx.root_mark();
    let cap = Capability::new(cx);
    cx.root_reset(mark);
    let cap = cap?;
    let key = ModuleKey::External(url.to_string(), RuntimeModuleKind::from(kind));
    // A module whose fetch already failed rejects at once, with no host turn.
    let failed = with_host(cx, |vm, h| Ok(match h.modules.entries.get(&key) {
        Some(ModuleEntry::Failed(e)) => Some(e.exception(vm)),
        _ => None,
    }))?;
    if let Some(e) = failed {
        cap.root(cx);
        cap.settle(cx, Err(e))?;
        return Ok(cap.promise());
    }
    with_host(cx, |vm, h| {
        let graph_id = h.fresh_id();
        let credentials = CredentialsMode::SameOrigin;
        let submitted = h.modules.reserve(&key, graph_id, h.config.max_modules_per_document)
            .map_err(|e| vm.type_error(&e))?;
        h.modules.graphs.insert(graph_id, PendingGraph {
            root_url: key, target: GraphTarget::DynamicImport { cap }, credentials, ready_to_run: false, error: None,
        });
        let blob = if url.scheme() == "blob" {
            h.blob_urls.get(url.to_string().split('#').next().unwrap()).cloned()
        } else { None };
        let action = if submitted {
            HostAction::ModuleFetch { url_id: graph_id, url, credentials, blocks_load: false, blob }
        } else { HostAction::ModuleAdvance };
        h.actions.push(action);
        Ok(cap.promise())
    })
}

fn settled(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = args[0].as_number().unwrap() as u64;
    let rejected = args[1].as_bool().unwrap();
    let value = arg(args, 2);
    if let Some((cap, ns)) = with_host(cx, |_, h| Ok(h.modules.dynamic_waiters.remove(&id)))? {
        cap.root(cx);
        let result = if rejected { Err(JsException::Thrown(value)) } else { Ok(JsValue::from_obj(ns)) };
        // A rejection nobody handles is reported as `unhandledrejection`.
        cap.settle(cx, result)?;
    } else if let Some((target, load_event)) = with_host(cx, |vm, h| {
        let Some((node, deferred, external)) = h.modules.script_waiters.remove(&id) else { return Ok(None) };
        if deferred {
            h.modules.evaluating_defer = false;
            h.actions.push(HostAction::ModuleDeferContinue);
        }
        let target = h.wrap_node(vm, node);
        let load_event = external.then(|| h.new_event(vm, "Event", LiveEvent::new("load", false, false, JsValue::NULL)).1);
        Ok(Some((target, load_event)))
    })? {
        cx.root(target);
        if let Some(ev) = load_event { cx.root(ev); }
        if rejected {
            let url = with_host(cx, |_, h| Ok(h.page.url.to_string()))?;
            crate::events_extra::report_exception_at(cx, value, &url, 1, 1)?;
        }
        if let Some(ev) = load_event {
            dispatch(cx, target, ev)?;
        }
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn is_js_mime(content_type: Option<&str>, _scheme: &str) -> bool {
    content_type
        .and_then(makepad_web_net::MimeType::parse)
        .is_some_and(|m| m.is_javascript())
}

pub(crate) fn is_json_mime(content_type: Option<&str>) -> bool {
    content_type
        .and_then(makepad_web_net::MimeType::parse)
        .is_some_and(|m| m.is_json())
}

pub(crate) fn javascript_mime(essence: &str) -> bool {
    !essence.contains(';')
        && makepad_web_net::MimeType::parse(essence).is_some_and(|m| m.is_javascript())
}

impl PageSession {
    pub(crate) fn parse_import_map_script(&mut self, node: NodeId, events: &mut Events) {
        let page = &self.host.page;
        let result = self.host.modules.parse_import_map_node(&page.dom, &page.base, node);
        match result {
            Ok(warnings) => for msg in warnings { self.host.console(2, msg); },
            Err(msg) => {
                self.host.console(3, msg);
                self.host.js_errors += 1;
                self.fire(Some(node), "error", "Event", false, false, Default::default(), events);
            }
        }
    }

    pub(crate) fn prepare_module_script(&mut self, node: NodeId, parser_inserted: bool, asynchronous: bool, src: Option<&str>, events: &mut Events) {
        let id = self.host.fresh_id();
        let base = self.host.document_base(self.host.owner_document(node));
        let page = &mut self.host.page;
        let credentials = if page.dom.get_attr(node, "crossorigin").is_some_and(|s| s.eq_ignore_ascii_case("use-credentials")) {
            CredentialsMode::Include
        } else { CredentialsMode::SameOrigin };
        let is_external = src.is_some();
        let target = if parser_inserted && !asynchronous {
            page.defer_queue.push_back(DeferItem::Module { graph_id: id, node });
            GraphTarget::DeferredScript { node, external: is_external }
        } else if !parser_inserted && !asynchronous && is_external {
            page.ordered_scripts.push_back(DeferItem::Module { graph_id: id, node });
            GraphTarget::OrderedScript { node, external: true }
        } else { GraphTarget::AsyncScript { node, external: is_external } };
        let external = src.map(|s| {
            if s.is_empty() { return Err("Empty module script URL".to_string()); }
            Url::parse_with_base(s, &base).map_err(|e| e.to_string())
        });
        let key = match &external {
            Some(Ok(u)) => ModuleKey::External(u.to_string(), RuntimeModuleKind::JavaScript),
            _ => ModuleKey::Inline(format!("{base}#inline-module-{id}")),
        };
        let integrity = page.dom.get_attr(node, "integrity").filter(|s| !s.trim().is_empty()).map(str::to_owned);
        let mods = &mut self.host.modules;
        mods.graphs.insert(id, PendingGraph {
            root_url: key.clone(), credentials, target, ready_to_run: false, error: None,
        });
        let result = match external {
            Some(Ok(url)) => match mods.reserve(&key, id, self.config.max_modules_per_document) {
                Ok(true) => {
                    if let Some(int) = integrity { mods.integrity_by_fetch.insert(id, int); }
                    return self.submit_module_fetch(id, url, credentials, true, None, events);
                }
                other => other.map(|_| ()),
            },
            Some(Err(error)) => Err(error),
            None if mods.entries.len() >= self.config.max_modules_per_document => Err("Document module count limit exceeded".into()),
            None => {
                let source = page.dom.text_content(node);
                self.compile_document_module(key, &source, base);
                Ok(())
            }
        };
        if let Err(msg) = result { self.host.modules.graphs.get_mut(&id).unwrap().error = Some(LoadError::Message(msg)); }
        self.advance_module_graphs(events);
    }

    fn compile_document_module(&mut self, key: ModuleKey, source: &str, base: Url) {
        let js = self.js.as_mut().expect("script-enabled document");
        let mods = &mut self.host.modules;
        let url_str = base.to_string();
        let compiled = js.compile_module(source, &url_str).map_err(|e| LoadError::Exception(e, Some(url_str.clone())))
            .and_then(|(id, requests)| {
                let attrs_list = js.module_request_attributes(id).to_vec();
                // HTML / ECMA-262 import attributes: validate attribute keys across
                // all static requests before specifier resolution or `type` checks.
                for attrs in &attrs_list {
                    for (k, _) in attrs {
                        if &**k != "type" {
                            let err = js.with_context(None, |cx| {
                                Err::<(), _>(cx.vm.throw_error(
                                    makepad_js::ErrorKind::SyntaxError,
                                    &format!("Unsupported import attribute '{k}'"),
                                ))
                            }).unwrap_err();
                            return Err(LoadError::Exception(err, Some(url_str.clone())));
                        }
                    }
                }
                let mut deps = Vec::with_capacity(requests.len());
                for (spec, attrs) in requests.iter().zip(&attrs_list) {
                    let url = mods.resolve(spec, &base).map_err(|msg| {
                        let err = js.with_context(None, |cx| Err::<(), _>(cx.vm.type_error(&msg))).unwrap_err();
                        LoadError::Exception(err, Some(url_str.clone()))
                    })?;
                    let kind = match attrs.iter().find(|(k, _)| &**k == "type") {
                        None => RuntimeModuleKind::JavaScript,
                        Some((_, v)) => match RuntimeModuleKind::of_attribute(v) {
                            Some(k) => k,
                            None => {
                                let err = js.with_context(None, |cx| {
                                    Err::<(), _>(cx.vm.type_error(&format!("Unsupported module type '{v}'")))
                                }).unwrap_err();
                                return Err(LoadError::Exception(err, Some(url_str.clone())));
                            }
                        },
                    };
                    deps.push((ModuleKey::External(url.to_string(), kind), url));
                }
                mods.url_by_module.insert(id, base);
                Ok(ModuleEntry::Ready { id, dep_urls: deps })
            });
        mods.entries.insert(key, compiled.unwrap_or_else(ModuleEntry::Failed));
    }

    pub(crate) fn submit_module_fetch(
        &mut self,
        url_id: u64,
        url: Url,
        credentials: CredentialsMode,
        blocks_load: bool,
        blob: Option<crate::blob_js::BlobData>,
        events: &mut Events,
    ) {
        if !self.host.modules.url_by_fetch.contains_key(&url_id) { return; }
        if let Some(blob) = blob {
            let payload = DecodedPayload::Bytes {
                bytes: blob.slice_bytes().to_vec(),
                content_type: (!blob.mime.is_empty()).then_some(blob.mime),
                headers: Vec::new(),
                final_url: url,
                status: 200,
                redirected: false, manual_redirect: false,
                same_origin_chain: true,
            };
            self.module_arrived(url_id, Ok(payload), events);
            return;
        }
        let result = if self.pending.is_some() {
            Err("Document is navigating".into())
        } else if self.requested >= self.config.max_subresources {
            Err("Document subresource limit exceeded".into())
        } else {
            self.requested += 1;
            let fetch_id = FetchId(self.handle());
            self.worker.submit(FetchJob {
                nav_id: self.nav_id, fetch_id, kind: ResourceKind::Module { url_id, blocks_load },
                url, credentials, redirect: RedirectMode::Follow, mode: RequestMode::Cors, origin: Some(self.host.page.origin.clone()),
                allow_file: self.host.page.is_file, method: "GET".into(), headers: vec![], body: vec![],
            })
        };
        match result {
            Ok(()) => self.outstanding += usize::from(blocks_load),
            Err(error) => self.module_arrived(url_id, Err(error), events),
        }
    }

    pub(crate) fn module_arrived(&mut self, url_id: u64, result: Result<DecodedPayload, String>, events: &mut Events) {
        let Some(key) = self.host.modules.url_by_fetch.remove(&url_id) else { return };
        let integrity = self.host.modules.integrity_by_fetch.remove(&url_id);
        let result = match (integrity, result) {
            (Some(expected), Ok(DecodedPayload::Bytes { bytes, .. })) if !crate::sri::matches_integrity(&expected, &bytes) => {
                Err("Failed module integrity check".into())
            }
            (_, other) => other,
        };
        match (key.kind(), result) {
            (RuntimeModuleKind::JavaScript, Ok(DecodedPayload::Bytes { bytes, content_type, final_url, .. })) => {
                let source = if !is_js_mime(content_type.as_deref(), final_url.scheme()) {
                    Err(format!("Expected a JavaScript MIME type for {final_url}"))
                } else {
                    String::from_utf8(bytes).map_err(|_| format!("Invalid UTF-8 module at {final_url}"))
                };
                match source {
                    Ok(source) => self.compile_document_module(key, source.strip_prefix('\u{feff}').unwrap_or(&source), final_url),
                    Err(error) => { self.host.modules.entries.insert(key, ModuleEntry::Failed(LoadError::Message(error))); }
                }
            }
            (RuntimeModuleKind::Json, Ok(DecodedPayload::Bytes { bytes, content_type, final_url, .. })) => {
                if !is_json_mime(content_type.as_deref()) {
                    let error = format!("Expected a JSON MIME type for {final_url}");
                    self.host.modules.entries.insert(key, ModuleEntry::Failed(LoadError::Message(error)));
                } else {
                    let js = self.js.as_mut().expect("script-enabled document");
                    let mods = &mut self.host.modules;
                    // HTML §8.1.6.5 JSON module UTF-8 decode: strip UTF-8 BOM only; UTF-16 BOM fails JSON parse.
                    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes));
                    let url_str = final_url.to_string();
                    let entry = match js.json_module(&url_str, &text) {
                        Ok(id) => {
                            mods.url_by_module.insert(id, final_url);
                            ModuleEntry::Ready { id, dep_urls: Vec::new() }
                        }
                        Err(e) => ModuleEntry::Failed(LoadError::Exception(e, Some(url_str))),
                    };
                    mods.entries.insert(key, entry);
                }
            }
            (RuntimeModuleKind::Text, Ok(DecodedPayload::Bytes { bytes, final_url, .. })) => {
                let js = self.js.as_mut().expect("script-enabled document");
                let mods = &mut self.host.modules;
                let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes));
                let url_str = final_url.to_string();
                let entry = match js.text_module(&url_str, &text) {
                    Ok(id) => {
                        mods.url_by_module.insert(id, final_url);
                        ModuleEntry::Ready { id, dep_urls: Vec::new() }
                    }
                    Err(e) => ModuleEntry::Failed(LoadError::Exception(e, Some(url_str))),
                };
                mods.entries.insert(key, entry);
            }
            (RuntimeModuleKind::Bytes, Ok(DecodedPayload::Bytes { bytes, final_url, .. })) => {
                let js = self.js.as_mut().expect("script-enabled document");
                let mods = &mut self.host.modules;
                let url_str = final_url.to_string();
                let entry = match js.bytes_module(&url_str, bytes) {
                    Ok(id) => {
                        mods.url_by_module.insert(id, final_url);
                        ModuleEntry::Ready { id, dep_urls: Vec::new() }
                    }
                    Err(e) => ModuleEntry::Failed(LoadError::Exception(e, Some(url_str))),
                };
                mods.entries.insert(key, entry);
            }
            (RuntimeModuleKind::Css, Ok(DecodedPayload::Bytes { bytes, content_type, final_url, .. })) => {
                let is_css = content_type
                    .as_deref()
                    .map(|ct| ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/css"))
                    .unwrap_or(false);
                if !is_css {
                    let error = format!("Expected a CSS MIME type for {final_url}");
                    self.host.modules.entries.insert(key, ModuleEntry::Failed(LoadError::Message(error)));
                } else {
                    let js = self.js.as_mut().expect("script-enabled document");
                    let mods = &mut self.host.modules;
                    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes));
                    let url_str = final_url.to_string();
                    let wrapper = format!(
                        "const __s = new CSSStyleSheet({{ baseURL: {} }});\n__s.replaceSync({});\nexport default __s;\n",
                        js_str_lit(&url_str),
                        js_str_lit(&text),
                    );
                    let entry = match js.compile_module(&wrapper, &url_str) {
                        Ok((id, _)) => {
                            mods.url_by_module.insert(id, final_url);
                            ModuleEntry::Ready { id, dep_urls: Vec::new() }
                        }
                        Err(e) => ModuleEntry::Failed(LoadError::Exception(e, Some(url_str))),
                    };
                    mods.entries.insert(key, entry);
                }
            }
            (_, Ok(_)) => {
                self.host.modules.entries.insert(key, ModuleEntry::Failed(LoadError::Message("Invalid module response".into())));
            }
            (_, Err(error)) => {
                self.host.modules.entries.insert(key, ModuleEntry::Failed(LoadError::Message(error)));
            }
        }
        let nav = self.nav_id;
        for fetch in self.update_module_graphs(events) {
            if self.nav_id != nav { break; }
            self.submit_module_fetch(fetch.id, fetch.url, fetch.credentials, fetch.blocks_load, None, events);
        }
    }
}

/// Walk the graph in spec DFS pre-order. Test membership before the depth limit
/// so a cycle's back edge never counts as a new descendant. Continue fetching
/// all reachable descendants before settling so network/MIME errors take
/// priority over parse errors (HTML §8.1.6.3.5).
enum GraphState {
    Loading(Vec<(ModuleKey, Url)>),
    Ready(Vec<(ModuleId, usize, ModuleId)>),
}

impl DocumentModules {
    fn inspect(&self, root: &ModuleKey, max_depth: usize) -> Result<GraphState, LoadError> {
        #[allow(clippy::too_many_arguments)]
        fn walk<'a>(
            mods: &'a DocumentModules,
            key: &'a ModuleKey,
            url: Option<&'a Url>,
            depth: usize,
            max_depth: usize,
            seen: &mut HashSet<&'a ModuleKey>,
            missing: &mut Vec<(ModuleKey, Url)>,
            fetching: &mut bool,
            edges: &mut Vec<(ModuleId, usize, ModuleId)>,
            net_err: &mut Option<LoadError>,
            js_err: &mut Option<LoadError>,
        ) {
            if depth > max_depth {
                if net_err.is_none() {
                    *net_err = Some(LoadError::Message("Module graph depth limit exceeded".into()));
                }
                return;
            }
            match mods.entries.get(key) {
                None => match url {
                    Some(u) => missing.push((key.clone(), u.clone())),
                    None if net_err.is_none() => *net_err = Some(LoadError::Message("Module root unavailable".into())),
                    None => {}
                },
                Some(ModuleEntry::Fetching) => *fetching = true,
                Some(ModuleEntry::Failed(e @ LoadError::Message(_))) => {
                    if net_err.is_none() { *net_err = Some(e.clone()); }
                }
                Some(ModuleEntry::Failed(e @ LoadError::Exception(..))) => {
                    if js_err.is_none() { *js_err = Some(e.clone()); }
                }
                Some(ModuleEntry::Ready { id, dep_urls }) => {
                    for (i, (dep, dep_url)) in dep_urls.iter().enumerate() {
                        if let Some(ModuleEntry::Ready { id: child, .. }) = mods.entries.get(dep) {
                            edges.push((*id, i, *child));
                        }
                        if seen.insert(dep) {
                            walk(mods, dep, Some(dep_url), depth + 1, max_depth, seen, missing, fetching, edges, net_err, js_err);
                        }
                    }
                }
            }
        }
        let mut seen = HashSet::from([root]);
        let mut missing = Vec::new();
        let mut fetching = false;
        let mut edges = Vec::new();
        let mut net_err = None;
        let mut js_err = None;
        walk(self, root, None, 0, max_depth, &mut seen, &mut missing, &mut fetching, &mut edges, &mut net_err, &mut js_err);
        if fetching || !missing.is_empty() {
            return Ok(GraphState::Loading(missing));
        }
        if let Some(e) = net_err.or(js_err) {
            return Err(e);
        }
        Ok(GraphState::Ready(edges))
    }
}

struct ModuleFetch {
    id: u64,
    url: Url,
    credentials: CredentialsMode,
    blocks_load: bool,
}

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
    fn update_module_graphs(&mut self, events: &mut Events) -> Vec<ModuleFetch> {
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

fn js_str_lit(s: &str) -> String {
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
