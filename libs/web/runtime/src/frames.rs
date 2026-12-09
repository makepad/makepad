#![forbid(unsafe_code)]
//! Child browsing contexts for `<iframe>` elements (`contentWindow`, `contentDocument`,
//! isolated Window realms, HTML/XML/XHTML loading and script execution).
use crate::dom_bindings::reserve;
use crate::events_js::EventInit;
use crate::fetch_worker::{FetchId, NavFetchJob, ResourceKind};
use crate::frames_nav::{ensure_frame_static, FrameJsRealm};
use crate::js_host::{accessor, arg, field, method, with_host, HostAction, HostClass, WebHost};
use crate::scripts::ReadyState;
use crate::session::{about_blank, Events, PageSession};
use crate::shadow_js::node_id;
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::{GlobalLexTable, Vm};
use makepad_js::{Atom, ErrorKind, GcTracer, JsContext, JsValue, ObjId};
use makepad_web_dom::{HtmlParser, NodeId};
use makepad_web_net::Url;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

#[path = "frames_scripts.rs"]
mod scripts;
#[path = "frames_meta.rs"]
mod frames_meta;
pub(crate) use frames_meta::{after_frame_script, clear_cross_origin_size, latch_responsive_meta, parser_meta_checkpoint};

pub(crate) const MAX_IFRAME_DEPTH: usize = 8;

/// A deferred script of a frame. Classic script ids and module graph ids come from separate
/// counters, so the kind is part of the key.
pub(crate) enum FrameDeferItem {
    Classic { id: u64, node: NodeId, url: Url },
    Module { graph_id: u64, node: NodeId },
}

impl FrameDeferItem {
    pub(crate) fn node(&self) -> NodeId {
        match self { Self::Classic { node, .. } | Self::Module { node, .. } => *node }
    }
}

/// A single child browsing context attached to an `<iframe>` element.
pub(crate) struct FrameState {
    pub iframe: NodeId,
    pub doc: NodeId,
    pub js: Option<FrameJsRealm>,
    pub url: Url,
    pub referrer: Option<String>,
    pub referrer_policy: makepad_web_net::ReferrerPolicy,
    pub(crate) referrer_source: (Option<Url>, makepad_web_net::ReferrerPolicy),
    pub active: bool,
    pub responsive_opted_in: bool,
    pub responsive_head_closed: bool,
    pub needs_responsive_measure: bool,
    pub last_non_responsive_size: Option<(bool, f32)>,
    pub global_lex: GlobalLexTable,
    pub load_id: u64,
    pub counting_load: bool,
    pub parser: Option<HtmlParser>,
    /// The browsing context name (`window.name`), kept across navigations of the frame.
    pub name: String,
    /// The document URL asked for by the frame's load in flight, for failure diagnostics.
    pub pending_doc_url: Option<Url>,
    /// The parser-blocking classic script being fetched: `(script id, element, URL)`.
    pub blocking_script: Option<(u64, NodeId, Url)>,
    /// `<script defer>` and parser-inserted module scripts in document order: they run after
    /// parsing, before `DOMContentLoaded`.
    pub defer_scripts: VecDeque<FrameDeferItem>,
    /// `<script async>` being fetched; each runs as soon as it arrives.
    pub async_scripts: HashMap<u64, (NodeId, Url)>,
    /// Arrived deferred script sources `(text, final URL)` or the load error, by script id.
    pub script_sources: HashMap<u64, Result<(String, String), String>>,
    /// Deferred scripts are being run (re-entrancy guard).
    pub pending_defer_drain: bool,
    /// `DOMContentLoaded` has fired for the current document.
    pub dcl_fired: bool,
    pub charset_name: &'static str,
    pub ready_state: ReadyState,
    pub trampolines: HashSet<ObjId>,
    pub loaded_key: Option<(Option<String>, Option<String>)>,
    /// Styles, sheets and the laid-out tree of the frame's document.
    pub render: crate::frame_render::FrameRenderState,
    /// The frame document's module map and import map, separate from the page's.
    pub modules: crate::modules_js::DocumentModules,
}

impl FrameState {
    pub(crate) fn window(&self) -> Option<ObjId> { self.js.map(|r| r.window) }
    pub(crate) fn location(&self) -> Option<ObjId> { self.js.map(|r| r.location) }

    fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(realm) = self.js {
            tr.mark_obj(realm.window);
            tr.mark_obj(realm.location);
            tr.mark_obj(realm.parent_window);
        }
        self.global_lex.trace(tr);
        for &t in &self.trampolines {
            tr.mark_obj(t);
        }
        self.modules.trace(tr);
    }

    /// Forgets every script load of the frame's current document.
    pub(crate) fn reset_scripts(&mut self) {
        self.blocking_script = None;
        self.defer_scripts.clear();
        self.async_scripts.clear();
        self.script_sources.clear();
        self.pending_defer_drain = false;
        self.dcl_fired = false;
        self.pending_doc_url = None;
        // The document's module loads go with it; their late responses find no owner.
        self.modules = Default::default();
    }

    /// The script elements the frame's loads still hold on to.
    fn script_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.blocking_script.iter().map(|b| b.1)
            .chain(self.defer_scripts.iter().map(FrameDeferItem::node))
            .chain(self.async_scripts.values().map(|a| a.0))
    }
}

#[derive(Default)]
pub(crate) struct FrameRegistry {
    pub root_global: Option<ObjId>,
    pub root_global_lex: GlobalLexTable,
    /// The top-level browsing context name (`window.name`).
    pub root_window_name: String,
    pub intrinsic_keys: Vec<Atom>,
    pub wrap_factory: Option<ObjId>,
    /// Makes a `requestAnimationFrame` callback of a child window run in that window's realm.
    pub raf_wrap_factory: Option<ObjId>,
    /// Web Storage of child documents with an opaque origin, by `(document, 0 = local / 1 = session)`.
    pub opaque_storage: HashMap<(NodeId, usize), BTreeMap<String, String>>,
    pub by_iframe: HashMap<NodeId, FrameState>,
    pub by_doc: HashMap<NodeId, NodeId>,
    pub by_window: HashMap<ObjId, NodeId>,
    pub active_frame: Option<NodeId>,
    pub discovered: HashSet<NodeId>,
    pub pending_setup: HashSet<NodeId>,
    pub root_trampolines: HashSet<ObjId>,
    pub func_realms: HashMap<makepad_js::value::FuncId, (NodeId, ObjId)>,
    pub obj_realms: HashMap<ObjId, (NodeId, ObjId)>,
    pub frame_protos: HashMap<(NodeId, &'static str), ObjId>,
    pub pending_images: HashMap<NodeId, (u64, HashSet<usize>)>,
    pub insertion_point_doc: Option<NodeId>,
}

impl FrameRegistry {
    pub(crate) fn root_global_or(&self, vm: &Vm) -> ObjId { self.root_global.unwrap_or(vm.global) }

    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(root) = self.root_global { tr.mark_obj(root); }
        self.root_global_lex.trace(tr);
        for &atom in &self.intrinsic_keys { tr.mark_atom(atom); }
        for &t in &self.root_trampolines { tr.mark_obj(t); }
        if let Some(f) = self.wrap_factory { tr.mark_obj(f); }
        if let Some(f) = self.raf_wrap_factory { tr.mark_obj(f); }
        for (&fid, &(_, win)) in &self.func_realms { tr.mark_func(fid); tr.mark_obj(win); }
        for (&obj, &(_, win)) in &self.obj_realms { tr.mark_obj(obj); tr.mark_obj(win); }
        for &proto in self.frame_protos.values() { tr.mark_obj(proto); }
        for frame in self.by_iframe.values() { frame.trace(tr); }
    }

    pub(crate) fn pin_roots(&self, pin: &mut impl FnMut(NodeId)) {
        for frame in self.by_iframe.values() {
            pin(frame.doc);
            if frame.active || frame.counting_load || frame.parser.is_some() {
                pin(frame.iframe);
            }
            for script in frame.script_nodes() {
                pin(script);
            }
            frame.modules.pin_nodes(pin);
        }
    }

    pub(crate) fn prune(&mut self, freed: &HashSet<NodeId>) {
        let drop_frames: Vec<NodeId> = self.by_iframe.keys().copied().filter(|n| freed.contains(n)).collect();
        for id in drop_frames {
            if let Some(frame) = self.by_iframe.remove(&id) {
                self.by_doc.remove(&frame.doc);
                if let Some(win) = frame.window() { self.by_window.remove(&win); }
            }
        }
        self.by_doc.retain(|doc, iframe| !freed.contains(doc) && !freed.contains(iframe));
        self.by_window.retain(|_, iframe| !freed.contains(iframe));
        self.frame_protos.retain(|(doc, _), _| !freed.contains(doc));
        self.pending_images.retain(|iframe, _| !freed.contains(iframe));
        self.opaque_storage.retain(|(doc, _), _| !freed.contains(doc));
        self.discovered.retain(|n| !freed.contains(n));
        self.pending_setup.retain(|n| !freed.contains(n));
    }

    pub(crate) fn frame_of_doc(&self, doc: NodeId) -> Option<NodeId> {
        self.by_doc.get(&doc).copied().filter(|id| self.by_iframe.get(id).is_some_and(|f| f.active))
    }

    pub(crate) fn doc_window(&self, doc: NodeId) -> Option<ObjId> {
        let iframe = self.by_doc.get(&doc)?;
        let frame = self.by_iframe.get(iframe)?;
        frame.window().filter(|_| frame.active)
    }

    pub(crate) fn doc_location(&self, doc: NodeId) -> Option<ObjId> {
        let iframe = self.by_doc.get(&doc)?;
        let frame = self.by_iframe.get(iframe)?;
        frame.location().filter(|_| frame.active)
    }

    pub(crate) fn doc_charset(&self, doc: NodeId) -> Option<&'static str> {
        let iframe = self.by_doc.get(&doc)?;
        Some(self.by_iframe.get(iframe)?.charset_name)
    }

    pub(crate) fn doc_ready_state(&self, doc: NodeId) -> Option<ReadyState> {
        let iframe = self.by_doc.get(&doc)?;
        Some(self.by_iframe.get(iframe)?.ready_state)
    }

    pub(crate) fn location_url(&self, id: u64) -> Option<&Url> {
        if id == 0 {
            return None;
        }
        let iframe = node_id(id);
        self.by_iframe.get(&iframe).map(|f| &f.url)
    }
}

impl WebHost {
    /// Whether scripts may run in `doc`: no `<iframe sandbox>` between it and the page (the
    /// flags pass down to nested frames) lacks the `allow-scripts` token.
    pub(crate) fn scripts_allowed(&self, mut doc: NodeId) -> bool {
        for _ in 0..=MAX_IFRAME_DEPTH + 1 {
            if doc == self.page.doc { return true; }
            let Some(&iframe) = self.frames.by_doc.get(&doc) else { return true };
            let sandbox = self.page.dom.get_attr(iframe, "sandbox");
            if sandbox.is_some_and(|s| !s.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("allow-scripts"))) { return false; }
            doc = self.page.dom.composed_root(iframe);
        }
        false
    }

    /// True when `doc` is the top-level document or a fully active (nested) child iframe document.
    pub(crate) fn is_active_doc(&self, mut doc: NodeId) -> bool {
        let mut depth = 0;
        while doc != self.page.doc {
            depth += 1;
            if depth > MAX_IFRAME_DEPTH + 1 { return false; }
            let Some(iframe) = self.frames.frame_of_doc(doc) else { return false };
            doc = self.page.dom.composed_root(iframe);
        }
        true
    }

    /// True when `node` is connected to the top-level document or an active child iframe document.
    pub(crate) fn is_in_active_doc(&self, node: NodeId) -> bool {
        let root = self.page.dom.composed_root(node);
        self.is_active_doc(root)
    }

    /// Layout is due for `doc`: the page's, and the frame's own when `doc` is a frame's.
    pub(crate) fn mark_layout_dirty_for(&mut self, doc: NodeId) {
        self.dirty.layout = true;
        if let Some(f) = self.frames.frame_of_doc(doc).and_then(|f| self.frames.by_iframe.get_mut(&f)) {
            f.render.dirty_layout = true;
        }
    }

    /// The browsing-context nesting depth of `doc` (`0` for the top-level document).
    pub(crate) fn frame_depth(&self, mut doc: NodeId) -> usize {
        let mut depth = 0;
        while let Some(&iframe) = self.frames.by_doc.get(&doc) {
            depth += 1;
            if depth > MAX_IFRAME_DEPTH {
                break;
            }
            doc = self.owner_document(iframe);
        }
        depth
    }
}

const SKIP_INTRINSICS: &[&str] = &[
    "window", "self", "globalThis", "document", "top", "parent", "frames",
    "frameElement", "location", "length", "origin", "isSecureContext",
    "name", "localStorage", "sessionStorage", "opener",
];

/// Installs `HTMLIFrameElement` APIs, `window.frameElement` and the realm trampoline;
/// [`snapshot_intrinsics`] takes the pristine global keys once every API is in.
pub(crate) fn install(cx: &mut JsContext<'_>) -> JsResult<()> {
    let mark = cx.root_mark();
    let invoke = cx.vm.new_native_fn("__frameInvoke", 5, frame_trampoline, false);
    cx.root(JsValue::from_obj(invoke));
    let factory_src = "(function(invoke){return function(id,fn){return function(){return new.target?invoke(id,fn,new.target,arguments,true):invoke(id,fn,this,arguments,false);};};})";
    let factory_val = eval_raw(cx, factory_src, "<frame-factory>")?;
    cx.root(factory_val);
    let factory = cx.call(factory_val, JsValue::UNDEFINED, &[JsValue::from_obj(invoke)])?;
    cx.root(factory);
    with_host(cx, |_, h| { h.frames.wrap_factory = factory.as_obj(); Ok(()) })?;
    let raf_invoke = cx.vm.new_native_fn("__rafInvoke", 4, raf_trampoline, false);
    cx.root(JsValue::from_obj(raf_invoke));
    let raf_src = "(function(invoke){return function(id,loadId,fn){return function(ts){return invoke(id,loadId,fn,ts);};};})";
    let raf_val = eval_raw(cx, raf_src, "<raf-factory>")?;
    cx.root(raf_val);
    let raf_factory = cx.call(raf_val, JsValue::UNDEFINED, &[JsValue::from_obj(raf_invoke)])?;
    cx.root_reset(mark);
    with_host(cx, |vm, h| {
        h.frames.raf_wrap_factory = raf_factory.as_obj();
        method(vm, vm.global, "requestAnimationFrame", 1, frame_aware_raf);
        field(vm, vm.global, "frameElement", JsValue::NULL);
        frames_meta::install(vm,h);
        let proto = h.protos["HTMLIFrameElement"];
        accessor(vm, proto, "contentWindow", Some(get_content_window), None);
        accessor(vm, proto, "contentDocument", Some(get_content_document), None);
        accessor(vm, proto, "srcdoc", Some(|cx, t, _| iframe_attr(cx, t, "srcdoc")), Some(|cx, t, a| set_iframe_attr(cx, t, "srcdoc", arg(a, 0))));
        accessor(vm, proto, "frameBorder", Some(|cx,t,_| iframe_attr(cx,t,"frameborder")),
            Some(|cx,t,a| set_iframe_attr(cx,t,"frameborder",arg(a,0))));
        for key in ["width", "height", "allow", "referrerPolicy", "loading"] {
            let get_cb: makepad_js::NativeCallback = match key {
                "width" => |cx, t, _| iframe_attr(cx, t, "width"),
                "height" => |cx, t, _| iframe_attr(cx, t, "height"),
                "allow" => |cx, t, _| iframe_attr(cx, t, "allow"),
                "referrerPolicy" => |cx, t, _| iframe_attr(cx, t, "referrerpolicy"),
                _ => |cx, t, _| iframe_attr(cx, t, "loading"),
            };
            let set_cb: makepad_js::NativeCallback = match key {
                "width" => |cx, t, a| set_iframe_attr(cx, t, "width", arg(a, 0)),
                "height" => |cx, t, a| set_iframe_attr(cx, t, "height", arg(a, 0)),
                "allow" => |cx, t, a| set_iframe_attr(cx, t, "allow", arg(a, 0)),
                "referrerPolicy" => |cx, t, a| set_iframe_attr(cx, t, "referrerpolicy", arg(a, 0)),
                _ => |cx, t, a| set_iframe_attr(cx, t, "loading", arg(a, 0)),
            };
            accessor(vm, proto, key, Some(get_cb), Some(set_cb));
        }
        h.frames.root_global = Some(vm.global);
        Ok(())
    })
}

/// Snapshots the pristine keys of the top-level global that every child window copies. Runs
/// after the last API of the realm is installed (3D graphics, WebAudio, workers, WebCodecs),
/// so a frame's window has `WebGL2RenderingContext`, `AudioContext`, `createImageBitmap` and
/// the rest as the page's does. Keys pushed before (by their installers) stay, once each.
pub(crate) fn snapshot_intrinsics(cx: &mut JsContext<'_>) -> JsResult<()> {
    with_host(cx, |vm, h| {
        let skip: HashSet<Atom> = SKIP_INTRINSICS.iter().map(|s| vm.atoms.intern(s)).collect();
        let mut seen = HashSet::new();
        let keys = std::mem::take(&mut h.frames.intrinsic_keys).into_iter().chain(vm.own_keys(vm.global));
        h.frames.intrinsic_keys = keys.filter(|k| !skip.contains(k) && seen.insert(*k)).collect();
        Ok(())
    })
}

fn eval_raw(cx: &mut JsContext<'_>, source: &str, filename: &str) -> JsResult<JsValue> {
    let vm = &mut *cx.vm;
    let name = vm.heap.alloc_string(filename.into());
    let func = makepad_js::parser::parse_script(source, &mut vm.atoms)
        .and_then(|(ast, root)| makepad_js::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, name))
        .map_err(|e| vm.throw_error(ErrorKind::SyntaxError, &e.message))?;
    let script = vm.alloc_script_closure(func);
    let global = JsValue::from_obj(vm.global);
    cx.call(JsValue::from_obj(script), global, &[])
}

fn iframe_attr(cx: &mut JsContext<'_>, t: JsValue, attr: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        Ok(vm.new_string(h.page.dom.get_attr(n, attr).unwrap_or("")))
    })
}

fn set_iframe_attr(cx: &mut JsContext<'_>, t: JsValue, attr: &str, val: JsValue) -> JsResult<JsValue> {
    let value = if attr == "srcdoc" { crate::trusted_types_js::verify_html(cx, val, "HTMLIFrameElement srcdoc")? }
        else { cx.to_string(val)?.to_string() };
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        crate::custom_elements_js::set_attr(h, n, attr, Some(&value));
        if attr == "frameborder" { h.dirty.hints = true; }
        crate::elem_bindings::changed(h, n, attr);
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn get_content_window_pub(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    get_content_window(cx, t, a)
}
pub(crate) fn get_content_document_pub(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    get_content_document(cx, t, a)
}
fn is_frame_el(e: &makepad_web_dom::ElementData) -> bool { e.is_html("iframe") || e.is_html("frame") }

fn get_content_window(cx: &mut JsContext<'_>, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !h.page.dom.element_data(n).is_some_and(is_frame_el)
            || !h.is_in_active_doc(n)
            || h.frames.pending_setup.contains(&n)
        {
            return Ok(JsValue::NULL);
        }
        let Some(win) = ensure_frame(vm, h, n)?.and_then(|f| f.window()) else { return Ok(JsValue::NULL) };
        Ok(JsValue::from_obj(win))
    })
}

fn get_content_document(cx: &mut JsContext<'_>, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !h.page.dom.element_data(n).is_some_and(is_frame_el)
            || !h.is_in_active_doc(n)
            || h.frames.pending_setup.contains(&n)
        {
            return Ok(JsValue::NULL);
        }
        let Some(doc) = ensure_frame(vm, h, n)?.map(|f| f.doc) else { return Ok(JsValue::NULL) };
        let caller = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
        if !h.document_origin(caller).same_origin(&h.document_origin(doc)) { return Ok(JsValue::NULL); }
        Ok(h.wrap_node(vm, doc))
    })
}

/// Switches the active global object and script lexical environment to `target`
/// (`None` = top-level document, `Some(iframe)` = child iframe), returning the previous frame.
pub(crate) fn switch_frame(vm: &mut Vm, h: &mut WebHost, target: Option<NodeId>) -> Option<NodeId> {
    let prev = h.frames.active_frame;
    if prev == target {
        return prev;
    }
    let saved_lex = std::mem::take(&mut vm.global_lex);
    match prev {
        None => h.frames.root_global_lex = saved_lex,
        Some(id) => {
            if let Some(frame) = h.frames.by_iframe.get_mut(&id) {
                frame.global_lex = saved_lex;
            }
        }
    }
    let next = target.and_then(|id| {
        let frame = h.frames.by_iframe.get_mut(&id)?;
        Some((id, frame.window()?, std::mem::take(&mut frame.global_lex)))
    });
    if let Some((id, window, lex)) = next {
        vm.global = window;
        vm.global_lex = lex;
        h.frames.active_frame = Some(id);
    } else {
        vm.global = h.frames.root_global_or(vm);
        vm.global_lex = std::mem::take(&mut h.frames.root_global_lex);
        h.frames.active_frame = None;
    }
    vm.bump_global_lex_epoch();
    prev
}

/// The child frame whose Window `t` is (`None` = top-level), else the frame of the running script.
pub(crate) fn window_receiver_frame(vm: &Vm, h: &WebHost, t: JsValue) -> Option<NodeId> {
    if let Some(obj) = t.as_obj() {
        if let Some(&f) = h.frames.by_window.get(&obj) { return Some(f); }
        if obj == h.frames.root_global_or(vm) { return None; }
    }
    h.frames.active_frame.or_else(|| crate::frames_nav::caller_doc(vm, h).and_then(|d| h.frames.frame_of_doc(d)))
}

/// Runs `f` with `target`'s realm active (`Some(None)` = top-level, `None` = the current realm),
/// restoring the previous realm even when `f` throws.
pub(crate) fn with_frame<'c, R>(
    cx: &mut JsContext<'c>, target: Option<Option<NodeId>>, f: impl FnOnce(&mut JsContext<'c>) -> JsResult<R>,
) -> JsResult<R> {
    let Some(frame) = target else { return f(cx) };
    let prev = with_host(cx, |vm, h| Ok(switch_frame(vm, h, frame)))?;
    let result = f(cx);
    let _ = with_host(cx, |vm, h| { switch_frame(vm, h, prev); Ok(()) });
    result
}

/// `requestAnimationFrame` of every Window: a child window's callback runs in its own realm
/// and is dropped once that document is gone.
fn frame_aware_raf(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a, 0);
    let target = with_host(cx, |vm, h| {
        if !vm.is_callable(cb) { return Err(vm.type_error("Expected a frame callback")); }
        if h.raf_queue.len() >= h.config.max_timers { return Err(vm.range_error("Frame callback limit exceeded")); }
        let id = loop {
            let id = h.fresh_id() as u32;
            if id != 0 && !h.raf_queue.iter().chain(&h.raf_running).any(|p| p.0 == id) { break id; }
        };
        let Some(iframe) = window_receiver_frame(vm, h, t) else {
            h.raf_queue.push_back((id, cb.as_obj().unwrap()));
            return Ok((id, None));
        };
        let live = h.frames.by_iframe.get(&iframe).filter(|f| f.active && h.is_in_active_doc(iframe)).map(|f| f.load_id);
        Ok((id, live.map(|load_id| (iframe, load_id, h.frames.raf_wrap_factory))))
    })?;
    let (id, Some((iframe, load_id, Some(factory)))) = target else { return Ok(JsValue::number(f64::from(target.0))) };
    let mark = cx.root_mark();
    cx.root(cb);
    let args = [JsValue::number(f64::from(iframe.0.get())), JsValue::number(load_id as f64), cb];
    let wrapped = cx.call(JsValue::from_obj(factory), JsValue::UNDEFINED, &args);
    cx.root_reset(mark);
    if let Some(obj) = wrapped?.as_obj() {
        with_host(cx, |_, h| { h.raf_queue.push_back((id, obj)); Ok(()) })?;
    }
    Ok(JsValue::number(f64::from(id)))
}

fn raf_trampoline(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let raw_id = arg(a, 0).as_number().unwrap_or(0.) as u64;
    if raw_id == 0 { return Ok(JsValue::UNDEFINED); }
    let iframe = node_id(raw_id);
    let load_id = arg(a, 1).as_number().unwrap_or(0.) as u64;
    let (cb, ts) = (arg(a, 2), arg(a, 3));
    let live = with_host(cx, |_, h| Ok(h.frames.by_iframe.get(&iframe)
        .is_some_and(|f| f.active && f.load_id == load_id) && h.is_in_active_doc(iframe)))?;
    if !live { return Ok(JsValue::UNDEFINED); }
    with_frame(cx, Some(Some(iframe)), |cx| {
        let global = JsValue::from_obj(cx.vm.global);
        cx.call(cb, global, &[ts])
    })
}

fn frame_trampoline(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let raw_id = arg(a, 0).as_number().unwrap_or(0.) as u64;
    let target = (raw_id != 0).then(|| node_id(raw_id));
    let func = arg(a, 1);
    let receiver = arg(a, 2);
    let args_obj = arg(a, 3);
    let is_construct = arg(a, 4).as_bool().unwrap_or(false);
    let argc = if args_obj.is_object() { cx.length_of(args_obj)? } else { 0 };
    let mut call_args = Vec::with_capacity(argc);
    let mark = cx.root_mark();
    cx.root(func);
    cx.root(receiver);
    for i in 0..argc {
        let v = cx.get_index(args_obj, i)?;
        cx.root(v);
        call_args.push(v);
    }
    let prev = with_host(cx, |vm, h| Ok(switch_frame(vm, h, target)))?;
    let result = if is_construct {
        cx.construct(func, &call_args, receiver)
    } else {
        cx.call(func, receiver, &call_args)
    };
    let _ = with_host(cx, |vm, h| {
        switch_frame(vm, h, prev);
        Ok(())
    });
    cx.root_reset(mark);
    result
}

/// Allocates a fresh Window object populated with intrinsics and per-frame properties.
fn install_frame_window(vm: &mut Vm, h: &mut WebHost, iframe: NodeId, doc: NodeId, parent_window: ObjId) {
    let root = h.frames.root_global_or(vm);
    let win_proto = crate::html_interfaces::make_frame_window_proto(vm, h, doc);
    let window = vm.alloc_ordinary(Some(win_proto));
    let mark = vm.temp_roots.len();
    vm.temp_roots.push(JsValue::from_obj(window));
    let keys = h.frames.intrinsic_keys.clone();
    for key in keys {
        if let Some((SlotValue::Data(v), flags)) = vm.get_own(root, key) {
            vm.define_value(window, key, v, flags);
        }
    }
    let location = h.alloc(vm, HostClass::Location, u64::from(iframe.0.get()), vec![]);
    vm.temp_roots.push(location);
    let loc_obj = location.as_obj().unwrap();
    let doc_val = h.wrap_node(vm, doc);
    let frame_val = h.wrap_node(vm, iframe);
    let win_val = JsValue::from_obj(window);
    for key in ["window", "self", "globalThis", "frames"] {
        field(vm, window, key, win_val);
    }
    field(vm, window, "document", doc_val);
    field(vm, window, "parent", JsValue::from_obj(parent_window));
    field(vm, window, "top", JsValue::from_obj(root));
    let frame_origin = h.document_origin(doc);
    let parent_origin = h.document_origin(h.owner_document(iframe));
    let origin = vm.new_string(&frame_origin.to_string());
    field(vm, window, "origin", origin);
    // Secure only when the frame's own URL is and every ancestor is (Secure Contexts §3.1).
    let parent_secure = crate::js_host::own(vm, parent_window, "isSecureContext").as_bool().unwrap_or(false);
    let url = &h.frames.by_iframe[&iframe].url;
    let trustworthy = makepad_web_net::is_potentially_trustworthy(url) || url.scheme() == "about"
        || (url.scheme() == "file" && h.page.is_file);
    field(vm, window, "isSecureContext", JsValue::from_bool(trustworthy && parent_secure));
    field(vm, window, "frameElement", if frame_origin.same_origin(&parent_origin) { frame_val } else { JsValue::NULL });
    field(vm, window, "opener", JsValue::NULL);
    // Storage ids carry the document (`id >> 1`) and the area (`id & 1`); `0`/`1` stay the top-level's.
    let doc_bits = u64::from(doc.0.get()) << 1;
    for (key, area) in [("localStorage", 0), ("sessionStorage", 1)] {
        let storage = h.alloc(vm, HostClass::Storage, doc_bits | area, vec![]);
        vm.temp_roots.push(storage);
        field(vm, window, key, storage);
    }
    crate::frames_nav::install_frame_location_accessor(vm, window, location, iframe);
    crate::frames_nav::install_frame_constructors(vm, h, root, window, iframe, doc);
    crate::events_extra::install_window_event_accessor(vm, window);
    vm.temp_roots.truncate(mark);
    h.frames.by_window.insert(window, iframe);
    h.frames.by_iframe.get_mut(&iframe).unwrap().js = Some(FrameJsRealm { window, location: loc_obj, parent_window });
}

/// Ensures an active `FrameState` exists for a connected `<iframe>`.
pub(crate) fn ensure_frame<'a>(vm: &mut Vm, h: &'a mut WebHost, iframe: NodeId) -> JsResult<Option<&'a FrameState>> {
    if !h.is_in_active_doc(iframe) { return Ok(None); }
    if h.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.js.is_some()) {
        return Ok(h.frames.by_iframe.get(&iframe));
    }
    reserve(vm, h, 4)?;
    if !ensure_frame_static(h, iframe) { return Ok(None); }
    let parent_doc = h.owner_document(iframe);
    let parent_window = h.frames.doc_window(parent_doc).unwrap_or_else(|| h.frames.root_global_or(vm));
    let doc = h.frames.by_iframe[&iframe].doc;
    install_frame_window(vm, h, iframe, doc, parent_window);
    Ok(h.frames.by_iframe.get(&iframe))
}

/// Replaces raw JS closures installed directly on a window (`None` = root, `Some` = iframe) with realm-switching trampolines.
pub(crate) fn wrap_frame_globals(cx: &mut JsContext<'_>, target: Option<NodeId>) -> JsResult<()> {
    let (factory, window, candidates) = with_host(cx, |vm, h| {
        let Some(factory) = h.frames.wrap_factory else { return Ok((None, None, Vec::new())) };
        let (win, trampolines) = match target {
            None => (h.frames.root_global_or(vm), &h.frames.root_trampolines),
            Some(iframe) => {
                let Some(frame) = h.frames.by_iframe.get(&iframe) else { return Ok((None, None, Vec::new())) };
                let Some(win) = frame.window() else { return Ok((None, None, Vec::new())) };
                (win, &frame.trampolines)
            }
        };
        let mut list = Vec::new();
        for key in vm.own_keys(win) {
            if let Some((SlotValue::Data(v), flags)) = vm.get_own(win, key) {
                if let Some(obj) = v.as_obj() {
                    if vm.closure_func(obj).is_some() && !trampolines.contains(&obj) {
                        list.push((key, v, flags));
                    }
                }
            }
        }
        Ok((Some(factory), Some(win), list))
    })?;
    let (Some(factory), Some(win)) = (factory, window) else { return Ok(()) };
    if candidates.is_empty() { return Ok(()); }
    let mark = cx.root_mark();
    let id_val = JsValue::number(target.map_or(0., |id| f64::from(id.0.get())));
    for (key, fn_val, flags) in candidates {
        cx.root(fn_val);
        let wrapped = cx.call(JsValue::from_obj(factory), JsValue::UNDEFINED, &[id_val, fn_val])?;
        cx.root(wrapped);
        with_host(cx, |vm, h| {
            if let Some(obj) = wrapped.as_obj() {
                match target {
                    None => { h.frames.root_trampolines.insert(obj); }
                    Some(iframe) => if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
                        frame.trampolines.insert(obj);
                        h.frames.obj_realms.insert(obj, (frame.doc, win));
                    },
                }
            }
            vm.define_value(win, key, wrapped, flags);
            Ok(())
        })?;
    }
    cx.root_reset(mark);
    Ok(())
}

/// Evaluates classic script source inside `iframe`'s realm and wraps its global closures.
pub(crate) fn eval_in_frame(cx: &mut JsContext<'_>, iframe: NodeId, source: &str, filename: &str) -> JsResult<()> {
    crate::frames_nav::eval_in_frame_value(cx, iframe, source, filename).map(|_| ())
}

/// Called when a subtree is inserted into an active document.
pub(crate) fn connected_subtree(h: &mut WebHost, root: NodeId) {
    if let Some(iframe) = h.frames.frame_of_doc(h.owner_document(root)) {
        parser_meta_checkpoint(h, iframe, false);
    }
    let iframes: Vec<NodeId> = std::iter::once(root)
        .chain(h.page.dom.descendants(root))
        .filter(|&n| h.page.dom.element_data(n).is_some_and(is_frame_el))
        .collect();
    for iframe in iframes {
        h.frames.discovered.insert(iframe);
        h.actions.push(HostAction::FrameNavigate(iframe));
    }
}

/// Called when a subtree is removed from its parent.
pub(crate) fn disconnected_subtree(h: &mut WebHost, root: NodeId) {
    let iframes: Vec<NodeId> = std::iter::once(root)
        .chain(h.page.dom.descendants(root))
        .filter(|&n| h.frames.by_iframe.contains_key(&n))
        .collect();
    for iframe in iframes {
        if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
            frame.active = false;
            h.events.detached_frame_docs.insert(frame.doc);
            frame.load_id = frame.load_id.wrapping_add(1);
            frame.parser = None;
            frame.reset_scripts();
            frame.loaded_key = None;
            if frame.counting_load {
                frame.counting_load = false;
                h.actions.push(HostAction::FrameLoadRelease);
            }
        }
        h.frames.pending_images.remove(&iframe);
        h.frames.discovered.remove(&iframe);
        h.frames.pending_setup.remove(&iframe);
    }
}

/// Called when an attribute on an element changes.
pub(crate) fn attr_changed(h: &mut WebHost, node: NodeId, key: &str) {
    if matches!(key, "name" | "content") && h.page.dom.element_data(node).is_some_and(|e| e.is_html("meta")) {
        if let Some(iframe) = h.frames.frame_of_doc(h.owner_document(node)) { latch_responsive_meta(h, iframe); }
    }
    if key == "name" && h.page.dom.element_data(node).is_some_and(is_frame_el) {
        let name = h.page.dom.get_attr(node, "name").unwrap_or("").to_owned();
        if let Some(frame) = h.frames.by_iframe.get_mut(&node).filter(|f| f.active) { frame.name = name; }
    }
    if matches!(key, "src" | "srcdoc")
        && h.page.dom.element_data(node).is_some_and(|e| e.is_html("iframe"))
        && h.is_in_active_doc(node)
    {
        if let Some(frame) = h.frames.by_iframe.get_mut(&node) {
            frame.loaded_key = None;
        }
        h.actions.push(HostAction::FrameNavigate(node));
    }
}

/// Discovers parser-inserted `<iframe>`/`<frame>` elements in `doc`.
pub(crate) fn discover_iframes(h: &mut WebHost, doc: NodeId) {
    let found: Vec<NodeId> = h.page.dom.descendants(doc)
        .filter(|&n| h.page.dom.element_data(n).is_some_and(is_frame_el) && !h.frames.discovered.contains(&n))
        .collect();
    for iframe in found {
        h.frames.discovered.insert(iframe);
        h.actions.push(HostAction::FrameNavigate(iframe));
    }
}

impl PageSession {
    pub(crate) fn release_frame_load(&mut self, iframe: NodeId) {
        if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
            if frame.counting_load {
                frame.counting_load = false;
                self.outstanding = self.outstanding.saturating_sub(1);
            }
        }
    }

    pub(crate) fn ensure_frame_for_navigation(&mut self, iframe: NodeId) -> bool {
        if let Some(js) = &mut self.js {
            js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, h| Ok(ensure_frame(vm, h, iframe)?.is_some())))
                .unwrap_or(false)
        } else {
            ensure_frame_static(&mut self.host, iframe)
        }
    }

    /// Asks for a frame's document; `false` when it was not sent (the frame may try again).
    /// Frame documents have a budget of their own, so a page's pictures never starve its frames.
    pub(crate) fn submit_frame_doc(&mut self, iframe: NodeId, load_id: u64, mut job: NavFetchJob, events: &mut Events) -> bool {
        if self.config.max_subresources == 0 || self.frame_requested >= self.config.max_subresources {
            crate::session::console(events, format!("too many frame documents on one page, left out: {}", job.url));
            return false;
        }
        self.frame_requested += 1;
        job.nav_id = self.nav_id;
        job.fetch_id = FetchId(self.handle());
        clear_cross_origin_size(&mut self.host, iframe, &job.url);
        let fetch_id = job.fetch_id;
        let method = job.method.clone();
        let iframe_id = u64::from(iframe.0.get());
        if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) { frame.pending_doc_url = Some(job.url.clone()); }
        self.devtools_net_asked(fetch_id.0, ResourceKind::FrameDoc { iframe_id, load_id }, &job.url);
        match self.worker.submit_frame_nav(job, iframe_id, load_id) {
            Ok(()) => {
                self.a11y.on_net_start(fetch_id, &method);
                self.host.frames.by_iframe.get_mut(&iframe).unwrap().counting_load = true;
                self.outstanding += 1;
                true
            }
            Err(error) => {
                self.devtools.net.failed(fetch_id.0, &error);
                crate::session::console(events, error);
                false
            }
        }
    }

    pub(crate) fn navigate_iframe(&mut self, iframe: NodeId, events: &mut Events) {
        if self.pending.is_some() || !self.host.is_in_active_doc(iframe) {
            return;
        }
        let srcdoc = self.host.page.dom.get_attr(iframe, "srcdoc").map(str::to_owned);
        let src = self.host.page.dom.get_attr(iframe, "src").map(|s| s.trim().to_owned());
        let key = (srcdoc.clone(), src.clone());
        if self.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.loaded_key.as_ref() == Some(&key)) {
            return;
        }
        if !self.ensure_frame_for_navigation(iframe) { return; }
        self.release_frame_load(iframe);
        let source = self.host.frame_referrer_source(Some(iframe), self.host.owner_document(iframe));
        let load_id = {
            let frame = self.host.frames.by_iframe.get_mut(&iframe).unwrap();
            frame.load_id = frame.load_id.wrapping_add(1);
            frame.parser = None;
            frame.reset_scripts();
            frame.referrer_source = source;
            frame.loaded_key = Some(key);
            frame.load_id
        };
        self.host.frames.pending_images.remove(&iframe);
        if let Some(html) = srcdoc {
            let parent_base = self.host.document_base(self.host.owner_document(iframe));
            let url = Url::parse("about:srcdoc").unwrap_or(parent_base);
            self.install_frame_doc(iframe, load_id, &html, url, "text/html", "UTF-8", false, None, events);
            return;
        }
        let Some(src) = src.filter(|s| !s.is_empty()) else {
            // Initial about:blank already exists synchronously; fire iframe load only if parser-inserted or explicitly empty.
            self.fire_node(iframe, "load", "Event", false, false, EventInit::default(), events);
            return;
        };
        if src.eq_ignore_ascii_case("about:blank") {
            self.install_frame_doc(iframe, load_id, "", about_blank(), "text/html", "UTF-8", false, None, events);
            return;
        }
        let parent_doc = self.host.owner_document(iframe);
        let parent_base = self.host.document_base(parent_doc);
        let Ok(url) = Url::parse_with_base(&src, &parent_base) else { return };
        if url.scheme() == "javascript" {
            let code = crate::session::percent_decoded(url.path());
            self.set_fuel(self.config.script_ops_budget);
            let mut html_result = None;
            if let Some(js) = &mut self.js {
                if let Ok(opt) = js.with_context(Some(&mut self.host), |cx| {
                    crate::frames_nav::eval_in_frame_value(cx, iframe, &code, &url.to_string())
                }) {
                    html_result = opt;
                }
                self.record_ops();
            }
            if let Some(html) = html_result {
                let doc_url = self.host.frames.by_iframe.get(&iframe).map(|f| f.url.clone()).unwrap_or(url);
                self.install_frame_doc(iframe, load_id, &html, doc_url, "text/html", "UTF-8", false, None, events);
            } else {
                self.fire_node(iframe, "load", "Event", false, false, EventInit::default(), events);
            }
            return;
        }
        let mut job = self.host.doc_nav(parent_doc, url);
        job.referrer_policy = self.host.frames.by_iframe[&iframe].referrer_source.1;
        job.user_activated = false;
        // A load that was never sent is not this frame's: a later reconciliation tries again.
        if !self.submit_frame_doc(iframe, load_id, job, events) {
            if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) { f.loaded_key = None; }
        }
    }

    pub(crate) fn navigate_iframe_url(&mut self, iframe: NodeId, url: Url, events: &mut Events) {
        let Some(frame) = self.host.frames.by_iframe.get(&iframe) else { return };
        let job = self.host.doc_nav(frame.doc, url);
        crate::frames_nav::navigate_iframe_job(self, iframe, job, events);
    }
}
