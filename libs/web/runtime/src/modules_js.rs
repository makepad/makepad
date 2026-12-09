#![forbid(unsafe_code)]
//! The document owns URL resolution, fetches and HTML scheduling. The realm owns
//! module records, including the live bindings and the evaluation promise.
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::Capability;
use crate::import_map::ImportMap;
use crate::js_host::{arg, field, report_throw, with_host, HostAction, WebHost};
use crate::session::{Events, PageSession};
use crate::{DecodedPayload, FetchId, FetchJob, ResourceKind};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ModuleHooks, ModuleId, ModuleType, ObjId};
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

    pub fn has_graph(&self, id: u64) -> bool { self.graphs.contains_key(&id) }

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

/// The module map of `doc` (the page's own, or an active frame document's), borrowing only the
/// field that holds it so the rest of the host stays usable. `None` for any other document.
macro_rules! doc_mods {
    ($h:expr, $doc:expr) => {{
        let doc: NodeId = $doc;
        if doc == $h.page.doc { Some(&mut $h.modules) } else {
            match $h.frames.frame_of_doc(doc) {
                Some(f) => $h.frames.by_iframe.get_mut(&f).map(|f| &mut f.modules),
                None => None,
            }
        }
    }};
}

impl WebHost {
    /// Every module map: the page's, then its active frame documents'.
    pub(crate) fn module_maps(&self) -> impl Iterator<Item = (NodeId, &DocumentModules)> {
        std::iter::once((self.page.doc, &self.modules))
            .chain(self.frames.by_iframe.values().filter(|f| f.active).map(|f| (f.doc, &f.modules)))
    }

    /// The document whose module map `owns` picks out (a graph, fetch or module id is unique).
    pub(crate) fn modules_doc(&self, owns: impl Fn(&DocumentModules) -> bool) -> Option<NodeId> {
        self.module_maps().find(|(_, m)| owns(m)).map(|(doc, _)| doc)
    }

    /// Whether module graph `id` may run; `None` once its document is gone.
    pub(crate) fn module_graph_ready(&self, id: u64) -> Option<bool> {
        self.module_maps().find_map(|(_, m)| m.graphs.get(&id).map(|g| g.ready_to_run))
    }

    fn module_url(&self, mid: ModuleId) -> Option<&Url> {
        self.module_maps().find_map(|(_, m)| m.url_by_module.get(&mid))
    }
}

fn bound(vm: &mut Vm, target: ObjId, args: Vec<JsValue>) -> ObjId {
    vm.alloc_bound_fn(Some(vm.realm.function_proto), target, JsValue::UNDEFINED, args)
}

pub(crate) fn module_hooks() -> ModuleHooks {
    ModuleHooks { init_import_meta, dynamic_import }
}

fn resolve_meta(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mid = ModuleId(args[0].as_number().unwrap() as u32);
    let spec = cx.to_string(arg(args, 1))?;
    with_host(cx, |vm, host| {
        let doc = host.modules_doc(|m| m.url_by_module.contains_key(&mid));
        let mods = doc.and_then(|doc| doc_mods!(host, doc)).ok_or_else(|| vm.type_error("The module's document is gone"))?;
        let base = mods.url_by_module[&mid].clone();
        let url = mods.resolve(&spec, &base).map_err(|s| vm.type_error(&s))?;
        Ok(vm.new_string(&url.to_string()))
    })
}

fn init_import_meta(cx: &mut JsContext, mid: ModuleId, meta: ObjId) -> JsResult<()> {
    with_host(cx, |vm, host| {
        let url = vm.new_string(&host.module_url(mid).map(ToString::to_string).unwrap_or_default());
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
    // `import()` resolves against, and loads into, the module's or the calling script's document.
    let (doc, url) = with_host(cx, |vm, h| {
        let doc = referrer.and_then(|m| h.modules_doc(|mods| mods.url_by_module.contains_key(&m)))
            .or_else(|| crate::frames_nav::caller_doc(vm, h)).unwrap_or(h.page.doc);
        let base = match referrer.and_then(|m| h.module_url(m)) {
            Some(url) => url.clone(),
            None if doc == h.page.doc => h.page.base.clone(),
            None => h.document_base(doc),
        };
        let mods = doc_mods!(h, doc).ok_or_else(|| vm.type_error("The document is not active"))?;
        mods.resolve(spec, &base).map(|url| (doc, url)).map_err(|e| vm.type_error(&e))
    })?;
    // The capability stays alive through its graph; drop the temporary roots.
    let mark = cx.root_mark();
    let cap = Capability::new(cx);
    cx.root_reset(mark);
    let cap = cap?;
    let key = ModuleKey::External(url.to_string(), RuntimeModuleKind::from(kind));
    // A module whose fetch already failed rejects at once, with no host turn.
    let failed = with_host(cx, |vm, h| Ok(match doc_mods!(h, doc).and_then(|m| m.entries.get(&key)) {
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
        let limit = h.config.max_modules_per_document;
        let mods = doc_mods!(h, doc).ok_or_else(|| vm.type_error("The document is not active"))?;
        let submitted = mods.reserve(&key, graph_id, limit).map_err(|e| vm.type_error(&e))?;
        mods.graphs.insert(graph_id, PendingGraph {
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
    let Some(doc) = with_host(cx, |_, h| Ok(h.modules_doc(|m| m.dynamic_waiters.contains_key(&id) || m.script_waiters.contains_key(&id))))?
        else { return Ok(JsValue::UNDEFINED) };
    if let Some((cap, ns)) = with_host(cx, |_, h| Ok(doc_mods!(h, doc).and_then(|m| m.dynamic_waiters.remove(&id))))? {
        cap.root(cx);
        let result = if rejected { Err(JsException::Thrown(value)) } else { Ok(JsValue::from_obj(ns)) };
        // A rejection nobody handles is reported as `unhandledrejection`.
        cap.settle(cx, result)?;
    } else if let Some((target, load_event)) = with_host(cx, |vm, h| {
        let Some(mods) = doc_mods!(h, doc) else { return Ok(None) };
        let Some((node, deferred, external)) = mods.script_waiters.remove(&id) else { return Ok(None) };
        if deferred { mods.evaluating_defer = false; }
        // A frame's scripts, `DOMContentLoaded` and `load` wait on its module scripts.
        if doc != h.page.doc { h.actions.push(HostAction::ModuleFrameProgress(doc)); }
        else if deferred { h.actions.push(HostAction::ModuleDeferContinue); }
        let target = h.wrap_node(vm, node);
        let load_event = external.then(|| h.new_event(vm, "Event", LiveEvent::new("load", false, false, JsValue::NULL)).1);
        Ok(Some((target, load_event)))
    })? {
        cx.root(target);
        if let Some(ev) = load_event { cx.root(ev); }
        if rejected {
            let url = with_host(cx, |_, h| Ok(if doc == h.page.doc { h.page.url.to_string() } else { h.document_url(doc).to_string() }))?;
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
        let doc = self.host.owner_document(node);
        let base = if doc == self.host.page.doc { self.host.page.base.clone() } else { self.host.document_base(doc) };
        let Some(mods) = doc_mods!(self.host, doc) else { return };
        let result = mods.parse_import_map_node(&self.host.page.dom, &base, node);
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
        let doc = self.host.owner_document(node);
        let base = self.host.document_base(doc);
        // A frame document's module scripts load into its own module map and run in its realm.
        let frame = if doc == self.host.page.doc { None } else {
            let Some(iframe) = self.host.frames.frame_of_doc(doc) else { return };
            Some(iframe)
        };
        let is_external = src.is_some();
        let target = if parser_inserted && !asynchronous {
            match frame {
                None => self.host.page.defer_queue.push_back(DeferItem::Module { graph_id: id, node }),
                Some(iframe) => self.host.frames.by_iframe.get_mut(&iframe).unwrap().defer_scripts
                    .push_back(crate::frames::FrameDeferItem::Module { graph_id: id, node }),
            }
            GraphTarget::DeferredScript { node, external: is_external }
        } else if !parser_inserted && !asynchronous && is_external {
            self.host.page.ordered_scripts.push_back(DeferItem::Module { graph_id: id, node });
            GraphTarget::OrderedScript { node, external: true }
        } else { GraphTarget::AsyncScript { node, external: is_external } };
        let dom = &self.host.page.dom;
        let credentials = if dom.get_attr(node, "crossorigin").is_some_and(|s| s.eq_ignore_ascii_case("use-credentials")) {
            CredentialsMode::Include
        } else { CredentialsMode::SameOrigin };
        let external = src.map(|s| {
            if s.is_empty() { return Err("Empty module script URL".to_string()); }
            Url::parse_with_base(s, &base).map_err(|e| e.to_string())
        });
        let key = match &external {
            Some(Ok(u)) => ModuleKey::External(u.to_string(), RuntimeModuleKind::JavaScript),
            _ => ModuleKey::Inline(format!("{base}#inline-module-{id}")),
        };
        let integrity = dom.get_attr(node, "integrity").filter(|s| !s.trim().is_empty()).map(str::to_owned);
        let source = external.is_none().then(|| dom.text_content(node));
        let limit = self.config.max_modules_per_document;
        let mods = doc_mods!(self.host, doc).expect("an active document");
        mods.graphs.insert(id, PendingGraph {
            root_url: key.clone(), credentials, target, ready_to_run: false, error: None,
        });
        let result = match external {
            Some(Ok(url)) => match mods.reserve(&key, id, limit) {
                Ok(true) => {
                    if let Some(int) = integrity { mods.integrity_by_fetch.insert(id, int); }
                    return self.submit_module_fetch(id, url, credentials, true, None, events);
                }
                other => other.map(|_| ()),
            },
            Some(Err(error)) => Err(error),
            None if mods.entries.len() >= limit => Err("Document module count limit exceeded".into()),
            None => {
                self.compile_document_module(doc, key, &source.unwrap_or_default(), base);
                Ok(())
            }
        };
        if let Err(msg) = result {
            if let Some(graph) = doc_mods!(self.host, doc).and_then(|m| m.graphs.get_mut(&id)) { graph.error = Some(LoadError::Message(msg)); }
        }
        self.advance_doc_modules(doc, events);
    }

    fn compile_document_module(&mut self, doc: NodeId, key: ModuleKey, source: &str, base: Url) {
        let js = self.js.as_mut().expect("script-enabled document");
        let Some(mods) = doc_mods!(self.host, doc) else { return };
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
        let ready = match &compiled { Ok(ModuleEntry::Ready { id, .. }) => Some(*id), _ => None };
        mods.entries.insert(key, compiled.unwrap_or_else(ModuleEntry::Failed));
        if let Some(id) = ready { self.tag_frame_module(doc, id); }
    }

    /// A frame document's module code belongs to the frame's realm: the callbacks it makes
    /// later (events, timers, frames) run there.
    fn tag_frame_module(&mut self, doc: NodeId, id: ModuleId) {
        if doc == self.host.page.doc { return; }
        let (Some(win), Some(js)) = (self.host.frames.doc_window(doc), self.js.as_mut()) else { return };
        let _ = js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, h| {
            let body = vm.modules[id.0 as usize].body_func;
            crate::frames_nav::tag_func_tree(h, vm, body, doc, win);
            Ok(())
        }));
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
        // A fetch whose document navigated or went away has no owner left.
        let Some(doc) = self.host.modules_doc(|m| m.url_by_fetch.contains_key(&url_id)) else { return };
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
            let top = doc == self.host.page.doc;
            let kind = ResourceKind::Module { url_id, blocks_load };
            let job = FetchJob {
                nav_id: self.nav_id, fetch_id, kind, url, credentials, redirect: RedirectMode::Follow, mode: RequestMode::Cors,
                origin: Some(if top { self.host.page.origin.clone() } else { self.host.document_origin(doc) }),
                // File access follows the requesting document's own URL, not the page's.
                allow_file: self.host.page.is_file && self.host.document_url(doc).scheme() == "file",
                method: "GET".into(), headers: vec![], body: vec![],
            };
            // The page's loads keep the worker's document context; a frame's carry its own.
            if top { self.worker.submit(job) } else {
                let meta = makepad_web_net::FetchMetadata {
                    destination: crate::fetch_worker::destination(kind), referrer: self.host.document_referrer_url(doc),
                    referrer_policy: self.host.document_referrer_policy(doc), user_activated: false,
                };
                self.worker.submit_with_meta(job, meta, None, None)
            }
        };
        match result {
            Ok(()) => self.outstanding += usize::from(blocks_load),
            Err(error) => self.module_arrived(url_id, Err(error), events),
        }
    }

    pub(crate) fn module_arrived(&mut self, url_id: u64, result: Result<DecodedPayload, String>, events: &mut Events) {
        let Some(doc) = self.host.modules_doc(|m| m.url_by_fetch.contains_key(&url_id)) else { return };
        let mods = doc_mods!(self.host, doc).expect("the fetch's document");
        let key = mods.url_by_fetch.remove(&url_id).expect("the fetch's module");
        let integrity = mods.integrity_by_fetch.remove(&url_id);
        let result = match (integrity, result) {
            (Some(expected), Ok(DecodedPayload::Bytes { bytes, .. })) if !crate::sri::matches_integrity(&expected, &bytes) => {
                Err("Failed module integrity check".into())
            }
            (_, other) => other,
        };
        let failed = |msg: String| Some(Err(LoadError::Message(msg)));
        // A JavaScript module records itself; any other kind is a leaf `(module, final URL)`.
        let made: Option<Result<(ModuleId, Url), LoadError>> = match (key.kind(), result) {
            (RuntimeModuleKind::JavaScript, Ok(DecodedPayload::Bytes { bytes, content_type, final_url, .. })) => {
                if !is_js_mime(content_type.as_deref(), final_url.scheme()) {
                    failed(format!("Expected a JavaScript MIME type for {final_url}"))
                } else {
                    match String::from_utf8(bytes) {
                        Ok(source) => {
                            self.compile_document_module(doc, key.clone(), source.strip_prefix('\u{feff}').unwrap_or(&source), final_url);
                            None
                        }
                        Err(_) => failed(format!("Invalid UTF-8 module at {final_url}")),
                    }
                }
            }
            (RuntimeModuleKind::Json, Ok(DecodedPayload::Bytes { bytes, content_type, final_url, .. })) => {
                if !is_json_mime(content_type.as_deref()) {
                    failed(format!("Expected a JSON MIME type for {final_url}"))
                } else {
                    // HTML §8.1.6.5 JSON module UTF-8 decode: strip UTF-8 BOM only; UTF-16 BOM fails JSON parse.
                    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes));
                    let url_str = final_url.to_string();
                    let js = self.js.as_mut().expect("script-enabled document");
                    Some(js.json_module(&url_str, &text).map(|id| (id, final_url)).map_err(|e| LoadError::Exception(e, Some(url_str))))
                }
            }
            (RuntimeModuleKind::Text, Ok(DecodedPayload::Bytes { bytes, final_url, .. })) => {
                let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes));
                let url_str = final_url.to_string();
                let js = self.js.as_mut().expect("script-enabled document");
                Some(js.text_module(&url_str, &text).map(|id| (id, final_url)).map_err(|e| LoadError::Exception(e, Some(url_str))))
            }
            (RuntimeModuleKind::Bytes, Ok(DecodedPayload::Bytes { bytes, final_url, .. })) => {
                let url_str = final_url.to_string();
                let js = self.js.as_mut().expect("script-enabled document");
                Some(js.bytes_module(&url_str, bytes).map(|id| (id, final_url)).map_err(|e| LoadError::Exception(e, Some(url_str))))
            }
            (RuntimeModuleKind::Css, Ok(DecodedPayload::Bytes { bytes, content_type, final_url, .. })) => {
                let is_css = content_type
                    .as_deref()
                    .map(|ct| ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/css"))
                    .unwrap_or(false);
                if !is_css {
                    failed(format!("Expected a CSS MIME type for {final_url}"))
                } else {
                    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes));
                    let url_str = final_url.to_string();
                    let wrapper = format!(
                        "const __s = new CSSStyleSheet({{ baseURL: {} }});\n__s.replaceSync({});\nexport default __s;\n",
                        js_str_lit(&url_str),
                        js_str_lit(&text),
                    );
                    let js = self.js.as_mut().expect("script-enabled document");
                    let made = js.compile_module(&wrapper, &url_str).map(|(id, _)| (id, final_url));
                    // The sheet belongs to the importing document's realm.
                    if let Ok((id, _)) = &made { self.tag_frame_module(doc, *id); }
                    Some(made.map_err(|e| LoadError::Exception(e, Some(url_str))))
                }
            }
            (_, Ok(_)) => failed("Invalid module response".into()),
            (_, Err(error)) => failed(error),
        };
        if let (Some(made), Some(mods)) = (made, doc_mods!(self.host, doc)) {
            let entry = match made {
                Ok((id, url)) => {
                    mods.url_by_module.insert(id, url);
                    ModuleEntry::Ready { id, dep_urls: Vec::new() }
                }
                Err(e) => ModuleEntry::Failed(e),
            };
            mods.entries.insert(key, entry);
        }
        self.advance_doc_modules(doc, events);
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

#[path = "modules_eval.rs"]
mod modules_eval;
use modules_eval::js_str_lit;
