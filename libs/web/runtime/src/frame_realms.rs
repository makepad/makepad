//! Releases the windows no browsing context shows any more.
//!
//! A frame that is navigated or removed leaves its window, realm and document behind, and script
//! may still hold any of them: they live for exactly as long as something reachable refers to
//! them. The engine drops its own root of the realm (`Vm::drop_realm`); the host asks in one
//! collection between turns: what it holds of a retired window is taken out of its roots and
//! traced only once an *anchor* of it is reached. An anchor is a host object in a hidden property
//! of what everything of the window leads to (its `Object.prototype` and `Function.prototype`,
//! the window itself, the proxies other windows hold of it). A window that was reached is put
//! back as it was. One that was not is gone with that collection, and its document with the DOM
//! reap after it.
//!
//! The next window may get the id of a released realm, so nothing may name it any more: an object
//! that keeps the id of its realm is an anchor too.
use super::{switch_frame, FrameState};
use crate::custom_elements_js::CustomElementDef;
use crate::fetch_js::Capability;
use crate::frame_proxy::IsolatedRealm;
use crate::js_host::{host_parts, with_host, WebHost};
use crate::perf_observer_js::PerfObserverState;
use crate::ranges::DocSelection;
use crate::session::PageSession;
use crate::web_anim_js::WebAnimState;
use crate::web_apis::LiveMediaQuery;
use makepad_js::error::JsResult;
use makepad_js::module::{ImportName, ModuleId, ModuleRecord, ModuleStatus};
use makepad_js::value::FuncId;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsValue, NativeCallback, ObjId, PropFlags, RealmId};
use makepad_web_dom::{ListenerId, NodeId};
use std::collections::{BTreeMap, HashSet};

/// Set in the id of an anchor that stands for a frame; the others stand for a realm.
const OF_FRAME: u64 = 1 << 32;

/// The windows that were retired, and what releasing them needs.
#[derive(Default)]
pub(crate) struct RetiredRealms {
    /// The anchors' host class, and the hidden property that holds one.
    anchor: Option<(HostClassId, Atom)>,
    /// A window may have lost its browsing context since the last look.
    changed: bool,
    /// Retired windows something still refers to.
    held: usize,
    /// The heap bytes and the live nodes the last release left.
    left: Option<(usize, usize)>,
    /// What is out of the roots for the collection under way.
    parked: Vec<Parked>,
    /// The body of the modules whose window is released.
    no_module: Option<FuncId>,
    /// Above every load id of a frame that is forgotten: a late answer to one of its loads must
    /// not match a frame made since.
    pub(crate) next_load: u64,
}

/// A frame whose last window is a retired one.
struct LostFrame {
    state: FrameState,
    window_proxy: Option<ObjId>,
    location_proxies: Vec<ObjId>,
    fn_handler: Option<ObjId>,
    fn_proxies: Vec<((Option<NodeId>, ObjId), ObjId)>,
    ancestors: Option<(Option<NodeId>, ObjId)>,
    listeners: Vec<ListenerId>,
}

/// Everything the roots held of one retired window.
struct Parked {
    id: RealmId,
    iframe: NodeId,
    /// The document the frame's element is in, or was made by.
    container: NodeId,
    doc: NodeId,
    window: Option<ObjId>,
    /// The realm's, which the engine keeps all of the realm for.
    object_proto: ObjId,
    window_realm: IsolatedRealm,
    frame: Option<LostFrame>,
    modules: Vec<(usize, ModuleRecord)>,
    funcs: Vec<(FuncId, (NodeId, ObjId))>,
    objs: Vec<(ObjId, (NodeId, ObjId))>,
    frame_protos: Vec<((NodeId, &'static str), ObjId)>,
    natives: Vec<((RealmId, &'static str), ObjId)>,
    definitions: Vec<CustomElementDef>,
    constructors: Vec<(ObjId, (RealmId, String))>,
    when_defined: Vec<((RealmId, String), Capability)>,
    animations: WebAnimState,
    media_queries: BTreeMap<u64, LiveMediaQuery>,
    performance: PerfObserverState,
    crypto: Vec<(ObjId, ObjId)>,
    queue_sizes: Vec<((RealmId, usize), ObjId)>,
    selection: Option<DocSelection>,
    #[cfg(feature = "wasm")]
    wasm_protos: Vec<((RealmId, &'static str), ObjId)>,
    reached: bool,
}

/// Makes `holder` keep the window of `realm` for as long as it lives itself.
pub(crate) fn anchor_realm(vm: &mut Vm, h: &mut WebHost, holder: ObjId, realm: RealmId) {
    if realm.0 != 0 { anchor(vm, h, holder, u64::from(realm.0)); }
}

/// Makes `holder`, a proxy handler for the windows of `frame`, keep the last of them.
pub(crate) fn anchor_frame(vm: &mut Vm, h: &mut WebHost, holder: ObjId, frame: NodeId) {
    anchor(vm, h, holder, OF_FRAME | u64::from(frame.0.get()));
}

/// A native that all windows share. It belongs to the page's, so that no frame's window is kept for it.
pub(crate) fn shared_native(vm: &mut Vm, name: &str, length: u16, native: NativeCallback) -> ObjId {
    vm.in_realm(RealmId(0), |vm| vm.new_native_fn(name, length, native, false))
}

fn anchor(vm: &mut Vm, h: &mut WebHost, holder: ObjId, id: u64) {
    let (class, key) = *h.frames.retired.anchor.get_or_insert_with(|| (
        vm.register_host_class("WindowAnchor"), vm.atoms.new_private("window anchor".into())));
    let anchor = vm.alloc_host_object(None, class, id, vec![]);
    vm.define_value(holder, key, JsValue::from_obj(anchor), PropFlags::NONE);
}

impl RetiredRealms {
    #[inline]
    pub(crate) fn is_anchor(&self, class: HostClassId) -> bool { self.anchor.is_some_and(|a| a.0 == class) }

    /// A window may have lost its browsing context.
    pub(crate) fn note(&mut self) { self.changed = true; }

    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some((_, key)) = self.anchor { tr.mark_atom(key); }
        if let Some(body) = self.no_module { tr.mark_func(body); }
    }
}

impl WebHost {
    /// The windows no browsing context shows.
    fn retired_realms(&self) -> Vec<RealmId> {
        let frames = &self.frames;
        let mut retired: Vec<RealmId> = frames.isolated_realms.iter()
            .filter(|(&id, realm)| self.window_realm(realm.iframe) != Some(id)
                || !frames.by_iframe[&realm.iframe].active || !self.is_in_active_doc(realm.iframe))
            .map(|(&id, _)| id).collect();
        retired.sort_unstable_by_key(|id| id.0);
        retired
    }

    /// The realm of the window `iframe` shows, or showed last.
    fn window_realm(&self, iframe: NodeId) -> Option<RealmId> {
        self.frames.by_iframe.get(&iframe).and_then(|f| f.js).map(|js| js.realm_id)
    }

    /// Whether a release is worth its collection. One follows a window that was just retired,
    /// once the heap or the tree has grown by half since the last: its cost is spread over what
    /// was allocated meanwhile. Close to the node limit the tree alone decides.
    fn release_due(&mut self, heap_bytes: impl FnOnce() -> usize) -> bool {
        let frames = &mut self.frames;
        let retired = &mut frames.retired;
        if !retired.changed && retired.held == 0 { return false; }
        let nodes = self.page.dom.node_count();
        let left = retired.left.map_or(0, |l| l.1);
        let crowded = nodes > left && nodes >= left.midpoint(self.config.max_dom_nodes);
        if !retired.changed && !crowded { return false; }
        // Handlers of a frame on its way out still run in its window.
        if self.event_dispatch_depth != 0 || !frames.removed.is_empty() || !frames.unloading.is_empty()
            || !frames.terminating.is_empty() || !frames.firing_load.is_empty() || !frames.in_beforeunload.is_empty() { return false; }
        retired.changed = false;
        let held = self.retired_realms().len();
        self.frames.retired.held = held;
        if held == 0 { return false; }
        let bytes = heap_bytes();
        let (left_bytes, left_nodes) = *self.frames.retired.left.get_or_insert((bytes, nodes));
        crowded || bytes >= left_bytes + left_bytes / 2 || nodes >= left_nodes + left_nodes / 2
    }

    /// The collector reached the anchor `id`: what was parked with it is alive, and the frames
    /// in its document with it.
    pub(crate) fn trace_anchor(&mut self, id: u64, tr: &mut GcTracer<'_>) {
        let mut parked = std::mem::take(&mut self.frames.retired.parked);
        let mut reached: Vec<usize> = (0..parked.len()).filter(|&i| {
            let p = &parked[i];
            if id & OF_FRAME == 0 { u64::from(p.id.0) == id } else { p.frame.is_some() && u64::from(p.iframe.0.get()) == id & !OF_FRAME }
        }).collect();
        while let Some(i) = reached.pop() {
            if std::mem::replace(&mut parked[i].reached, true) { continue; }
            parked[i].trace(self, tr);
            let doc = parked[i].doc;
            reached.extend((0..parked.len()).filter(|&inner| parked[inner].container == doc));
        }
        self.frames.retired.parked = parked;
    }

    /// Frees the trees nothing holds, those a freed one held included.
    fn reap_released_documents(&mut self) {
        let mut before = usize::MAX;
        while self.page.dom.node_count() < before {
            before = self.page.dom.node_count();
            self.last_noop_reap = None;
            self.reap_detached_dom();
        }
    }
}

impl Parked {
    /// Takes what the roots hold of the retired window in `id`. Its modules get the body `no_module`.
    fn take(vm: &mut Vm, h: &mut WebHost, id: RealmId, no_module: FuncId) -> Self {
        vm.drop_realm(id);
        let window_realm = h.frames.isolated_realms.remove(&id).unwrap();
        let (iframe, doc) = (window_realm.iframe, window_realm.doc);
        let object_proto = vm.realm_ref(id).object_proto;
        let window = h.frames.obj_realms.get(&object_proto).map(|o| o.1);
        let of_window = |owner: &(NodeId, ObjId)| Some(owner.1) == window;

        let mut modules = Vec::new();
        for (i, record) in vm.modules.iter_mut().enumerate() {
            if h.frames.func_realms.get(&record.body_func).is_some_and(of_window) {
                let empty = empty_module(record.id, no_module);
                modules.push((i, std::mem::replace(record, empty)));
            }
        }
        let docs: HashSet<NodeId> = h.frames.frame_protos.keys().map(|k| k.0).filter(|&d| h.doc_realm_id(d) == id).collect();
        let frames = &mut h.frames;
        let funcs = frames.func_realms.extract_if(|_, o| of_window(o)).collect();
        let objs = frames.obj_realms.extract_if(|_, o| of_window(o)).collect();
        let frame_protos = frames.frame_protos.extract_if(|k, _| docs.contains(&k.0)).collect();
        let natives = frames.cross_origin_fns.extract_if(|k, _| k.0 == id).collect();

        let elements = &mut h.custom_elements;
        let definitions = elements.by_name.values_mut().flat_map(|defs| defs.extract_if(.., move |d| d.realm == id)).collect();
        let constructors = elements.by_ctor.extract_if(|_, d| d.0 == id).collect();
        let when_defined = elements.when_defined.extract_if(|k, _| k.0 == id).collect();

        let mut animations = WebAnimState::default();
        let animation_protos = ["Animation", "CSSAnimation", "CSSTransition"].map(|name| window_realm.proto(name));
        animations.anim_to_target.extend(h.web_anim.anim_to_target.extract_if(|_, a| animation_protos.contains(&vm.object_proto(a.1))));
        for anim in animations.anim_to_target.keys() {
            animations.ready_promises.extend(h.web_anim.ready_promises.remove_entry(anim));
            animations.finished_caps.extend(h.web_anim.finished_caps.remove_entry(anim));
            animations.anim_to_effect.extend(h.web_anim.anim_to_effect.remove_entry(anim));
        }
        animations.timeline_objs.extend(h.web_anim.timeline_objs.remove_entry(&id));

        let query_proto = window_realm.proto("MediaQueryList");
        let media_queries = h.media_queries.extract_if(.., |_, q| vm.object_proto(q.obj) == query_proto).collect();
        let own_crypto = h.frames.crypto_slot.and_then(|slot| window_realm.nav_slots.get(slot)?.as_obj());
        let crypto = h.sub.crypto.singletons.extract_if(.., |s| Some(s.0) == own_crypto).collect();
        let queue_sizes = h.writable_streams.strategies.as_mut()
            .map(|s| s.sizes.extract_if(|k, _| k.0 == id).collect()).unwrap_or_default();
        #[cfg(feature = "webgl")]
        crate::frame_proxy::set_webgl_protos(h, id, |_| None);

        let frame = h.window_realm(iframe).filter(|&r| r == id).and_then(|_| LostFrame::take(h, iframe));
        Self {
            id, iframe, container: h.owner_document(iframe), doc, window, object_proto, window_realm, frame, modules, funcs, objs, frame_protos, natives, definitions, constructors, when_defined,
            animations, media_queries, performance: h.sub.wiz.perf.split_off(id), crypto, queue_sizes,
            selection: h.frames.selections.take(doc),
            #[cfg(feature = "wasm")]
            wasm_protos: h.sub.wasm.realm_protos.extract_if(|k, _| k.0 == id).collect(),
            reached: false,
        }
    }

    fn trace(&self, h: &WebHost, tr: &mut GcTracer<'_>) {
        for obj in self.window.into_iter().chain([self.object_proto]) { tr.mark_obj(obj); }
        self.window_realm.trace(tr);
        for (_, module) in &self.modules { mark_module(module, tr); }
        for &(func, (_, window)) in &self.funcs { tr.mark_func(func); tr.mark_obj(window); }
        for &(obj, (_, window)) in &self.objs { tr.mark_obj(obj); tr.mark_obj(window); }
        for &(_, proto) in &self.frame_protos { tr.mark_obj(proto); }
        for &(_, native) in &self.natives { tr.mark_obj(native); }
        for def in &self.definitions { def.trace(tr); }
        for &(ctor, _) in &self.constructors { tr.mark_obj(ctor); }
        for (_, promise) in &self.when_defined { promise.trace(tr); }
        self.animations.trace(tr);
        for query in self.media_queries.values() { query.trace(tr); }
        self.performance.mark_all(tr);
        for &(crypto, subtle) in &self.crypto { tr.mark_obj(crypto); tr.mark_obj(subtle); }
        for &(_, size) in &self.queue_sizes { tr.mark_obj(size); }
        if let Some(selection) = &self.selection { selection.trace(tr); }
        #[cfg(feature = "wasm")]
        for &(_, proto) in &self.wasm_protos { tr.mark_obj(proto); }
        let Some(frame) = &self.frame else { return };
        frame.state.trace(tr);
        for obj in frame.window_proxy.into_iter().chain(frame.location_proxies.iter().copied()).chain(frame.fn_handler)
            .chain(frame.ancestors.map(|a| a.1)) { tr.mark_obj(obj); }
        for &((_, target), proxy) in &frame.fn_proxies { tr.mark_obj(target); tr.mark_obj(proxy); }
        for &id in &frame.listeners { h.events.trace(id, tr); }
    }

    /// Puts everything back where it was.
    fn put_back(self, vm: &mut Vm, h: &mut WebHost) {
        #[cfg(feature = "webgl")]
        crate::frame_proxy::set_webgl_protos(h, self.id, |page| self.window_realm.webgl_protos.iter().find(|p| p.0 == page).map(|p| p.1));
        for (i, module) in self.modules { vm.modules[i] = module; }
        h.frames.isolated_realms.insert(self.id, self.window_realm);
        h.frames.func_realms.extend(self.funcs);
        h.frames.obj_realms.extend(self.objs);
        h.frames.frame_protos.extend(self.frame_protos);
        h.frames.cross_origin_fns.extend(self.natives);
        for def in self.definitions { h.custom_elements.by_name.entry(def.name.clone()).or_default().push(def); }
        h.custom_elements.by_ctor.extend(self.constructors);
        h.custom_elements.when_defined.extend(self.when_defined);
        let (all, own) = (&mut h.web_anim, self.animations);
        all.anim_to_target.extend(own.anim_to_target);
        all.ready_promises.extend(own.ready_promises);
        all.finished_caps.extend(own.finished_caps);
        all.anim_to_effect.extend(own.anim_to_effect);
        all.timeline_objs.extend(own.timeline_objs);
        h.media_queries.extend(self.media_queries);
        h.sub.wiz.perf.absorb(self.performance);
        h.sub.crypto.singletons.extend(self.crypto);
        if let Some(s) = &mut h.writable_streams.strategies { s.sizes.extend(self.queue_sizes); }
        #[cfg(feature = "wasm")]
        h.sub.wasm.realm_protos.extend(self.wasm_protos);
        if let Some(selection) = self.selection { h.frames.selections.put_back(self.doc, selection); }
        if let Some(frame) = self.frame { frame.put_back(h, self.iframe); }
    }

    /// Nothing referred to the window: what is left are names for it.
    fn release(mut self, vm: &mut Vm, h: &mut WebHost) {
        // A list without its window's prototype can outlive it, with nobody left to tell.
        self.media_queries.retain(|_, q| vm.heap.is_live_obj(q.obj));
        for query in self.media_queries.values_mut() { (query.onchange, query.listeners) = (None, Vec::new()); }
        h.media_queries.extend(self.media_queries);
        h.sub.wiz.perf.forget_realm(self.id);
        h.console.forget_realm(self.id);
        h.frames.origin_realms.retain(|_, realm| *realm != self.id);
        h.frames.lex_owners.remove(&self.id);
        if let Some(window) = self.window { h.frames.by_window.remove(&window); }
        if let Some(frame) = self.frame {
            frame.forget(h, self.iframe);
            // Frames in its document that never had a window have no realm to go with.
            let inside: Vec<NodeId> = h.frames.by_iframe.iter().filter(|(_, f)| f.js.is_none()).map(|(&f, _)| f)
                .filter(|&f| h.owner_document(f) == self.doc).collect();
            for iframe in inside { if let Some(frame) = LostFrame::take(h, iframe) { frame.forget(h, iframe); } }
        }
        if h.page.dom.node(self.doc).is_some() { h.detached_roots.insert(self.doc); }
        h.frames.creation_urls.remove(&self.id);
        // Documents and nodes the window made for others are the page's from here on.
        h.documents.realms.retain(|_, realm| *realm != self.id);
        h.documents.node_realms.retain(|_, realm| *realm != self.id);
        h.custom_elements.forget_realm(self.id);
    }
}

impl LostFrame {
    fn take(h: &mut WebHost, iframe: NodeId) -> Option<Self> {
        let frames = &mut h.frames;
        let state = frames.by_iframe.remove(&iframe)?;
        let ctx = Some(iframe);
        let window_proxy = frames.window_proxies.remove(&ctx);
        if let Some(proxy) = window_proxy { frames.proxy_to_ctx.remove(&proxy); }
        Some(Self {
            state, window_proxy,
            location_proxies: frames.loc_proxy_to_ctx.extract_if(|_, c| *c == ctx).map(|e| e.0).collect(),
            fn_handler: frames.frame_fn_handlers.remove(&ctx),
            fn_proxies: frames.frame_fn_proxies.extract_if(|k, _| k.0 == ctx).collect(),
            ancestors: frames.ancestor_lists.remove(&ctx),
            listeners: h.events.frame_windows.remove(&iframe).unwrap_or_default(),
        })
    }

    fn put_back(self, h: &mut WebHost, iframe: NodeId) {
        let (frames, ctx) = (&mut h.frames, Some(iframe));
        frames.by_iframe.insert(iframe, self.state);
        if let Some(proxy) = self.window_proxy {
            frames.window_proxies.insert(ctx, proxy);
            frames.proxy_to_ctx.insert(proxy, ctx);
        }
        frames.loc_proxy_to_ctx.extend(self.location_proxies.into_iter().map(|p| (p, ctx)));
        frames.frame_fn_handlers.extend(self.fn_handler.map(|f| (ctx, f)));
        frames.frame_fn_proxies.extend(self.fn_proxies);
        frames.ancestor_lists.extend(self.ancestors.map(|a| (ctx, a)));
        if !self.listeners.is_empty() { h.events.frame_windows.insert(iframe, self.listeners); }
    }

    fn forget(self, h: &mut WebHost, iframe: NodeId) {
        h.frames.by_doc.remove(&self.state.doc);
        h.detached_roots.insert(self.state.doc);
        h.frames.retired.next_load = h.frames.retired.next_load.max(self.state.load_id.wrapping_add(1));
        if self.state.counting_load { h.actions.push(super::HostAction::FrameLoadRelease); }
        for id in self.listeners { h.events.remove(&mut h.page.dom, id); }
        h.frames.pending_images.remove(&iframe);
        h.frames.pending_setup.remove(&iframe);
        h.frames.popups.remove(&iframe);
    }
}

/// What a module of a released window leaves at its index.
fn empty_module(id: ModuleId, body_func: FuncId) -> ModuleRecord {
    ModuleRecord {
        id, url: "".into(), status: ModuleStatus::Evaluated, requests: Vec::new(), request_types: Vec::new(),
        request_attributes: Vec::new(), request_phases: Vec::new(), default_value: None, module_source: None, is_synthetic: false,
        resolved_deps: Vec::new(), slot_kinds: Vec::new(), import_entries: Vec::new(), local_exports: Vec::new(),
        indirect_exports: Vec::new(), star_exports: Vec::new(), hoisted_fns: Vec::new(), body_func, has_tla: false,
        async_eval: false, async_eval_order: 0, upvalues: Vec::new(), namespace: None, deferred_namespace: None,
        import_meta: None, dfs_index: 0, dfs_ancestor_index: 0, cycle_root: None, pending_async_deps: 0,
        async_parents: Vec::new(), top_level_cap: None, eval_error: None,
    }
}

/// `ModuleRecord::trace` of the engine.
fn mark_module(m: &ModuleRecord, tr: &mut GcTracer<'_>) {
    tr.mark_func(m.body_func);
    for &(_, func) in &m.hoisted_fns { tr.mark_func(func); }
    for &cell in &m.upvalues { tr.mark_upvalue(cell); }
    for obj in [m.namespace, m.deferred_namespace, m.import_meta, m.module_source].into_iter().flatten()
        .chain(m.top_level_cap.into_iter().flat_map(|(promise, resolve, reject)| [promise, resolve, reject])) { tr.mark_obj(obj); }
    for value in [m.eval_error, m.default_value].into_iter().flatten() { tr.mark_value(value); }
    let imported = m.import_entries.iter().map(|e| (e.local_name, e.import_name))
        .chain(m.indirect_exports.iter().map(|e| (e.export_name, e.import_name)));
    for (name, import) in imported {
        tr.mark_atom(name);
        if let ImportName::Named(name) = import { tr.mark_atom(name); }
    }
    for &(name, _) in &m.local_exports { tr.mark_atom(name); }
}

/// One collection that finds out which retired windows something still refers to. No script runs.
fn release(cx: &mut JsContext<'_>) -> JsResult<()> {
    let shown = with_host(cx, |vm, h| Ok(switch_frame(vm, h, None)))?;
    let no_module = match with_host(cx, |_, h| Ok(h.frames.retired.no_module))? {
        Some(body) => body,
        None => {
            let nothing = crate::cache_js::compile_function(cx, "(function(){})", "")?;
            with_host(cx, |vm, h| Ok(*h.frames.retired.no_module.insert(vm.closure_func(nothing).unwrap())))?
        }
    };
    // A collection the pacing asked for can be a minor one, which takes every old object and
    // root to be in place. The one that decides is a full one.
    if cx.vm.heap.gc_needed { cx.collect_garbage(); }
    cx.vm.heap.gc_needed = false;
    with_host(cx, |vm, h| {
        drop_retired_tasks(h);
        h.frames.retired.parked = h.retired_realms().into_iter().map(|id| Parked::take(vm, h, id, no_module)).collect();
        // Left by the last script that ran.
        (vm.last_exception, vm.native_new_target) = (JsValue::UNDEFINED, JsValue::UNDEFINED);
        Ok(())
    })?;
    cx.collect_garbage();
    let (vm, h) = host_parts(cx)?;
    let (held, free): (Vec<_>, Vec<_>) = std::mem::take(&mut h.frames.retired.parked).into_iter().partition(|p| p.reached);
    h.frames.retired.held = held.len();
    for p in held { p.put_back(vm, h); }
    for p in free {
        debug_assert!(!vm.heap.is_live_obj(p.object_proto), "the engine keeps a realm the host gave up");
        p.release(vm, h);
    }
    h.reap_released_documents();
    h.frames.retired.left = Some((vm.heap.stats().allocated_bytes, h.page.dom.node_count()));
    switch_frame(vm, h, shown);
    Ok(())
}

/// Drops the work that waits for a document no window shows: it never runs.
fn drop_retired_tasks(h: &mut WebHost) {
    let mut timers = std::mem::take(&mut h.timers);
    timers.retain_tasks(|task| h.frame_task_live(task));
    h.timers = timers;
    let mut crypto = std::mem::take(&mut h.sub.crypto);
    crypto.retain_tasks(|task| h.frame_task_live(task));
    h.sub.crypto = crypto;
    let mut codecs = std::mem::take(&mut h.sub.codecs);
    codecs.retain_tasks(|task| h.frame_task_live(task));
    h.sub.codecs = codecs;
    let mut frames = std::mem::take(&mut h.raf_queue);
    frames.retain(|f| f.2.is_none_or(|iframe| h.frames.by_iframe.get(&iframe).is_some_and(|s| s.active) && h.is_in_active_doc(iframe)));
    h.raf_queue = frames;
    let docs: Vec<NodeId> = h.retired_realms().iter().map(|id| h.frames.isolated_realms[id].doc).collect();
    for doc in docs { crate::gpu_bridge::release_document(h, doc); }
}

impl PageSession {
    /// At the end of a turn: frees the windows that frames left behind and nothing refers to,
    /// with their documents.
    pub(crate) fn release_retired_realms(&mut self) {
        let Some(js) = &mut self.js else { return };
        if self.in_after_turn || !self.host.release_due(|| js.heap_stats().allocated_bytes) { return; }
        if let Err(e) = js.with_context(Some(&mut self.host), release) { self.report_error(e); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RuntimeConfig, RuntimeEvent};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

    #[test]
    fn a_released_window_leaves_its_realm_to_the_next() {
        let mut page = PageSession::new(Size::new(800., 600.), RuntimeConfig::default());
        let mut run = |source: &str| {
            let command = if source.starts_with('<') { PageCommand::LoadHtml { html: source.into(), base_url: "https://home.test/".into() } }
                else { PageCommand::EvalJs { id: 1, source: source.into() } };
            for event in page.handle_command(command, &mut FixedTextMeasurer) {
                if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = event { assert!(ok, "{source}: {value}"); }
            }
            // Each release is due.
            (page.host.frames.retired.changed, page.host.frames.retired.left) = (true, Some((0, 0)));
            page.release_retired_realms();
            let mut realms: Vec<u16> = page.host.frames.isolated_realms.keys().map(|id| id.0).collect();
            realms.sort_unstable();
            realms
        };
        assert_eq!(run("<!doctype html><body>"), []);
        for _ in 0..5 {
            assert_eq!(run("document.body.append(document.createElement('iframe')); frames[0].made = 1"), [1]);
            assert_eq!(run("document.querySelector('iframe').remove()"), []);
        }
        assert_eq!(run("document.body.append(document.createElement('iframe')); var made = frames[0].eval('(() => Array)')"), [1]);
        assert_eq!(run("Object.setPrototypeOf(made, null); document.querySelector('iframe').remove()"), [1], "a function keeps the window it is of");
        assert_eq!(run("document.body.append(document.createElement('iframe')); if (made() === Array || made() === frames[0].Array) throw 1"), [1, 2]);
        assert_eq!(run("made = null"), [2]);
    }
}
