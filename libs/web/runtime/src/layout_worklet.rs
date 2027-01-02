#![forbid(unsafe_code)]
//! A document's layout worklet owns its module graph and a separate JS realm.
//! A pending child request suspends the author's promise while normal layout
//! runs. No borrow of the realm survives a child layout (which may itself
//! invoke the same worklet).

#[path = "layout_worklet_scope.rs"]
mod scope;

use crate::js_host::{accessor, arg, field, method, own, report_throw, host_parts, with_host, WebHost};
use crate::page::Page;
use makepad_compact_str::CompactStr;
use makepad_js::error::JsResult;
use makepad_js::module::ModuleHooks;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsException, JsRuntime, JsValue, ModuleId, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_layout::{custom_layout, LayoutInputNode, PaintableTree};
use makepad_web_layout::custom_layout::LayoutOptions;
use makepad_web_net::Url;
use makepad_web_types::TextMeasurer;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::rc::Rc;

const WORKLET: &str = "LayoutWorklet";

#[derive(Default)]
pub(crate) struct Worklets {
    documents: HashMap<NodeId, Worklet>,
    /// Registrations awaiting publication in the host of the isolated realm.
    registered: HashMap<String, Definition>,
}

struct Definition {
    options: LayoutOptions,
    properties: Vec<String>,
    child_properties: Vec<String>,
}

struct Worklet {
    definitions: HashMap<CompactStr, Definition>,
    scope: RefCell<Scope>,
}

struct Scope {
    js: JsRuntime,
    host: Box<WebHost>,
    dispatch: ObjId,
    modules: HashMap<CompactStr, Module>,
}

/// A compiled module and the URLs it imports, shared by every URL that names it.
type Module = (ModuleId, Rc<[CompactStr]>);

pub(crate) fn active(h: &WebHost) -> bool {
    !h.layouts.documents.is_empty() && h.frames.frame_protos.contains_key(&(h.page.doc, WORKLET))
        && h.layouts.documents.get(&h.page.doc).is_some_and(|w| !w.definitions.is_empty())
}

pub(crate) fn prepare_styles(h: &mut WebHost) {
    if h.layouts.documents.is_empty() { return; }
    h.layouts.documents.retain(|doc, _| h.frames.frame_protos.contains_key(&(*doc, WORKLET)));
    if !active(h) { return; }
    for (name, def) in &h.layouts.documents[&h.page.doc].definitions {
        if def.options.blockify { continue; }
        h.engine.allow_inline_layout_children(name);
        for engine in h.shadow.shadow_engines.of_doc_mut(h.page.doc) { engine.allow_inline_layout_children(name); }
    }
}

pub(crate) fn compute(h: &mut WebHost, root: &LayoutInputNode, measurer: &mut dyn TextMeasurer,
    profile: Option<&mut makepad_web_layout::LayoutProfile>) -> PaintableTree {
    let runner = scope::Runner { worklet: &h.layouts.documents[&h.page.doc], engine: &h.engine };
    let tree = custom_layout::compute(root, h.viewport, measurer, &runner, profile);
    runner.worklet.scope.borrow_mut().flush(&mut h.events_out);
    tree
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() || !crate::locks_js::secure_context(h) { return; }
    let global = vm.global;
    if let Some(css) = own(vm, global, "CSS").as_obj() {
        accessor(vm, css, "layoutWorklet", Some(worklet), None);
    }
}

fn worklet(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (doc, old) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok((doc, h.frames.frame_protos.get(&(doc, WORKLET)).copied()))
    })?;
    if let Some(old) = old { return Ok(JsValue::from_obj(old)); }
    let mark = cx.root_mark();
    let proto = with_host(cx, |vm, h| Ok(h.proto(vm, "Worklet")))?;
    let object = JsValue::from_obj(cx.vm.alloc_ordinary(Some(proto)));
    cx.root(object);
    let native = cx.vm.alloc_ordinary(None);
    cx.root(JsValue::from_obj(native));
    method(cx.vm, native, "resolve", 2, resolve);
    method(cx.vm, native, "compile", 5, compile);
    method(cx.vm, native, "evaluate", 2, evaluate);
    let init = crate::cache_js::compile_function(cx, LOADER, "layout-worklet")?;
    cx.root(JsValue::from_obj(init));
    cx.call(JsValue::from_obj(init), JsValue::UNDEFINED, &[object, JsValue::from_obj(proto),
        JsValue::from_obj(native), JsValue::number(doc.0.get().into())])?;
    with_host(cx, |_, h| {
        h.layouts.documents.remove(&doc);
        h.frames.frame_protos.insert((doc, WORKLET), object.as_obj().unwrap());
        Ok(())
    })?;
    cx.root_reset(mark);
    Ok(object)
}

const LOADER: &str = r#"(function(worklet, proto, host, doc) {
"use strict";
const previous = proto.addModule, request = fetch, responses = new Map(), roots = new Map();
async function fetchModule(url, credentials) {
    let response, source;
    try {
        response = await request(url, {mode:"cors", credentials});
        if (!response.ok) throw new Error(response.status);
        source = await response.text();
    } catch (e) { throw new DOMException(String(e), "AbortError"); }
    return host.compile(doc, url, response.url || url, source, response.headers.get("Content-Type"));
}
async function graph(root, credentials) {
    const seen = new Set([root]);
    for (const url of seen) {
        if (!responses.has(url)) responses.set(url, fetchModule(url, credentials));
        for (const dep of await responses.get(url)) seen.add(dep);
    }
    host.evaluate(doc, root);
}
const methods = { async addModule(url, options = {}) {
    if (this !== worklet) return previous.apply(this, arguments);
    if (!arguments.length) throw new TypeError("Expected a module URL");
    const root = host.resolve(doc, url);
    const credentials = options?.credentials === undefined ? "same-origin" : String(options.credentials);
    if (!["omit","same-origin","include"].includes(credentials)) throw new TypeError("Invalid credentials");
    if (!roots.has(root)) roots.set(root, graph(root, credentials));
    await roots.get(root);
}};
Object.defineProperty(proto, "addModule", { value: methods.addModule, writable:true, configurable:true, enumerable:true });
})"#;

fn document(vm: &mut Vm, h: &WebHost, a: &[JsValue]) -> JsResult<NodeId> {
    let id = arg(a, 0).as_number().and_then(|n| NonZeroU32::new(n as u32)).map(NodeId);
    id.filter(|doc| h.frames.frame_protos.contains_key(&(*doc, WORKLET)))
        .ok_or_else(|| h.dom_exception(vm, "AbortError", "The layout worklet has been discarded"))
}

fn resolve(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let input = cx.to_string(arg(a, 1))?;
    let (vm, h) = host_parts(cx)?;
    let doc = document(vm, h, a)?;
    let url = Url::parse_with_base(&input, &h.document_base(doc))
        .map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid module URL"))?;
    h.check_worklet_module(vm, doc, &url)?;
    Ok(vm.new_string(&url.to_string()))
}

fn compile(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let mut text = |i| cx.to_string(arg(a, i));
    let (key, address, source, mime) = (text(1)?, text(2)?, text(3)?, text(4)?);
    let url = Url::parse(&address).map_err(|e| cx.vm.type_error(&e.to_string()))?;
    let (vm, h) = host_parts(cx)?;
    let doc = document(vm, h, a)?;
    h.check_worklet_module(vm, doc, &url)?;
    if !crate::modules_js::is_js_mime(Some(&mime), url.scheme()) {
        return Err(h.dom_exception(vm, "AbortError", "Expected a JavaScript module"));
    }
    if !h.layouts.documents.contains_key(&doc) {
        let scope = Scope::new(h).ok_or_else(|| vm.type_error("Cannot initialize layout worklet"))?;
        h.layouts.documents.insert(doc, Worklet { scope: RefCell::new(scope), definitions: HashMap::new() });
    }
    let w = h.layouts.documents.get_mut(&doc).unwrap();
    let scope = w.scope.get_mut();
    let (id, deps) = if let Some(module) = scope.modules.get(&*address) { module.clone() } else {
        let (id, requests) = scope.js.compile_module(&source, &address).map_err(|_| vm.throw_error(makepad_js::ErrorKind::SyntaxError, "Invalid layout module"))?;
        if scope.js.module_request_attributes(id).iter().any(|a| !a.is_empty()) {
            return Err(vm.type_error("Unsupported module attributes"));
        }
        let map = crate::import_map::ImportMap::default();
        let deps = requests.iter().map(|r| map.resolve(r, &url, None).map(|u| CompactStr::from(format_args!("{u}")))
            .map_err(|message| vm.type_error(&message))).collect::<JsResult<Rc<[_]>>>()?;
        scope.modules.insert((&*address).into(), (id, Rc::clone(&deps)));
        (id, deps)
    };
    scope.modules.insert((&*key).into(), (id, Rc::clone(&deps)));
    let mut urls = Vec::with_capacity(deps.len());
    for dep in deps.iter() {
        if let Ok(url) = Url::parse(dep) { h.check_worklet_module(vm, doc, &url)?; }
        urls.push(vm.new_string(dep));
    }
    Ok(JsValue::from_obj(vm.new_array(urls)))
}

fn evaluate(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let root = cx.to_string(arg(a, 1))?;
    let (vm, h) = host_parts(cx)?;
    let doc = document(vm, h, a)?;
    let Some(mut worklet) = h.layouts.documents.remove(&doc) else { return Err(vm.type_error("No module graph")) };
    let scope = worklet.scope.get_mut();
    let linked = scope.evaluate(&root);
    let pending = &mut scope.host.layouts.registered;
    if !pending.is_empty() {
        if pending.values().any(|d| !d.options.blockify) {
            if doc == h.page.doc {
                h.dirty.style = true;
            } else if let Some(frame) = h.frames.frame_of_doc(doc).and_then(|id| h.frames.by_iframe.get_mut(&id)) {
                frame.render.dirty_style = true;
            }
        }
        worklet.definitions.extend(pending.drain().map(|(name, definition)| (name.into(), definition)));
        h.mark_layout_dirty_for(doc);
    }
    scope.flush(&mut h.events_out);
    h.layouts.documents.insert(doc, worklet);
    if !linked { return Err(vm.throw_error(makepad_js::ErrorKind::SyntaxError, "Cannot link layout module")); }
    Ok(JsValue::UNDEFINED)
}

impl Scope {
    fn new(h: &WebHost) -> Option<Self> {
        let mut host = Box::new(WebHost::new(Page::blank(), h.viewport, h.config.clone(), h.worker.clone(),
            h.local_storage.clone(), h.session_storage.clone()));
        host.js_abort = h.js_abort.clone();
        host.dpi = h.dpi;
        host.timezone = h.timezone.clone();
        let mut js = host.install_realm(false)?;
        js.set_typed_import_hook(None);
        js.set_module_hooks(Some(ModuleHooks {
            dynamic_import: |cx, _, _| Err(cx.vm.type_error("No dynamic imports in worklets")),
            init_import_meta: |cx, id, meta| {
                let name = cx.vm.modules[id.0 as usize].url.clone();
                let url = cx.vm.new_string(&name);
                field(cx.vm, meta, "url", url);
                Ok(())
            },
        }));
        let dispatch = js.with_context(Some(&mut *host), scope::install).ok()?;
        Some(Self { js, host, dispatch, modules: HashMap::new() })
    }

    fn flush(&mut self, events: &mut Vec<crate::RuntimeEvent>) {
        events.extend(self.host.events_out.drain(..).filter(|e| matches!(e,
            crate::RuntimeEvent::Page(crate::PageEvent::Console { .. }))));
    }

    fn evaluate(&mut self, root: &str) -> bool {
        let Some(module) = self.modules.get(root) else { return false };
        // Other addModule calls can have outstanding or failed imports.
        // Link only the graph reachable from this root, once per module.
        let id = module.0;
        let mut pending = vec![module];
        let mut seen = HashSet::new();
        while let Some((parent, deps)) = pending.pop() {
            if !seen.insert(*parent) { continue; }
            for (i, url) in deps.iter().enumerate() {
                let Some(dep) = self.modules.get(url.as_str()) else { return false };
                self.js.set_module_dependency(*parent, i, dep.0);
                pending.push(dep);
            }
        }
        if self.js.link_module(id, Some(&mut *self.host)).is_err() { return false; }
        if let Err(JsException::Thrown(e)) = self.js.evaluate_module(id, Some(&mut *self.host)) {
            let _ = self.js.with_context(Some(&mut *self.host), |cx| report_throw(cx, e));
        }
        let _ = self.js.run_microtasks_bounded(self.host.config.max_microtasks_per_turn, Some(&mut *self.host), report_throw);
        true
    }
}
