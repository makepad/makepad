#![forbid(unsafe_code)]
//! The document owns URL resolution, fetches and HTML scheduling. The realm owns
//! module records, including the live bindings and the evaluation promise.
use crate::csp::{Destination, Inline, Request};
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::Capability;
use crate::import_map::ImportMap;
use crate::js_host::{arg, field, report_throw, host_parts, with_host, HostAction, WebHost};
use crate::session::{Events, PageSession};
use crate::{DecodedPayload, FetchId, FetchJob, ResourceKind};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, ImportPhase, JsContext, JsException, JsRuntime, JsValue, ModuleHooks, ModuleId, ModuleType, ObjId};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_net::{CredentialsMode, RedirectMode, RequestMode, Url};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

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
    /// The modules met so far, from the root on, and those of them still on their way: the graph
    /// is complete, and walked as a whole, when none is.
    seen: HashSet<ModuleKey>,
    waits_for: HashSet<ModuleKey>,
    /// What the policies of the document know the script by.
    source: ModuleSource,
    target: GraphTarget,
    credentials: CredentialsMode,
    ready_to_run: bool,
    error: Option<LoadError>,
}

impl PendingGraph {
    fn new(root_url: ModuleKey, source: ModuleSource, target: GraphTarget, credentials: CredentialsMode) -> Self {
        Self { root_url, seen: HashSet::new(), waits_for: HashSet::new(), source, target, credentials, ready_to_run: false, error: None }
    }

    /// Goes on from `module`, which has come, to what it imports: past the modules already there,
    /// up to those on their way. Returns the ones nobody has asked for yet.
    fn follow<'a>(&mut self, module: &'a ModuleKey, entries: &'a HashMap<ModuleKey, ModuleEntry>) -> Vec<(ModuleKey, Url)> {
        let mut missing = Vec::new();
        let mut todo = vec![module];
        while let Some(key) = todo.pop() {
            let Some(ModuleEntry::Ready { dep_urls, .. }) = entries.get(key) else { continue };
            for (dep, url) in dep_urls {
                if !self.seen.insert(dep.clone()) { continue; }
                match entries.get(dep) {
                    Some(ModuleEntry::Fetching) => { self.waits_for.insert(dep.clone()); }
                    Some(_) => todo.push(dep),
                    None => {
                        self.waits_for.insert(dep.clone());
                        missing.push((dep.clone(), url.clone()));
                    }
                }
            }
        }
        missing
    }
}

/// Who asks for a module: the nonce of the script it belongs to, and whether markup put that there.
#[derive(Clone, Default)]
struct ModuleSource { nonce: String, parser_inserted: bool }

/// What a document knows about its classic scripts: the base URL `import()`
/// resolves against, and where the outstanding fetches were prepared.
#[derive(Default)]
pub(crate) struct ClassicScripts {
    /// The base URL of the classic script running now; `eval` code takes it.
    running_base: Option<Url>,
    /// The base URL of the last inline script, for its functions and timer
    /// strings, which run under the document's own URL.
    inline_base: Option<Url>,
    /// Preparation-time document per outstanding external classic script
    /// (kept in the page's map only).
    pub prepared_in: HashMap<u64, NodeId>,
    /// The outstanding fetches known to be CORS requests.
    pub asked_cors: HashSet<u64>,
    /// Input bytes per script-created parser, including detached documents (page map only).
    pub open_write_bytes: HashMap<NodeId, usize>,
}

/// HTML "ok status". A scheme without statuses reports 0.
pub(crate) fn ok_status(status: u16) -> bool {
    status == 0 || (200..300).contains(&status)
}

#[derive(Default)]
pub(crate) struct DocumentModules {
    pub classic: ClassicScripts,
    import_map: ImportMap,
    resolved_specifiers: HashSet<String>,
    entries: HashMap<ModuleKey, ModuleEntry>,
    url_by_fetch: HashMap<u64, ModuleKey>,
    integrity_by_fetch: HashMap<u64, String>,
    /// The graph each fetch of a dependency is for; a graph's root has the id of the graph.
    graph_by_fetch: HashMap<u64, u64>,
    /// The nonces of the scripts that modules came with, for what those import later.
    nonce_by_module: HashMap<ModuleId, String>,
    url_by_module: HashMap<ModuleId, Url>,
    graphs: BTreeMap<u64, PendingGraph>,
    /// Modules whose fetches ended since the graphs last moved on.
    arrived: Vec<ModuleKey>,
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

    /// A failed fetch is not kept in the module map (HTML "fetch a single module
    /// script"): the next request for the URL fetches it again. Parse errors stay.
    fn forget_failed_fetch(&mut self, key: &ModuleKey) {
        if matches!(self.entries.get(key), Some(ModuleEntry::Failed(LoadError::Message(_)))) {
            self.entries.remove(key);
        }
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

    /// Whether fetch `id` is the one to bring module `key`, which nobody has asked for yet. A document
    /// may have any number of modules: they count against its JS heap (`PageSession::modules_fit`).
    fn reserve(&mut self, key: &ModuleKey, id: u64) -> bool {
        if self.entries.contains_key(key) { return false; }
        self.entries.insert(key.to_owned(), ModuleEntry::Fetching);
        self.url_by_fetch.insert(id, key.to_owned());
        true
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

    /// Marks a classic script of `doc` as running; `source_url` is `None` for an
    /// inline script, whose base URL is the document's now. Returns what
    /// `leave_classic_script` restores.
    pub(crate) fn enter_classic_script(&mut self, doc: NodeId, source_url: Option<&str>) -> Option<Url> {
        let base = match source_url.and_then(|u| Url::parse(u).ok()) {
            Some(url) => url,
            None => self.document_base(doc),
        };
        let mods = doc_mods!(self, doc)?;
        if source_url.is_none() { mods.classic.inline_base = Some(base.clone()); }
        mods.classic.running_base.replace(base)
    }

    pub(crate) fn leave_classic_script(&mut self, doc: NodeId, previous: Option<Url>) {
        if let Some(mods) = doc_mods!(self, doc) { mods.classic.running_base = previous; }
    }

    /// The base URL of the script whose code is calling: an external script's own
    /// URL, the running script's for `eval`, the last inline script's for code
    /// under the document URL. `None` (`Function`, event handlers) takes the
    /// document base URL.
    fn calling_script_base(&mut self, vm: &Vm, doc: NodeId) -> Option<Url> {
        let location = vm.script_location()?;
        let (file, _line) = location.rsplit_once(':')?;
        let document = self.document_url(doc).to_string();
        let mods = doc_mods!(self, doc)?;
        if file == "<eval>" { return mods.classic.running_base.clone(); }
        if file == document { return mods.classic.inline_base.clone(); }
        Url::parse(file).ok().filter(|u| matches!(u.scheme(), "http" | "https" | "file"))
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
    let (vm, host) = host_parts(cx)?;
    let doc = host.modules_doc(|m| m.url_by_module.contains_key(&mid));
    let mods = doc.and_then(|doc| doc_mods!(host, doc)).ok_or_else(|| vm.type_error("The module's document is gone"))?;
    let base = mods.url_by_module[&mid].clone();
    let url = mods.resolve(&spec, &base).map_err(|s| vm.type_error(&s))?;
    Ok(vm.new_string(&url.to_string()))
}

fn init_import_meta(cx: &mut JsContext, mid: ModuleId, meta: ObjId) -> JsResult<()> {
    let (vm, host) = host_parts(cx)?;
    let url = vm.new_string(&host.module_url(mid).map(ToString::to_string).unwrap_or_default());
    field(vm, meta, "url", url);
    let cb = *host.modules.resolve_cb.get_or_insert_with(|| crate::frames::shared_native(vm, "resolve", 1, resolve_meta));
    let resolve = bound(vm, cb, vec![JsValue::number(mid.0 as f64)]);
    field(vm, meta, "resolve", JsValue::from_obj(resolve));
    Ok(())
}

fn dynamic_import(cx: &mut JsContext, referrer: Option<ModuleId>, spec: &str) -> JsResult<ObjId> {
    typed_dynamic_import(cx, referrer, spec, ModuleType::JavaScript)
}

pub(crate) fn typed_dynamic_import(cx: &mut JsContext, referrer: Option<ModuleId>, spec: &str, kind: ModuleType) -> JsResult<ObjId> {
    import_module(cx, referrer, spec, RuntimeModuleKind::from(kind))
}

/// `import()` with its attributes as written, which lets the page name the
/// module types the engine has none of (`css`).
fn attributed_import(cx: &mut JsContext, referrer: Option<ModuleId>, spec: &str, phase: ImportPhase, attrs: &[(Rc<str>, Rc<str>)]) -> JsResult<ObjId> {
    let mut kind = RuntimeModuleKind::JavaScript;
    for (name, value) in attrs {
        match (&**name == "type").then(|| RuntimeModuleKind::of_attribute(value)).flatten() {
            Some(found) => kind = found,
            None => return Err(cx.vm.type_error(&format!("Import attribute '{name}' is not supported"))),
        }
    }
    if phase == ImportPhase::Source {
        return Err(cx.vm.throw_error(makepad_js::ErrorKind::SyntaxError, "Module does not have a source phase representation"));
    }
    import_module(cx, referrer, spec, kind)
}

/// Set wherever page code is about to run.
pub(crate) fn install_import_hook(js: &mut JsRuntime) {
    js.set_attributed_import_hook(Some(attributed_import));
}

fn import_module(cx: &mut JsContext, referrer: Option<ModuleId>, spec: &str, kind: RuntimeModuleKind) -> JsResult<ObjId> {
    // `import()` resolves against, and loads into, the module's or the calling script's document.
    let (doc, url) = with_host(cx, |vm, h| {
        let doc = referrer.and_then(|m| h.modules_doc(|mods| mods.url_by_module.contains_key(&m)))
            .or_else(|| crate::frames_nav::caller_doc(vm, h)).unwrap_or(h.page.doc);
        let script_base = match referrer {
            Some(m) => h.module_url(m).cloned(),
            None => h.calling_script_base(vm, doc),
        };
        let base = match script_base {
            Some(url) => url,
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
    let key = ModuleKey::External(url.to_string(), kind);
    // A module that does not parse rejects at once, with no host turn.
    let failed = with_host(cx, |vm, h| Ok(match doc_mods!(h, doc).and_then(|m| { m.forget_failed_fetch(&key); m.entries.get(&key) }) {
        Some(ModuleEntry::Failed(e)) => Some(e.exception(vm)),
        _ => None,
    }))?;
    if let Some(e) = failed {
        cap.root(cx);
        cap.settle(cx, Err(e))?;
        return Ok(cap.promise());
    }
    let (vm, h) = host_parts(cx)?;
    let graph_id = h.fresh_id();
    let script = h.current_script.map(|(_, n)| h.element_nonce(n).to_owned());
    let mods = doc_mods!(h, doc).ok_or_else(|| vm.type_error("The document is not active"))?;
    let submitted = mods.reserve(&key, graph_id);
    let nonce = referrer.and_then(|m| mods.nonce_by_module.get(&m).cloned()).or(script).unwrap_or_default();
    let credentials = CredentialsMode::SameOrigin;
    mods.graphs.insert(graph_id, PendingGraph::new(key, ModuleSource { nonce, parser_inserted: false },
        GraphTarget::DynamicImport { cap }, credentials));
    let blob = if url.scheme() == "blob" {
        h.blob_url(&url).map(|entry| entry.blob.clone())
    } else { None };
    let action = if submitted {
        HostAction::ModuleFetch { url_id: graph_id, url, credentials, blocks_load: false, blob }
    } else { HostAction::ModuleAdvance };
    h.actions.push(action);
    Ok(cap.promise())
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
        let text = self.host.page.dom.text_content(node);
        if !self.host.csp_allows_inline(None, doc, Some(node), Inline::Script, &text) { return; }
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
        if src.is_none() {
            let text = self.host.page.dom.text_content(node);
            if !self.host.csp_allows_inline(None, doc, Some(node), Inline::Script, &text) { return; }
        }
        let script = ModuleSource { nonce: self.host.element_nonce(node).to_owned(), parser_inserted };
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
        let mods = doc_mods!(self.host, doc).expect("an active document");
        mods.forget_failed_fetch(&key);
        mods.graphs.insert(id, PendingGraph::new(key.clone(), script.clone(), target, credentials));
        match external {
            Some(Ok(url)) => if mods.reserve(&key, id) {
                if let Some(int) = integrity { mods.integrity_by_fetch.insert(id, int); }
                self.worker.set_element_referrer(crate::fetch_worker::ResourceOverrideKey::Module(id), self.host.page.dom.get_attr(node, "referrerpolicy"));
                return self.submit_module_fetch(id, url, credentials, true, None, events);
            },
            Some(Err(error)) => mods.graphs.get_mut(&id).unwrap().error = Some(LoadError::Message(error)),
            None => self.compile_document_module(doc, key, &source.unwrap_or_default(), base, script.nonce),
        }
        self.advance_doc_modules(doc, events);
    }

    fn compile_document_module(&mut self, doc: NodeId, key: ModuleKey, source: &str, base: Url, nonce: String) {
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
                if !nonce.is_empty() { mods.nonce_by_module.insert(id, nonce); }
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
        mut url: Url,
        credentials: CredentialsMode,
        blocks_load: bool,
        blob: Option<crate::blob_js::BlobData>,
        events: &mut Events,
    ) {
        // A fetch whose document navigated or went away has no owner left.
        let Some(doc) = self.host.modules_doc(|m| m.url_by_fetch.contains_key(&url_id)) else { return };
        self.host.settle_meta_policies(doc);
        self.host.upgrade_insecure(doc, &mut url);
        if !self.csp_allows_module(doc, url_id, &url, None) {
            return self.module_arrived(url_id, Err(format!("Content-Security-Policy refused the module {url}")), events);
        }
        if let Some(blob) = blob {
            let bytes = match blob.read_all_bytes() {
                Ok(bytes) => bytes,
                Err(e) => return self.module_arrived(url_id, Err(format!("The module blob {url} could not be read: {e}")), events),
            };
            let payload = DecodedPayload::Bytes {
                bytes,
                content_type: (!blob.mime.is_empty()).then_some(blob.mime),
                headers: Vec::new(),
                final_url: url,
                status: 200,
                status_text: Some("OK".into()),
                redirected: false, manual_redirect: false,
                same_origin_chain: true,
            };
            self.module_arrived(url_id, Ok(payload), events);
            return;
        }
        let result = if self.pending.is_some() {
            Err("Document is navigating".into())
        } else if !self.config.loads_subresources() {
            Err("Subresources are off".into())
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
                    embedder_policy: self.host.document_coep(doc),
                    ..Default::default()
                };
                self.worker.submit_with_meta(job, meta, None, None)
            }
        };
        match result {
            Ok(()) => self.outstanding += usize::from(blocks_load),
            Err(error) => self.module_arrived(url_id, Err(error), events),
        }
    }

    pub(crate) fn csp_allows_module_redirect(&mut self, url_id: u64, url: &Url, next: &Url) -> bool {
        let Some(doc) = self.host.modules_doc(|m| m.url_by_fetch.contains_key(&url_id)) else { return true };
        self.csp_allows_module(doc, url_id, url, Some(next))
    }

    /// Whether the policies of `doc` let the module fetch `url_id` go to `url`, or use what came
    /// from where redirects led.
    fn csp_allows_module(&mut self, doc: NodeId, url_id: u64, url: &Url, redirected_to: Option<&Url>) -> bool {
        if self.host.csp(doc).is_none() { return true; }
        let Some(mods) = doc_mods!(self.host, doc) else { return true };
        let graph = mods.graph_by_fetch.get(&url_id).copied().unwrap_or(url_id);
        let source = mods.graphs.get(&graph).map(|g| g.source.clone()).unwrap_or_default();
        let integrity = mods.integrity_by_fetch.get(&url_id).cloned().unwrap_or_default();
        let destination = match mods.url_by_fetch[&url_id].kind() {
            RuntimeModuleKind::JavaScript => Destination::Script,
            RuntimeModuleKind::Css => Destination::Style,
            // Data, as far as policies go.
            _ => Destination::Connect,
        };
        self.host.csp_allows_request(doc, &Request { nonce: &source.nonce, integrity: &integrity,
            parser_inserted: source.parser_inserted, redirected_to, ..Request::new(url, destination) }, None)
    }

    pub(crate) fn module_arrived(&mut self, url_id: u64, result: Result<DecodedPayload, String>, events: &mut Events) {
        let Some(doc) = self.host.modules_doc(|m| m.url_by_fetch.contains_key(&url_id)) else { return };
        let mods = doc_mods!(self.host, doc).expect("the fetch's document");
        let asked = match &mods.url_by_fetch[&url_id] { ModuleKey::External(url, _) => Url::parse(url).ok(), ModuleKey::Inline(_) => None };
        let result = match (result, asked) {
            (Ok(DecodedPayload::Bytes { redirected: true, final_url, .. }), Some(asked))
                if !self.csp_allows_module(doc, url_id, &asked, Some(&final_url)) => Err(format!("Content-Security-Policy refused the module {final_url}")),
            (other, _) => other,
        };
        let result = if result.is_err() || self.modules_fit() { result } else { Err("Out of memory: the modules exceed the JavaScript heap limit".into()) };
        let mods = doc_mods!(self.host, doc).expect("the fetch's document");
        let key = mods.url_by_fetch.remove(&url_id).expect("the fetch's module");
        let integrity = mods.integrity_by_fetch.remove(&url_id);
        let graph = mods.graph_by_fetch.remove(&url_id).unwrap_or(url_id);
        let nonce = mods.graphs.get(&graph).map(|g| g.source.nonce.clone()).unwrap_or_default();
        let result = match result {
            Ok(DecodedPayload::Bytes { status, final_url, .. }) if !ok_status(status) => {
                Err(format!("HTTP status {status} for {final_url}"))
            }
            // Modules are asked for with CORS, so the document may read whatever came.
            Ok(DecodedPayload::Bytes { bytes, same_origin_chain, .. }) if integrity.as_deref().is_some_and(|expected|
                crate::fetch_worker::url_fetch_meta::check_integrity(expected, RequestMode::Cors, same_origin_chain, &bytes).is_err()) => {
                Err("Failed module integrity check".into())
            }
            other => other,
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
                            self.compile_document_module(doc, key.clone(), source.strip_prefix('\u{feff}').unwrap_or(&source), final_url, nonce);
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
            // Every script already waiting on this fetch gets its result, even
            // if one of their handlers requests the URL again first.
            if let ModuleEntry::Failed(error @ LoadError::Message(_)) = &entry {
                for graph in mods.graphs.values_mut().filter(|g| !g.ready_to_run && g.root_url == key) {
                    graph.error.get_or_insert_with(|| error.clone());
                }
            }
            mods.entries.insert(key.clone(), entry);
        }
        if let Some(mods) = doc_mods!(self.host, doc) { mods.arrived.push(key); }
        self.advance_doc_modules(doc, events);
    }

    /// Whether the JS heap has room for another module. Modules are never freed and no script runs
    /// while a graph loads, so nothing else would stop a graph without end. The last eighth stays
    /// free for the page to run in.
    fn modules_fit(&mut self) -> bool {
        let Some(js) = self.js.as_mut() else { return true };
        let spare = js.budget().max_heap_bytes / 8;
        if js.heap_room() >= spare { return true; }
        js.collect_garbage(Some(&mut self.host));
        js.heap_room() >= spare
    }
}

enum GraphState {
    Loading { seen: HashSet<ModuleKey>, waits_for: HashSet<ModuleKey>, missing: Vec<(ModuleKey, Url)> },
    Ready(Vec<(ModuleId, usize, ModuleId)>),
}

impl DocumentModules {
    /// Walks the graph from `root` in spec DFS pre-order, with a stack of its own as import chains
    /// have any length. All reachable descendants are in before it settles, so network and MIME
    /// errors take priority over parse errors (HTML §8.1.6.3.5).
    fn inspect(&self, root: &ModuleKey) -> Result<GraphState, LoadError> {
        let mut seen = HashSet::new();
        let mut waits_for = HashSet::new();
        let mut missing = Vec::new();
        let mut edges = Vec::new();
        let (mut net_err, mut js_err) = (None, None);
        let mut todo = vec![(root, None)];
        while let Some((key, url)) = todo.pop() {
            if !seen.insert(key) { continue; }
            match self.entries.get(key) {
                None => match url {
                    Some(url) => { waits_for.insert(key.clone()); missing.push((key.clone(), Url::clone(url))); }
                    None => { net_err.get_or_insert_with(|| LoadError::Message("Module root unavailable".into())); }
                },
                Some(ModuleEntry::Fetching) => { waits_for.insert(key.clone()); }
                Some(ModuleEntry::Failed(e @ LoadError::Message(_))) => { net_err.get_or_insert_with(|| e.clone()); }
                Some(ModuleEntry::Failed(e @ LoadError::Exception(..))) => { js_err.get_or_insert_with(|| e.clone()); }
                Some(ModuleEntry::Ready { id, dep_urls }) => {
                    for (i, (dep, _)) in dep_urls.iter().enumerate() {
                        if let Some(ModuleEntry::Ready { id: child, .. }) = self.entries.get(dep) { edges.push((*id, i, *child)); }
                    }
                    todo.extend(dep_urls.iter().rev().map(|(dep, url)| (dep, Some(url))));
                }
            }
        }
        if !waits_for.is_empty() {
            return Ok(GraphState::Loading { seen: seen.into_iter().cloned().collect(), waits_for, missing });
        }
        match net_err.or(js_err) {
            Some(e) => Err(e),
            None => Ok(GraphState::Ready(edges)),
        }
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
pub(crate) use modules_eval::js_str_lit;
