#![forbid(unsafe_code)]
//! Child browsing contexts for `<iframe>` elements (`contentWindow`, `contentDocument`,
//! isolated Window realms, HTML/XML/XHTML loading and script execution).
use crate::charset;
use crate::dom_bindings::reserve;
use crate::dom_extra_js::parse_xml;
use crate::events_js::EventInit;
use crate::fetch_worker::{DecodedPayload, FetchId, NavFetchJob, ResourceKind};
use crate::frames_nav::{ensure_frame_static, reset_frame_doc_static, FrameJsRealm};
use crate::js_host::{accessor, arg, field, with_host, HostAction, HostClass, WebHost};
use crate::page::DocMeta;
use crate::scripts::ReadyState;
use crate::session::{about_blank, Events, PageSession};
use crate::shadow_js::node_id;
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::{GlobalLexTable, Vm};
use makepad_js::{Atom, ErrorKind, GcTracer, JsContext, JsValue, ObjId, ObjectKind};
use makepad_web_dom::{HtmlParser, Namespace, NodeId, ParseStep};
use makepad_web_net::{RequestMode, Url};
use std::collections::{HashMap, HashSet};

pub(crate) const MAX_IFRAME_DEPTH: usize = 8;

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
    pub global_lex: GlobalLexTable,
    pub load_id: u64,
    pub counting_load: bool,
    pub parser: Option<HtmlParser>,
    pub blocking_script: Option<(u64, NodeId)>,
    pub charset_name: &'static str,
    pub ready_state: ReadyState,
    pub trampolines: HashSet<ObjId>,
    pub loaded_key: Option<(Option<String>, Option<String>)>,
    /// Styles, sheets and the laid-out tree of the frame's document.
    pub render: crate::frame_render::FrameRenderState,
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
    }
}

#[derive(Default)]
pub(crate) struct FrameRegistry {
    pub root_global: Option<ObjId>,
    pub root_global_lex: GlobalLexTable,
    pub intrinsic_keys: Vec<Atom>,
    pub wrap_factory: Option<ObjId>,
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
            if let Some((_, script)) = frame.blocking_script {
                pin(script);
            }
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
    "window", "self", "globalThis", "document", "top", "parent", "frames", "frameElement", "location", "length",
];

/// Installs `HTMLIFrameElement` APIs, `window.frameElement`, the realm trampoline,
/// and snapshots the pristine intrinsic keys on the top-level global.
pub(crate) fn install(cx: &mut JsContext<'_>) -> JsResult<()> {
    let invoke = cx.vm.new_native_fn("__frameInvoke", 5, frame_trampoline, false);
    let factory_src = "(function(invoke){return function(id,fn){return function(){return new.target?invoke(id,fn,new.target,arguments,true):invoke(id,fn,this,arguments,false);};};})";
    let factory_val = eval_raw(cx, factory_src, "<frame-factory>")?;
    let factory = cx.call(factory_val, JsValue::UNDEFINED, &[JsValue::from_obj(invoke)])?;
    with_host(cx, |vm, h| {
        h.frames.wrap_factory = factory.as_obj();
        field(vm, vm.global, "frameElement", JsValue::NULL);
        let proto = h.protos["HTMLIFrameElement"];
        accessor(vm, proto, "contentWindow", Some(get_content_window), None);
        accessor(vm, proto, "contentDocument", Some(get_content_document), None);
        accessor(vm, proto, "srcdoc", Some(|cx, t, _| iframe_attr(cx, t, "srcdoc")), Some(|cx, t, a| set_iframe_attr(cx, t, "srcdoc", arg(a, 0))));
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
        let skip: HashSet<Atom> = SKIP_INTRINSICS.iter().map(|s| vm.atoms.intern(s)).collect();
        h.frames.intrinsic_keys = vm.own_keys(vm.global).into_iter().filter(|k| !skip.contains(k)).collect();
        Ok(())
    })
}

fn eval_raw(cx: &mut JsContext<'_>, source: &str, filename: &str) -> JsResult<JsValue> {
    let vm = &mut *cx.vm;
    let name = vm.heap.alloc_string(filename.into());
    let func = makepad_js::parser::parse_script(source, &mut vm.atoms)
        .and_then(|(ast, root)| makepad_js::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, name))
        .map_err(|e| vm.throw_error(ErrorKind::SyntaxError, &e.message))?;
    let script = vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::Closure {
        func, upvalues: vec![], home_object: None, field_init: None, is_arrow: false,
    });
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
    let window = vm.alloc_object(Some(win_proto), ObjectKind::Ordinary);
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
    field(vm, window, "frameElement", frame_val);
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
                    if matches!(vm.heap.obj(obj).kind, ObjectKind::Closure { .. }) && !trampolines.contains(&obj) {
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
            frame.blocking_script = None;
            frame.loaded_key = None;
            if frame.counting_load {
                frame.counting_load = false;
                h.actions.push(HostAction::FrameLoadRelease);
            }
        }
        h.frames.discovered.remove(&iframe);
        h.frames.pending_setup.remove(&iframe);
    }
}

/// Called when an attribute on an element changes.
pub(crate) fn attr_changed(h: &mut WebHost, node: NodeId, key: &str) {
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

    pub(crate) fn submit_frame_doc(&mut self, iframe: NodeId, load_id: u64, mut job: NavFetchJob, events: &mut Events) {
        if self.requested >= self.config.max_subresources {
            crate::session::console(events, format!("too many subresources on one page, left out: {}", job.url));
            return;
        }
        self.requested += 1;
        job.nav_id = self.nav_id;
        job.fetch_id = FetchId(self.handle());
        let fetch_id = job.fetch_id;
        let method = job.method.clone();
        let iframe_id = u64::from(iframe.0.get());
        self.devtools_net_asked(fetch_id.0, ResourceKind::FrameDoc { iframe_id, load_id }, &job.url);
        match self.worker.submit_frame_nav(job, iframe_id, load_id) {
            Ok(()) => {
                self.a11y.on_net_start(fetch_id, &method);
                self.host.frames.by_iframe.get_mut(&iframe).unwrap().counting_load = true;
                self.outstanding += 1;
            }
            Err(error) => {
                self.devtools.net.failed(fetch_id.0, &error);
                crate::session::console(events, error);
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
            frame.blocking_script = None;
            frame.referrer_source = source;
            frame.loaded_key = Some(key);
            frame.load_id
        };
        if let Some(html) = srcdoc {
            let parent_base = self.host.document_base(self.host.owner_document(iframe));
            let url = Url::parse("about:srcdoc").unwrap_or(parent_base);
            self.install_frame_doc(iframe, load_id, &html, url, "text/html", "UTF-8", false, None, events);
            return;
        }
        let Some(src) = src.filter(|s| !s.is_empty()) else {
            // Initial about:blank already exists synchronously; fire iframe load only if parser-inserted or explicitly empty.
            self.fire(Some(iframe), "load", "Event", false, false, EventInit::default(), events);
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
                self.fire(Some(iframe), "load", "Event", false, false, EventInit::default(), events);
            }
            return;
        }
        let mut job = self.host.doc_nav(parent_doc, url);
        job.referrer_policy = self.host.frames.by_iframe[&iframe].referrer_source.1;
        job.user_activated = false;
        self.submit_frame_doc(iframe, load_id, job, events);
    }

    pub(crate) fn navigate_iframe_url(&mut self, iframe: NodeId, url: Url, events: &mut Events) {
        let Some(frame) = self.host.frames.by_iframe.get(&iframe) else { return };
        let job = self.host.doc_nav(frame.doc, url);
        crate::frames_nav::navigate_iframe_job(self, iframe, job, events);
    }

    pub(crate) fn complete_frame_doc(&mut self, iframe_id: u64, load_id: u64, result: Result<DecodedPayload, String>, events: &mut Events) {
        let iframe = node_id(iframe_id);
        let valid = self.host.frames.by_iframe.get(&iframe)
            .is_some_and(|f| f.active && f.load_id == load_id);
        // Superseding or detaching the frame already released the stale load.
        if !valid { return; }
        // Keep counting_load true until parsing & child scripts finish (don't decrement yet!).
        let Ok(DecodedPayload::Bytes { bytes, headers, content_type, final_url, .. }) = result else {
            self.release_frame_load(iframe);
            self.fire(Some(iframe), "load", "Event", false, false, EventInit::default(), events);
            return;
        };
        let mime = crate::frames_nav::sniff_mime(content_type.as_deref(), &final_url);
        let meta = DocMeta::from_response(&headers, &bytes, content_type.as_deref(), None, Default::default(), &final_url);
        let is_xml = matches!(mime.as_str(), "application/xml" | "text/xml" | "application/xhtml+xml" | "image/svg+xml");
        let text = if is_xml || mime == "text/html" || mime.is_empty() {
            charset::decode_html(&bytes, content_type.as_deref())
        } else {
            format!("<!doctype html><pre>{}</pre>", crate::session::escape(&charset::decode_text(&bytes, content_type.as_deref())))
        };
        self.install_frame_doc(iframe, load_id, &text, final_url, &mime, meta.charset_name, is_xml, Some(meta.referrer_policy), events);
    }

    pub(crate) fn install_frame_doc(
        &mut self,
        iframe: NodeId,
        load_id: u64,
        source: &str,
        url: Url,
        mime: &str,
        charset_name: &'static str,
        is_xml: bool,
        policy: Option<makepad_web_net::ReferrerPolicy>,
        events: &mut Events,
    ) {
        let page_doc = self.document;
        let reset = if let Some(js) = &mut self.js {
            js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, h| {
                let Some(parent) = h.frames.by_iframe.get(&iframe).and_then(|f| f.js).map(|r| r.parent_window)
                    else { return Ok(None) };
                reserve(vm, h, 1)?;
                let doc = reset_frame_doc_static(h, iframe, load_id, url, mime, charset_name, is_xml);
                if let Some(doc) = doc { install_frame_window(vm, h, iframe, doc, parent); }
                Ok(doc)
            })).ok().flatten()
        } else {
            reset_frame_doc_static(&mut self.host, iframe, load_id, url, mime, charset_name, is_xml)
        };
        let Some(doc) = reset else {
            self.release_frame_load(iframe);
            return;
        };
        if let Some(policy) = policy {
            self.host.frames.by_iframe.get_mut(&iframe).unwrap().referrer_policy = policy;
        }
        if is_xml {
            let max = self.config.max_dom_nodes;
            if let Err(msg) = parse_xml(&mut self.host.page.dom, &mut self.host.documents, doc, source, max) {
                let freed = self.host.page.dom.descendants(doc).collect();
                self.host.documents.prune(&freed);
                while let Some(c) = self.host.page.dom.first_child(doc) {
                    self.host.page.dom.detach(c);
                    self.host.page.dom.free_subtree(c);
                }
                let err_el = self.host.page.dom.create_element(Namespace::Html, "parsererror");
                let text = self.host.page.dom.create_text(&msg);
                let _ = self.host.page.dom.append_child(err_el, text);
                let _ = self.host.page.dom.append_child(doc, err_el);
            }
            self.finish_frame_load(iframe, load_id, page_doc, events);
            return;
        }
        let mut parser = HtmlParser::new(doc);
        parser.set_max_nodes(Some(self.config.max_dom_nodes));
        parser.set_scripting(self.config.enable_js);
        parser.feed(source);
        parser.set_eof();
        if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
            frame.parser = Some(parser);
        }
        self.resume_frame_parser(iframe, load_id, events);
    }

    fn resume_frame_parser(&mut self, iframe: NodeId, load_id: u64, events: &mut Events) {
        let page_doc = self.document;
        while self.document == page_doc {
            let step = {
                let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) else { return };
                if !frame.active || frame.load_id != load_id || frame.blocking_script.is_some() {
                    return;
                }
                let Some(parser) = frame.parser.as_mut() else { return };
                let step = parser.step(&mut self.host.page.dom);
                step
            };
            let frame_doc = self.host.frames.by_iframe[&iframe].doc;
            crate::events_js::parser_handlers_for(&mut self.host, frame_doc);
            match step {
                ParseStep::NeedInput => break,
                ParseStep::Done => {
                    if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
                        frame.parser = None;
                    }
                    self.finish_frame_load(iframe, load_id, page_doc, events);
                    break;
                }
                ParseStep::ExecuteScript(n) => {
                    let already = self.host.page.dom.element_data(n).is_some_and(|e| e.already_started);
                    if self.config.enable_js && !already {
                        self.host.page.dom.set_script_flags(n, true, true);
                        let is_classic = crate::scripts::is_classic_script(&self.host.page.dom, n)
                            && !self.host.page.dom.has_attr(n, "nomodule");
                        if is_classic {
                            if let Some(src) = self.host.page.dom.get_attr(n, "src").map(str::to_owned) {
                                let src = src.trim();
                                if !src.is_empty() {
                                    let (doc, url) = {
                                        let f = &self.host.frames.by_iframe[&iframe];
                                        (f.doc, f.url.clone())
                                    };
                                    let base = crate::frames_nav::frame_base(&self.host.page.dom, doc, &url);
                                    if let Ok(script_url) = Url::parse_with_base(src, &base) {
                                        let script_id = self.handle();
                                        if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) {
                                            f.blocking_script = Some((script_id, n));
                                        }
                                        let kind = ResourceKind::FrameScript {
                                            iframe_id: u64::from(iframe.0.get()), load_id, script_id,
                                        };
                                        if self.fetch_subresource(kind, script_url, RequestMode::NoCors, events) {
                                            return;
                                        }
                                        if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) {
                                            f.blocking_script = None;
                                        }
                                    } else {
                                        self.host.page.pending_script_errors.push_back(n);
                                    }
                                } else {
                                    self.host.page.pending_script_errors.push_back(n);
                                }
                            } else {
                                let code = self.host.page.dom.text_content(n);
                                self.run_frame_script(iframe, n, &code, events);
                                if self.document != page_doc { return; }
                            }
                        }
                    }
                    if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) {
                        if let Some(p) = f.parser.as_mut() { p.script_done(); }
                    }
                }
            }
        }
    }

    fn run_frame_script(&mut self, iframe: NodeId, script_node: NodeId, source: &str, events: &mut Events) {
        self.set_fuel(self.config.script_ops_budget);
        let Some(js) = &mut self.js else { return };
        let (doc, url) = self.host.frames.by_iframe.get(&iframe).map(|f| (f.doc, f.url.to_string())).unwrap_or((self.host.page.doc, String::new()));
        let old = self.host.current_script.replace((doc, script_node));
        if let Some((_, p)) = old { self.host.pinned_nodes.push(p); }
        let prev_ip = self.host.frames.insertion_point_doc.replace(doc);
        self.stats.scripts_executed += 1;
        let result = js.with_context(Some(&mut self.host), |cx| eval_in_frame(cx, iframe, source, &url));
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.host.frames.insertion_point_doc = prev_ip;
        self.host.current_script = old;
        if old.is_some() { self.host.pinned_nodes.pop(); }
        self.microtasks(events);
        self.after_turn(events);
    }

    pub(crate) fn complete_frame_script(
        &mut self, iframe_id: u64, load_id: u64, script_id: u64, result: Result<DecodedPayload, String>, events: &mut Events,
    ) {
        self.outstanding = self.outstanding.saturating_sub(1);
        let iframe = node_id(iframe_id);
        let (doc, script_node) = {
            let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) else { return };
            if !frame.active || frame.load_id != load_id { return; }
            match frame.blocking_script {
                Some((sid, node)) if sid == script_id => { frame.blocking_script = None; (frame.doc, node) }
                _ => return,
            }
        };
        let page_doc = self.document;
        if let Ok(DecodedPayload::Bytes { bytes, content_type, .. }) = result {
            let source = charset::decode_text(&bytes, content_type.as_deref());
            self.run_frame_script(iframe, script_node, &source, events);
            if self.document != page_doc { return; }
            if self.host.page.dom.node(script_node).is_some() {
                let prev_ip = self.host.frames.insertion_point_doc.replace(doc);
                self.fire(Some(script_node), "load", "Event", false, false, EventInit::default(), events);
                self.host.frames.insertion_point_doc = prev_ip;
            }
        } else if self.host.page.dom.node(script_node).is_some() {
            self.fire(Some(script_node), "error", "Event", false, false, EventInit::default(), events);
        }
        if self.document != page_doc { return; }
        if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
            if frame.active && frame.load_id == load_id {
                if let Some(p) = frame.parser.as_mut() { p.script_done(); }
            }
        }
        self.resume_frame_parser(iframe, load_id, events);
    }

    fn finish_frame_load(&mut self, iframe: NodeId, load_id: u64, page_doc: u64, events: &mut Events) {
        let Some((doc, win)) = self.host.frames.by_iframe.get_mut(&iframe)
            .filter(|f| f.active && f.load_id == load_id)
            .map(|f| {
                f.ready_state = ReadyState::Interactive;
                (f.doc, f.window())
            }) else { return };
        crate::events_js::parser_handlers_for(&mut self.host, doc);
        discover_iframes(&mut self.host, doc);
        self.fire(Some(doc), "DOMContentLoaded", "Event", true, false, EventInit::default(), events);
        if self.document != page_doc { return; }
        if crate::media_js::discover_frame_images(self, iframe, doc, load_id, events) {
            return;
        }
        crate::frames_nav::complete_frame_load(self, iframe, load_id, win, page_doc, events);
    }
}
