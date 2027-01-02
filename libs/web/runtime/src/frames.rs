#![forbid(unsafe_code)]
//! Child browsing contexts for `<iframe>` elements (`contentWindow`, `contentDocument`,
//! isolated Window realms, HTML/XML/XHTML loading and script execution).
use crate::dom_bindings::reserve;
use crate::events_js::EventInit;
use crate::fetch_worker::{FetchId, NavFetchJob, ResourceKind};
use crate::frames_nav::{ensure_frame_static, FrameJsRealm};
use crate::html_controls::{get_string, reflected_attrs};
use crate::js_host::{accessor, arg, field, method, node_parts, host_parts, with_host, HostAction, HostClass, WebHost, WrapperKind};
use crate::scripts::ReadyState;
use crate::session::{about_blank, Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_web_net::RequestDestination;
use makepad_js::vm::{GlobalLexTable, Vm};
use makepad_js::{Atom, ErrorKind, GcTracer, JsContext, JsValue, ObjId, PropFlags, RealmId};
use makepad_web_css::{FastMap, FastSet};
use makepad_web_dom::{ElementData, HtmlParser, NodeId};
use makepad_web_net::{Origin, Url};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

#[path = "frames_scripts.rs"]
mod scripts;
#[path = "frames_meta.rs"]
mod frames_meta;
#[path = "frame_realms.rs"]
mod frame_realms;
pub(crate) use frame_realms::{anchor_frame, anchor_realm, shared_native};
pub(crate) use frames_meta::{after_frame_script, body_exists, clear_cross_origin_size, latch_responsive_meta, parser_meta_checkpoint};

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

/// The `srcdoc` and address attributes a frame's document came from.
pub(crate) type FrameKey = (Option<String>, Option<String>);

/// A single child browsing context attached to an `<iframe>` element.

pub(crate) struct FrameState {
    pub iframe: NodeId,
    pub doc: NodeId,
    pub raf_serial: u64,
    pub js: Option<FrameJsRealm>,
    /// Persistent `LocationProxy` membrane for this browsing context (kept across navigations).
    pub location_proxy: Option<ObjId>,
    pub url: Url,
    /// `location.ancestorOrigins` of the shown document (`None` = hidden by a referrer policy).
    pub(crate) ancestor_origins: Vec<Option<Origin>>,
    /// A navigation to an address that holds no document (`about:srcdoc`): an opaque error page.
    pub(crate) error_page: bool,
    /// The document whose script asked for the next `location` navigation.
    pub(crate) nav_source: Option<NodeId>,
    /// Fragment navigations not yet announced, as `(old URL, new URL)`.
    pub(crate) fragment_changes: VecDeque<(Url, Url)>,
    /// Document origin latched while connected (kept after detach so same-origin WindowProxy stays readable and cross-origin stays blocked).
    pub origin: Origin,
    pub referrer: Option<String>,
    pub referrer_policy: makepad_web_net::ReferrerPolicy,
    pub coep: makepad_web_net::CrossOriginEmbedderPolicy,
    pub(crate) referrer_source: (Option<Url>, makepad_web_net::ReferrerPolicy),
    pub active: bool,
    /// Whether the document shown is still the initial `about:blank`; its history entry is
    /// replaced, never added to.
    pub(crate) initial_document: bool,
    /// The element's attributes have been processed once: a later `javascript:` URL that
    /// returns no document is no longer the initial insertion, which alone announces `load`.
    pub(crate) processed: bool,
    /// Whether the element said `allowfullscreen` when this document was made.
    /// What the element's `allow` said as the document was made.
    pub(crate) container_policy: crate::doc_policy::ContainerPolicy,
    pub responsive_opted_in: bool,
    pub responsive_head_closed: bool,
    pub needs_responsive_measure: bool,
    pub last_non_responsive_size: Option<(bool, f32)>,
    pub global_lex: GlobalLexTable,
    pub load_id: u64,
    pub inline_document: Option<std::sync::Arc<str>>,
    pub remote: Option<(crate::embedded_navigation::FrameRequestId, Option<makepad_web_types::SurfaceId>)>,
    pub counting_load: bool,
    /// The load whose `Link` header named icons and style sheets, and how many are still to come.
    pub(crate) held_links: (u64, usize),
    /// The load whose document went out of sight, on its way out.
    pub(crate) hidden: Option<u64>,
    /// The load whose `load` event waits for child frames.
    pub(crate) waits_for_frames: Option<u64>,
    pub parser: Option<HtmlParser>,
    /// A new parser from document.open() keeps its Document and network load.
    pub(crate) open_serial: u64,
    /// An iframe opened from its own element load handler must not fire it again.
    pub(crate) firing_element_load: bool,
    pub(crate) suppress_element_load: bool,
    /// The browsing context name (`window.name`), kept across navigations of the frame.
    pub name: String,
    /// What the next document is made of, where its URL alone does not tell.
    pub next: crate::frames_nav::NextDocument,
    /// Tells the documents the frame has shown apart in its history, across reloads of each.
    pub document: u64,
    /// The markup an `about:srcdoc` document was made of.
    pub srcdoc: Option<std::rc::Rc<str>>,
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
    pub script_sources: HashMap<u64, Result<crate::scripts::ExternalScript, String>>,
    /// Deferred scripts are being run (re-entrancy guard).
    pub pending_defer_drain: bool,
    /// `DOMContentLoaded` has fired for the current document.
    pub dcl_fired: bool,
    pub charset_name: &'static str,
    pub ready_state: ReadyState,
    pub timing: crate::page::NavTimingMarks,
    pub loaded_key: Option<FrameKey>,
    /// When the window was made, which is its place in `window[i]`: a move keeps it.
    pub(crate) order: u64,
    /// The window is that of an initial `about:blank` nothing was loaded over or announced on:
    /// the first document, if it is of the same origin, takes it over (HTML "create and
    /// initialize a Document object").
    pub(crate) window_reusable: bool,
    /// Styles, sheets and the laid-out tree of the frame's document.
    pub render: Box<crate::frame_render::FrameRenderState>,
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
        if let Some(p) = self.location_proxy { tr.mark_obj(p); }
        self.global_lex.trace(tr);
        self.modules.trace(tr);
    }

    /// Whether icons or style sheets its `Link` header named are still to come.
    pub(crate) fn waits_for_links(&self) -> bool { self.held_links.0 == self.load_id && self.held_links.1 > 0 }

    /// Forgets every script load of the frame's current document.
    pub(crate) fn reset_scripts(&mut self) {
        self.firing_element_load = false;
        self.suppress_element_load = false;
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
    pub remote_parent: Option<ObjId>,
    pub popup_proxies: HashMap<u64, crate::session::navigation::PopupProxy>,
    pub popup_source: Option<ObjId>,
    pub outbound: Vec<crate::site_wire::FrameMessage>,
    pub root_global: Option<ObjId>,
    pub root_global_lex: GlobalLexTable,
    /// Whose script lexicals each realm's table holds: a frame and its document, or the page.
    pub(crate) lex_owners: HashMap<RealmId, Option<(NodeId, NodeId)>>,
    /// Outer windows belong to browsing contexts and survive replacing their inner realms.
    pub window_proxies: HashMap<Option<NodeId>, ObjId>,
    pub root_location_proxy: Option<ObjId>,
    /// The `ancestorOrigins` object last handed out per browsing context, and its document.
    pub(crate) ancestor_lists: HashMap<Option<NodeId>, (Option<NodeId>, ObjId)>,
    /// Maps every `WindowProxy` to its browsing context (`None` = top-level, `Some(iframe)` = child).
    pub proxy_to_ctx: HashMap<ObjId, Option<NodeId>>,
    /// Maps every `LocationProxy` to its browsing context.
    pub loc_proxy_to_ctx: HashMap<ObjId, Option<NodeId>>,
    /// Isolated ECMAScript + WebIDL realms for cross-origin and opaque-sandboxed iframes.
    pub isolated_realms: HashMap<RealmId, crate::frame_proxy::IsolatedRealm>,
    /// Origin -> isolated `RealmId` mapping (top-level origin stays on `RealmId(0)`).
    pub origin_realms: HashMap<Origin, RealmId>,
    /// Functions made once per realm: what cross-origin objects hand out, and `document.location`'s.
    pub cross_origin_fns: HashMap<(RealmId, &'static str), ObjId>,
    /// Pristine Realm-0 WebIDL objects snapshotted before any page script runs.
    pub pristine_objs: HashMap<ObjId, crate::frame_proxy::PristineObj>,
    /// Members a script binding replaced with a function of its own, to the native it wraps.
    /// A frame's realm gets the native: a script function belongs to its realm and is not
    /// cloned into another.
    pub wrapped_natives: HashMap<ObjId, ObjId>,
    /// The URL each realm's document was made with.
    pub(crate) creation_urls: HashMap<RealmId, Url>,
    /// Each document's `Selection`.
    pub(crate) selections: crate::ranges::Selections,
    pub pristine_root_props: Vec<(Atom, SlotValue, PropFlags)>,
    /// Windows made by `window.open`, by their hidden frame element.
    pub popups: HashMap<NodeId, crate::frames_nav::Popup>,
    /// `<iframe loading=lazy>` not yet near the view: the attributes it waits to load and
    /// the base URL they were written against.
    pub lazy: HashMap<NodeId, (FrameKey, Url)>,
    /// Whether this session hosts `window.open` windows itself.
    pub hosted_popups: bool,
    pub joint: crate::frames_nav::JointHistory,
    /// Frames whose `beforeunload` is running: their own navigations are ignored until it returns.
    pub(crate) in_beforeunload: HashSet<NodeId>,
    /// The documents hearing `beforeunload`, `pagehide` or `unload`: no window opens meanwhile,
    /// and `document.open` leaves them alone.
    pub(crate) terminating: Vec<NodeId>,
    /// Who opened a frame or window that `window.open` found by its name.
    pub(crate) openers: HashMap<NodeId, Option<NodeId>>,
    /// Frames whose window is hearing `load` and `pageshow`: not yet completely loaded.
    pub(crate) firing_load: HashSet<NodeId>,
    /// The `Refresh` header a frame's document came with, until that document has loaded.
    pub(crate) refresh_headers: HashMap<NodeId, String>,
    /// The top-level browsing context name (`window.name`).
    pub root_window_name: String,
    pub intrinsic_keys: Vec<Atom>,
    /// Transparent realm-switching `Proxy` handlers per target browsing context (`None` = root).
    pub frame_fn_handlers: HashMap<Option<NodeId>, ObjId>,
    /// Cached realm-switching `Proxy` per `(target_ctx, target_fn)` returned across `WindowProxy`.
    pub frame_fn_proxies: HashMap<(Option<NodeId>, ObjId), ObjId>,
    /// Makes a `requestAnimationFrame` callback of a child window run in that window's realm.
    pub raf_wrap_factory: Option<ObjId>,
    /// Web Storage of child documents with an opaque origin, by `(document, 0 = local / 1 = session)`.
    pub opaque_storage: HashMap<(NodeId, usize), BTreeMap<String, String>>,
    pub by_iframe: FastMap<NodeId, FrameState>,
    pub by_doc: FastMap<NodeId, NodeId>,
    pub by_window: HashMap<ObjId, NodeId>,
    pub active_frame: Option<NodeId>,
    pub discovered: HashSet<NodeId>,
    /// `<object>`s whose document did not load show their content instead; each holds a failed
    /// entry of the picture tables, which is what layout reads.
    pub failed_objects: HashMap<NodeId, usize>,
    pub pending_setup: HashSet<NodeId>,
    pub func_realms: HashMap<makepad_js::value::FuncId, (NodeId, ObjId)>,
    pub obj_realms: HashMap<ObjId, (NodeId, ObjId)>,
    pub frame_protos: HashMap<(NodeId, &'static str), ObjId>,
    pub pending_images: HashMap<NodeId, (u64, HashSet<usize>)>,
    /// What the documents' policies refused and is still to be reported.
    pub(crate) reporting: crate::csp::Reporting,
    /// Frames taken out of their document, with the load each was on: their windows still
    /// have `pagehide` and `unload` to hear.
    pub removed: Vec<(NodeId, u64)>,
    /// The elements and documents of the removed or closing frames whose `pagehide` and
    /// `unload` are being heard: all still count as active for as long as they run.
    pub unloading: Vec<NodeId>,
    pub insertion_point_doc: Option<NodeId>,
    /// The child frame whose realm the next microtask checkpoint runs in: set by the frame's
    /// task, or by settling a promise the frame's document asked for.
    pub checkpoint_frame: Option<NodeId>,
    /// `window.crypto` in [`WebHost::nav_slots`].
    pub crypto_slot: Option<usize>,
    /// The windows of documents that frames have left.
    pub(crate) retired: frame_realms::RetiredRealms,
}

/// The browsing context a task or a pending host promise belongs to: `frame` (`None` = the
/// top-level document) showing `doc`. Once another document takes its place or the frame is
/// removed, the task's document is gone and its callbacks never run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameTask {
    pub frame: Option<NodeId>,
    pub doc: Option<NodeId>,
    // Both slots are in the same DOM arena. Keep their generations across reclamation.
    dom_id: u64,
    frame_gen: u32,
    doc_gen: u32,
    pub realm_incarnation: u64,
}

impl FrameTask {
    pub(crate) fn same_dom(self, h: &WebHost) -> bool { self.dom_id == h.page.dom.dom_id() }

    pub(crate) fn root(h: &WebHost) -> Self {
        Self { frame: None, doc: None, dom_id: h.page.dom.dom_id(), frame_gen: 0, doc_gen: 0,
            realm_incarnation: RealmId::ROOT_INCARNATION }
    }

    pub(crate) fn in_realm(h: &WebHost, realm: &crate::frame_proxy::IsolatedRealm) -> Self {
        let dom = &h.page.dom;
        // Live generations are even. A missing slot must never match a new occupant.
        Self { frame: Some(realm.iframe), doc: Some(realm.doc), dom_id: dom.dom_id(),
            frame_gen: dom.handle(realm.iframe).map_or(1, |n| n.gen),
            doc_gen: dom.handle(realm.doc).map_or(1, |n| n.gen),
            realm_incarnation: realm.realm_incarnation }
    }

    pub(crate) fn of(h: &WebHost, frame: Option<NodeId>) -> Self {
        let Some(id) = frame else { return Self::root(h) };
        let state = h.frames.by_iframe.get(&id);
        if let Some(realm) = state.and_then(|s| s.js).and_then(|js| h.frames.isolated_realms.get(&js.realm_id)) {
            return Self::in_realm(h, realm);
        }
        // A missing frame or a document without a Window is never a root task.
        Self { frame, doc: state.map(|s| s.doc), realm_incarnation: 0, ..Self::root(h) }
    }
    /// The task of the Window `t` (`None` = top-level), else of the running script.
    pub(crate) fn of_receiver(vm: &Vm, h: &WebHost, t: JsValue) -> Self {
        if h.frames.by_iframe.is_empty() { return Self::root(h); }
        // A live caller can still ask a detached object's method for a promise.
        // Resolve its owner before capturing the document and realm identities.
        Self::of(h, window_receiver_frame(vm, h, t))
    }
}

#[cfg(test)]
mod realm_contract_tests {
    use super::*;
    use crate::page::frame_view::tests::{load, run};

    #[test]
    fn shadow_realms_and_sandboxed_frames_share_the_realm_limit() {
        let mut page = load("<!doctype html><body>");
        page.js.as_mut().unwrap().with_context(Some(&mut page.host), |cx| {
            cx.vm.set_realm_limit(Some(3));
            Ok(())
        }).unwrap();
        let result = run(&mut page, "
            let root = document, held = [new ShadowRealm(), new ShadowRealm()];
            let frame = document.createElement('iframe');
            frame.setAttribute('sandbox', 'allow-scripts');
            try { document.body.appendChild(frame); 'created' }
            catch (e) { frame.remove(); (e instanceof RangeError) + ' ' + e.message }");
        assert_eq!(result, "true Too many realms");
        assert!(page.host.frames.isolated_realms.is_empty());
        assert_eq!(page.host.frames.active_frame, None);
        assert_eq!(page.resource_usage().unwrap().js.realm_count, 3);
        assert_eq!(run(&mut page, "root === document && window === top && held[0].evaluate('6 * 7') === 42"), "true");
        run(&mut page, "held = null");
        page.collect_garbage();
        assert_eq!(run(&mut page, "document.body.appendChild(frame); !!frame.contentWindow"), "true");
    }

    #[test]
    fn recycled_realm_rejects_tasks_even_if_both_dom_handles_match() {
        let mut page = load("<!doctype html><body><iframe></iframe>");
        let (&first, realm) = page.host.frames.isolated_realms.iter().next().unwrap();
        let old = FrameTask::of(&page.host, Some(realm.iframe));
        assert!(page.host.frame_task_live(old));

        // Make the next release due through normal DOM pressure.
        let limit = page.host.config.max_dom_nodes;
        page.host.config.max_dom_nodes = page.host.page.dom.node_count();
        run(&mut page, "document.querySelector('iframe').remove()");
        page.release_retired_realms();
        page.host.config.max_dom_nodes = limit;
        assert!(!page.host.frame_task_live(old));
        assert!(page.host.frames.isolated_realms.is_empty());
        assert_eq!(page.resource_usage().unwrap().js.realm_count, 1);
        run(&mut page, "document.body.append(document.createElement('iframe'))");
        let (&second, realm) = page.host.frames.isolated_realms.iter().next().unwrap();
        let new = FrameTask::of(&page.host, Some(realm.iframe));
        assert_eq!(first, second);
        assert!(new.realm_incarnation > old.realm_incarnation);
        assert!(page.host.frame_task_live(new));
        assert!(!page.host.frame_task_live(old));
        assert!(!page.host.frame_task_live(FrameTask { realm_incarnation: old.realm_incarnation, ..new }));
    }

    #[test]
    fn missing_bindings_never_resolve_to_root_prototypes() {
        let mut page = load("<!doctype html><body><iframe></iframe>");
        let h = &mut page.host;
        let &id = h.frames.isolated_realms.keys().next().unwrap();
        let root = h.bootstrap_root_proto("Document");
        assert_ne!(h.proto_for_realm(id, "Document"), root);
        h.install_proto("MissingOrUnregistered", root);
        assert_eq!(h.try_proto_for_realm(RealmId(0), "MissingOrUnregistered"), Some(root));
        assert_eq!(h.try_proto_for_realm(id, "MissingOrUnregistered"), None);
        assert_eq!(h.try_proto_for_realm(RealmId(u16::MAX), "Document"), None);
        #[cfg(feature = "wasm")]
        page.js.as_mut().unwrap().with_context(Some(h), |cx| with_host(cx, |vm, h| {
            let wasm = &mut h.sub.wasm;
            let kind = crate::wasm_host::MEMORY;
            let root = wasm.proto(vm, kind).unwrap();
            vm.switch_realm(id);
            assert_ne!(wasm.proto(vm, kind).unwrap(), root);
            wasm.realm_protos.remove(&(id, kind));
            assert_eq!(wasm.proto(vm, kind), None);
            wasm.install_realm(id, Some);
            assert_eq!(wasm.proto(vm, kind), None);
            vm.switch_realm(RealmId(0));
            assert_eq!(wasm.proto(vm, kind), Some(root));
            Ok(())
        })).unwrap();
    }
}

impl FrameRegistry {
    pub(crate) fn root_global_or(&self, vm: &Vm) -> ObjId { self.root_global.unwrap_or(vm.global) }

    pub(crate) fn realm_base_global(&self, vm: &Vm) -> ObjId {
        let rid = vm.current_realm();
        if rid.0 != 0 {
            if let Some(ir) = self.isolated_realms.get(&rid) {
                return ir.base_global;
            }
        }
        self.root_global_or(vm)
    }

    pub(crate) fn realm_raf_wrap_factory_for(&self, rid: RealmId) -> Option<ObjId> {
        if rid.0 != 0 {
            self.isolated_realms.get(&rid).and_then(|ir| ir.raf_wrap_factory)
        } else {
            self.raf_wrap_factory
        }
    }

    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(parent) = self.remote_parent { tr.mark_obj(parent); }
        for proxy in self.popup_proxies.values() { tr.mark_obj(proxy.object); }
        if let Some(source) = self.popup_source { tr.mark_obj(source); }
        if let Some(root) = self.root_global { tr.mark_obj(root); }
        if let Some(p) = self.root_location_proxy { tr.mark_obj(p); }
        for &p in self.proxy_to_ctx.keys() { tr.mark_obj(p); }
        for &(_, list) in self.ancestor_lists.values() { tr.mark_obj(list); }
        for &p in self.loc_proxy_to_ctx.keys() { tr.mark_obj(p); }
        self.retired.trace(tr);
        self.selections.trace(tr);
        for ir in self.isolated_realms.values() { ir.trace(tr); }
        for &f in self.cross_origin_fns.values() { tr.mark_obj(f); }
        for (&obj, snap) in &self.pristine_objs { tr.mark_obj(obj); snap.trace(tr); }
        crate::frame_proxy::trace_properties(tr, &self.pristine_root_props);
        self.root_global_lex.trace(tr);
        for &atom in &self.intrinsic_keys { tr.mark_atom(atom); }
        for &h in self.frame_fn_handlers.values() { tr.mark_obj(h); }
        for (&(_, target), &proxy) in &self.frame_fn_proxies { tr.mark_obj(target); tr.mark_obj(proxy); }
        if let Some(f) = self.raf_wrap_factory { tr.mark_obj(f); }
        for (&fid, &(_, win)) in &self.func_realms { tr.mark_func(fid); tr.mark_obj(win); }
        for (&obj, &(_, win)) in &self.obj_realms { tr.mark_obj(obj); tr.mark_obj(win); }
        for &proto in self.frame_protos.values() { tr.mark_obj(proto); }
        for frame in self.by_iframe.values() { frame.trace(tr); }
    }

    pub(crate) fn pin_roots(&self, pin: &mut impl FnMut(NodeId)) {
        for &popup in self.popups.keys() { pin(popup); }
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

    pub(crate) fn prune(&mut self, freed: &FastSet<NodeId>) {
        let drop_frames: Vec<NodeId> = self.by_iframe.keys().copied().filter(|n| freed.contains(n)).collect();
        for id in drop_frames {
            if let Some(frame) = self.by_iframe.remove(&id) {
                self.retired.next_load = self.retired.next_load.max(frame.load_id.wrapping_add(1));
                self.by_doc.remove(&frame.doc);
                if let Some(win) = frame.window() { self.by_window.remove(&win); }
                if let Some(p) = frame.location_proxy { self.loc_proxy_to_ctx.remove(&p); }
            }
        }
        self.by_doc.retain(|doc, iframe| !freed.contains(doc) && !freed.contains(iframe));
        self.by_window.retain(|_, iframe| !freed.contains(iframe));
        self.window_proxies.retain(|ctx, _| ctx.is_none_or(|id| !freed.contains(&id)));
        self.proxy_to_ctx.retain(|_, ctx| ctx.is_none_or(|id| !freed.contains(&id)));
        self.loc_proxy_to_ctx.retain(|_, ctx| ctx.is_none_or(|id| !freed.contains(&id)));
        self.reporting.prune(freed);
        self.frame_fn_handlers.retain(|ctx, _| ctx.is_none_or(|id| !freed.contains(&id)));
        self.frame_fn_proxies.retain(|&(ctx, _), _| ctx.is_none_or(|id| !freed.contains(&id)));
        self.frame_protos.retain(|(doc, _), _| !freed.contains(doc));
        self.pending_images.retain(|iframe, _| !freed.contains(iframe));
        self.ancestor_lists.retain(|ctx, _| ctx.is_none_or(|id| !freed.contains(&id)));
        self.opaque_storage.retain(|(doc, _), _| !freed.contains(doc));
        self.popups.retain(|id, _| !freed.contains(id));
        self.openers.retain(|id, opener| !freed.contains(id) && opener.is_none_or(|o| !freed.contains(&o)));
        self.joint.prune(freed);
        self.discovered.retain(|n| !freed.contains(n));
        self.pending_setup.retain(|n| !freed.contains(n));
        self.selections.prune(freed);
    }

    pub(crate) fn frame_of_doc(&self, doc: NodeId) -> Option<NodeId> {
        self.by_doc.get(&doc).copied().filter(|id| self.by_iframe.get(id).is_some_and(|f| f.active))
    }

    pub(crate) fn doc_window(&self, doc: NodeId) -> Option<ObjId> {
        let iframe = self.by_doc.get(&doc)?;
        let frame = self.by_iframe.get(iframe)?;
        frame.window().filter(|_| frame.active)
    }

    pub(crate) fn doc_charset(&self, doc: NodeId) -> Option<&'static str> {
        let iframe = self.by_doc.get(&doc)?;
        Some(self.by_iframe.get(iframe)?.charset_name)
    }

    pub(crate) fn doc_ready_state(&self, doc: NodeId) -> Option<ReadyState> {
        let iframe = self.by_doc.get(&doc)?;
        Some(self.by_iframe.get(iframe)?.ready_state)
    }
}

impl WebHost {
    /// Whether the document `task` belongs to is still the frame's, fully active one.
    pub(crate) fn frame_task_live(&self, task: FrameTask) -> bool {
        let Some(frame) = task.frame else { return task == FrameTask::root(self) };
        let Some(st) = self.frames.by_iframe.get(&frame) else { return false };
        st.active && Some(st.doc) == task.doc && task.same_dom(self)
            && self.page.dom.handle(frame).is_some_and(|n| n.gen == task.frame_gen)
            && self.page.dom.handle(st.doc).is_some_and(|n| n.gen == task.doc_gen)
            && st.js.and_then(|js| self.frames.isolated_realms.get(&js.realm_id))
                .is_some_and(|r| r.realm_incarnation == task.realm_incarnation)
            && self.is_in_active_doc(frame)
    }

    /// Whether a navigation to another document waits for the turn of `iframe` to end.
    pub(crate) fn leaves_document(&self, iframe: NodeId) -> bool {
        let Some(frame) = self.frames.by_iframe.get(&iframe) else { return false };
        !self.frames.joint.traversing(iframe) && self.actions.iter().any(|a| matches!(a, HostAction::FrameNavigateUrl { iframe: f, url, .. }
            if *f == iframe && url.scheme() != "javascript" && !frame.fragment_changes.iter().any(|(_, new)| new == url)))
    }

    /// The document whose sandboxing a window `open` made takes on: its opener's, unless
    /// that frame lets popups escape.
    pub(crate) fn popup_sandbox_source(&self, popup: &crate::frames_nav::Popup) -> Option<NodeId> {
        let Some(opener) = popup.opener else {
            let held = self.csp_sandbox(self.page.doc)
                .is_some_and(|list| !crate::doc_policy::has_token(list, "allow-popups-to-escape-sandbox"));
            return held.then_some(self.page.doc);
        };
        let mut lists = self.sandbox_lists(opener).peekable();
        let escapes = lists.peek().is_some()
            && lists.all(|list| crate::doc_policy::has_token(list, "allow-popups-to-escape-sandbox"));
        self.frames.by_iframe.get(&opener).filter(|_| !escapes).map(|state| state.doc)
    }

    /// Whether the frames above `doc` let it use `feature` (Permissions Policy §9.7). Where
    /// they say nothing a document of another origin than its parent's has it if `everywhere`.
    pub(crate) fn feature_allowed(&self, mut doc: NodeId, feature: &str, everywhere: bool) -> bool {
        for _ in 0..=MAX_IFRAME_DEPTH + 1 {
            if doc == self.page.doc { return true; }
            let Some(&iframe) = self.frames.by_doc.get(&doc) else { return false };
            if self.frames.popups.contains_key(&iframe) { return true; }
            let parent = self.owner_document(iframe);
            let (origin, embedder) = (self.document_origin(doc), self.document_origin(parent));
            let said = self.frames.by_iframe.get(&iframe).and_then(|f| f.container_policy.allows(feature, &origin, &embedder));
            if !said.unwrap_or_else(|| everywhere || origin.same_origin(&embedder)) { return false; }
            doc = parent;
        }
        false
    }

    pub(crate) fn container_policy(&self, iframe: NodeId) -> crate::doc_policy::ContainerPolicy {
        let attr = |name| self.page.dom.get_attr(iframe, name);
        let parent = self.owner_document(iframe);
        // The origin `'src'` stands for; a sandboxed document has one of its own.
        let src = attr("src").filter(|_| attr("srcdoc").is_none())
            .and_then(|src| Url::parse_with_base(src.trim(), &self.document_base(parent)).ok())
            .filter(|url| url.scheme() != "about").map(|url| url.origin());
        let own = self.sandboxes_without(iframe, "allow-same-origin") || src.as_ref().is_some_and(|o| matches!(o, Origin::Opaque(_)));
        crate::doc_policy::ContainerPolicy {
            allow: attr("allow").unwrap_or("").to_owned(),
            fullscreen: attr("allowfullscreen").is_some(),
            src: if own { None } else { Some(src.unwrap_or_else(|| self.document_origin(parent))) },
        }
    }

    pub(crate) fn scripts_allowed(&self, doc: NodeId) -> bool { self.sandbox_allows(doc, "allow-scripts") }

    /// Whether `doc` may do what `token` allows: no `<iframe sandbox>` between it and the page
    /// (the flags pass down to nested frames and popups) lacks it.
    pub(crate) fn sandbox_allows(&self, mut doc: NodeId, token: &str) -> bool {
        for _ in 0..=MAX_IFRAME_DEPTH + 1 {
            if self.csp_sandbox(doc).is_some_and(|list| !crate::doc_policy::has_token(list, token)) { return false; }
            if doc == self.page.doc { return true; }
            let Some(&iframe) = self.frames.by_doc.get(&doc) else { return true };
            if let Some(popup) = self.frames.popups.get(&iframe) {
                let Some(source) = self.popup_sandbox_source(popup) else { return true };
                doc = source;
                continue;
            }
            if self.sandboxes_without(iframe, token) { return false; }
            doc = self.page.dom.composed_root(iframe);
        }
        false
    }

    /// Whether `doc` has sandboxing flags from an `<iframe sandbox>` above it, or from the
    /// sandboxed frame that opened its window.
    pub(crate) fn is_sandboxed(&self, mut doc: NodeId) -> bool {
        for _ in 0..=MAX_IFRAME_DEPTH + 1 {
            if self.csp_sandbox(doc).is_some() { return true; }
            let Some(&iframe) = self.frames.by_doc.get(&doc) else { return false };
            if let Some(popup) = self.frames.popups.get(&iframe) {
                let Some(source) = self.popup_sandbox_source(popup) else { return false };
                doc = source;
                continue;
            }
            if self.page.dom.get_attr(iframe, "sandbox").is_some() { return true; }
            doc = self.page.dom.composed_root(iframe);
        }
        false
    }

    /// Whether the policies of the document around `iframe` let it show `url`, or what came from
    /// where redirects led.
    pub(crate) fn csp_allows_frame(&self, iframe: NodeId, url: &Url, redirected_to: Option<&Url>) -> bool {
        use crate::csp::{Destination, Request};
        let embed = self.page.dom.element_data(iframe).is_some_and(|e| e.is_html("object") || e.is_html("embed"));
        let destination = if embed { Destination::Object } else { Destination::Frame };
        self.csp_allows_request(self.owner_document(iframe), &Request { redirected_to, ..Request::new(url, destination) }, None)
    }

    /// True when `doc` is the top-level document or a fully active (nested) child iframe document.
    pub(crate) fn is_active_doc(&self, mut doc: NodeId) -> bool {
        let mut depth = 0;
        while doc != self.top_doc() {
            if self.frames.unloading.contains(&doc) { return true; }
            // A window of its own, attached to no document.
            if self.frames.popups.get(&doc).is_some_and(|p| !p.closed) { return true; }
            depth += 1;
            if depth > MAX_IFRAME_DEPTH + 1 { return false; }
            let Some(iframe) = self.frames.frame_of_doc(doc) else { return false };
            doc = self.page.dom.composed_root(iframe);
        }
        true
    }

    /// Page Visibility: a document in no window is hidden, and so is one that has unloaded.
    pub(crate) fn is_hidden(&self, doc: NodeId) -> bool {
        let shown = doc == self.page.doc || self.frames.frame_of_doc(doc).and_then(|f| self.frames.by_iframe.get(&f))
            .is_some_and(|f| f.hidden != Some(f.load_id));
        !shown || !self.media_playback.yt.page_visible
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
            if self.frames.popups.contains_key(&iframe) { break; }
            depth += 1;
            if depth > MAX_IFRAME_DEPTH {
                break;
            }
            doc = self.owner_document(iframe);
        }
        depth
    }
}

pub(crate) const SKIP_INTRINSICS_LIST: &[&str] = &[
    "window", "self", "globalThis", "document", "top", "parent", "frames",
    "frameElement", "location", "length", "origin", "isSecureContext", "screen", "performance",
    "crossOriginIsolated", "name", "localStorage", "sessionStorage", "opener",
];

pub(crate) const RAF_FACTORY: &str =
    "(function(invoke){return function(win,doc,fn){return function(ts){return invoke(win,doc,fn,ts);};};})";

/// Installs `HTMLIFrameElement` APIs, `window.frameElement` and the child-frame rAF trampoline;
/// [`snapshot_intrinsics`] takes the pristine global keys once every API is in.
pub(crate) fn install(cx: &mut JsContext<'_>) -> JsResult<()> {
    let mark = cx.root_mark();
    let raf_invoke = cx.vm.new_native_fn("__rafInvoke", 4, raf_trampoline, false);
    cx.root(JsValue::from_obj(raf_invoke));
    let raf_val = eval_raw(cx, RAF_FACTORY, "<raf-factory>")?;
    cx.root(raf_val);
    let raf_factory = cx.call(raf_val, JsValue::UNDEFINED, &[JsValue::from_obj(raf_invoke)])?;
    cx.root_reset(mark);
    let (vm, h) = host_parts(cx)?;
    h.frames.raf_wrap_factory = raf_factory.as_obj();
    method(vm, vm.global, "requestAnimationFrame", 1, frame_aware_raf);
    field(vm, vm.global, "frameElement", JsValue::NULL);
    field(vm, vm.global, "originAgentCluster", JsValue::FALSE);
    frames_meta::install(vm,h);
    let proto = h.bootstrap_root_proto("HTMLIFrameElement");
    macro_rules! content_accessors {
        ($interface:literal, $tag:literal) => {{
            let p = h.bootstrap_root_proto($interface);
            accessor(vm, p, "contentWindow", Some(|cx, t, _| get_content_window(cx, t, $tag)), None);
            accessor(vm, p, "contentDocument", Some(|cx, t, _| get_content_document(cx, t, $tag)), None);
        }};
    }
    content_accessors!("HTMLIFrameElement", "iframe");
    content_accessors!("HTMLFrameElement", "frame");
    content_accessors!("HTMLObjectElement", "object");
    method(vm, proto, "getSVGDocument", 0, |cx, t, _| get_svg_document(cx, t, "iframe"));
    method(vm, h.bootstrap_root_proto("HTMLObjectElement"), "getSVGDocument", 0, |cx, t, _| get_svg_document(cx, t, "object"));
    method(vm, h.bootstrap_root_proto("HTMLEmbedElement"), "getSVGDocument", 0, |cx, t, _| get_svg_document(cx, t, "embed"));
    reflected_attrs!(vm, proto, get_string, set_iframe_attr;
        "srcdoc" => "srcdoc", "frameBorder" => "frameborder",
        "width" => "width", "height" => "height", "allow" => "allow");
    method(vm, vm.global, "open", 0, crate::frames_nav::window_open);
    method(vm, vm.global, "close", 0, crate::frames_nav::window_close);
    h.frames.root_global = Some(vm.global);
    if h.config.worker_scope.is_none() {
        crate::frames_nav::window_features::install_bar_interface(vm, h);
        crate::frames_nav::window_features::install_bars(vm, h, vm.global, true);
    }
    Ok(())
}

/// Snapshots the pristine keys of the top-level global that every child window copies. Runs
/// after the last API of the realm is installed (3D graphics, WebAudio, workers, WebCodecs),
/// so a frame's window has `WebGL2RenderingContext`, `AudioContext`, `createImageBitmap` and
/// the rest as the page's does. Keys pushed before (by their installers) stay, once each.
pub(crate) fn snapshot_intrinsics(cx: &mut JsContext<'_>) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    hide_interface_objects(vm);
    if h.config.worker_scope.is_some() {
        crate::worker_scope::finish(vm, h);
        crate::window_attributes::install(vm, h, vm.global);
        return Ok(());
    }
    let skip: HashSet<Atom> = SKIP_INTRINSICS_LIST.iter().map(|s| vm.atoms.intern(s)).collect();
    let mut seen = HashSet::new();
    let keys = std::mem::take(&mut h.frames.intrinsic_keys).into_iter().chain(vm.own_keys(vm.global));
    h.frames.intrinsic_keys = keys.filter(|k| !skip.contains(k) && seen.insert(*k)).collect();
    // Every installer is done with them; a frame's window gets its own in `install_frame_window`.
    crate::js_host::unforgeable(vm, vm.global, "location");
    crate::frames_nav::install_opener(vm, vm.global);
    crate::frame_proxy::snapshot_pristine_webidl(vm, h);
    // After the snapshot, which clones the values into other realms.
    crate::window_attributes::install(vm, h, vm.global);
    crate::platform_subsystems::late::seal(vm, h);
    Ok(())
}

/// `for...in` over the global lists no interface or namespace object (WebIDL §3.7), whichever
/// installer put it there. Those are its names with a capital.
fn hide_interface_objects(vm: &mut Vm) {
    for key in vm.own_keys(vm.global) {
        if !vm.atoms.to_rc(key).starts_with(|c: char| c.is_ascii_uppercase()) { continue; }
        let Some((slot, flags)) = vm.get_own(vm.global, key).filter(|(_, flags)| flags.enumerable()) else { continue };
        vm.define_own(vm.global, key, slot, PropFlags(flags.0 & !PropFlags::ENUMERABLE));
    }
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

fn set_iframe_attr(cx: &mut JsContext<'_>, t: JsValue, attr: &str, val: JsValue) -> JsResult<JsValue> {
    let value = if attr == "srcdoc" { crate::trusted_types_js::verify_html(cx, val, "HTMLIFrameElement srcdoc")? }
        else { cx.to_string(val)?.to_string() };
    let (_, h, n) = node_parts(cx, t)?;
    crate::custom_elements_js::set_attr(h, n, attr, Some(&value));
    if attr == "frameborder" { h.dirty.hints = true; }
    crate::elem_bindings::changed(h, n, attr);
    Ok(JsValue::UNDEFINED)
}

/// Whether `e` shows a document in a child browsing context of its own: every `<iframe>` and
/// `<frame>`, and an `<object data>` or `<embed src>` of an HTML or XML document.
pub(crate) fn is_frame_el(e: &ElementData) -> bool {
    e.is_html("iframe") || e.is_html("frame") || is_document_embed(e)
}

/// An `<object>`/`<embed>` of an HTML or XML document: its `type`, else its address, says so.
/// Pictures (SVG among them) stay picture loads.
pub(crate) fn is_document_embed(e: &ElementData) -> bool {
    if !(e.is_html("object") || e.is_html("embed")) { return false; }
    let Some(url) = e.attr(frame_source_attr(e)).map(str::trim).filter(|u| !u.is_empty()) else { return false };
    // A `file:` address a page writes out stays a picture load, which reports its `error`.
    if url.starts_with("file:") { return false; }
    let essence = |ty: &str| ty.split([';', ',']).next().unwrap_or("").trim().to_ascii_lowercase();
    let is_document = |ty: &str| matches!(ty, "text/html" | "application/xhtml+xml" | "application/xml" | "text/xml");
    if let Some(ty) = e.attr("type").map(essence).filter(|t| !t.is_empty()) { return is_document(&ty); }
    if let Some(data) = url.strip_prefix("data:") { return is_document(&essence(data)); }
    let path = url.split(['?', '#']).next().unwrap_or("");
    path.rsplit_once('.').is_some_and(|(_, ext)| ["html", "htm", "xhtml", "xht", "xml"].iter().any(|x| ext.eq_ignore_ascii_case(x)))
}

/// What the attributes of a frame element tell it to load.
fn frame_key(e: &ElementData) -> FrameKey {
    (e.attr("srcdoc").filter(|_| e.is_html("iframe")).map(str::to_owned), e.attr(frame_source_attr(e)).map(|s| s.trim().to_owned()))
}

/// `document.open()` in `iframe`: the document there now is no initial `about:blank` any more,
/// and what was to take its place, asked for or on its way, is not coming.
pub(crate) fn frame_opened(h: &mut WebHost, iframe: NodeId) {
    let asked = |a: &HostAction| matches!(a, HostAction::FrameNavigate(f) | HostAction::FrameReload(f) | HostAction::FrameNavigateUrl { iframe: f, .. } if *f == iframe);
    let dropped = h.actions.iter().any(asked);
    let key = h.page.dom.element_data(iframe).filter(|_| dropped).map(frame_key);
    if let Some(frame) = h.frames.by_iframe.get(&iframe) {
        // Stop loading only for an ongoing navigation. Opening an idle
        // document does not abort unrelated requests from that document.
        let mut navigating = frame.pending_doc_url.is_some() || crate::frames_nav::leaving_document(h, iframe)
            || h.actions.iter().any(|a| match a {
                HostAction::FrameReload(id) => *id == iframe,
                HostAction::FrameNavigate(id) if *id == iframe => key.as_ref().is_some_and(|(srcdoc, src)| {
                    srcdoc.is_some() || src.as_deref().is_some_and(|s| !s.is_empty() && s != "about:blank" && !s.starts_with("javascript:"))
                }),
                _ => false,
            });
        let mut links = std::mem::take(&mut h.page.pending_link_clicks);
        links.retain(|&node| {
            let dom = &h.page.dom;
            if !h.is_in_active_doc(node) || dom.get_attr(node, "download").is_some()
                || h.resolve_target(node, dom.get_attr(node, "target")) != crate::frame_input::NavTarget::Frame(iframe) { return true; }
            let Some(href) = dom.get_attr(node, "href") else { return true };
            let Ok(url) = Url::parse_with_base(href, &h.document_base(h.owner_document(node))) else { return true };
            if url.scheme() == "javascript" || url.fragment().is_some() && url.eq_excluding_fragment(&frame.url) { return true; }
            navigating = true;
            false
        });
        h.page.pending_link_clicks = links;
        if navigating { h.abort_frame_requests(frame.doc); }
    }
    h.actions.retain(|a| !asked(a));
    if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
        frame.open_serial = frame.open_serial.wrapping_add(1);
        frame.suppress_element_load = frame.firing_element_load;
        frame.waits_for_frames = None;
        frame.blocking_script = None;
        frame.pending_defer_drain = false;
        frame.parser = None;
        frame.window_reusable = false;
        frame.initial_document = false;
        if key.is_some() { frame.loaded_key = key; }
    }
    h.actions.push(HostAction::WindowStop(Some(iframe)));
}

/// The attribute holding the address of a frame element's document.
fn frame_source_attr(e: &ElementData) -> &'static str { if e.is_html("object") { "data" } else { "src" } }

fn content_frame(cx: &mut JsContext<'_>, t: JsValue, tag: &str) -> JsResult<Option<NodeId>> {
    let (vm, h, n) = node_parts(cx, t)?;
    let Some(e) = h.page.dom.element_data(n).filter(|e| e.is_html(tag)) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    Ok((is_frame_el(e) && h.is_in_active_doc(n) && !h.frames.pending_setup.contains(&n)
        && !h.frames.failed_objects.contains_key(&n)).then_some(n))
}

fn get_content_window(cx: &mut JsContext<'_>, t: JsValue, tag: &str) -> JsResult<JsValue> {
    let Some(n) = content_frame(cx, t, tag)? else { return Ok(JsValue::NULL) };
    content_window(cx, n)
}

pub(crate) fn content_window(cx: &mut JsContext, n: NodeId) -> JsResult<JsValue> {
    if ensure_frame_window(cx, n)?.is_none() { return Ok(JsValue::NULL); }
    let (vm, h) = host_parts(cx)?;
    let caller = crate::frame_proxy::caller_context(vm, h);
    Ok(crate::frame_proxy::window_ref_for(vm, h, Some(n), caller)
        .map_or(JsValue::NULL, JsValue::from_obj))
}

fn get_content_document(cx: &mut JsContext<'_>, t: JsValue, tag: &str) -> JsResult<JsValue> {
    let Some(n) = content_frame(cx, t, tag)? else { return Ok(JsValue::NULL) };
    let Some(doc) = ensure_frame_window(cx, n)? else { return Ok(JsValue::NULL) };
    let (vm, h) = host_parts(cx)?;
    let caller = crate::frame_proxy::caller_context(vm, h);
    if !crate::frame_proxy::contexts_same_origin_domain(h, caller, Some(n)) { return Ok(JsValue::NULL); }
    Ok(h.wrap_node(vm, doc))
}

/// `getSVGDocument()`: the content document when it is an SVG one the caller may see.
fn get_svg_document(cx: &mut JsContext<'_>, t: JsValue, tag: &str) -> JsResult<JsValue> {
    let document = get_content_document(cx, t, tag)?;
    let (vm, h) = host_parts(cx)?;
    let svg = h.node(vm, document, HostClass::Node).ok()
        .and_then(|doc| h.page.dom.document_element(doc))
        .and_then(|root| h.page.dom.element_data(root))
        .is_some_and(|e| e.ns == makepad_web_dom::Namespace::Svg);
    Ok(if svg { document } else { JsValue::NULL })
}

/// Switches the active realm, global object, and script lexical environment to `target`
/// (`None` = top-level document, `Some(iframe)` = child iframe), returning the previous frame.
///
/// Same-origin documents share a realm, each with script lexicals of its own, so a realm's
/// table holds those of one of them. A call into another realm switches no frame and finds
/// whatever that realm was left with: realm 0 is always left to the top-level document.
pub(crate) fn switch_frame(vm: &mut Vm, h: &mut WebHost, target: Option<NodeId>) -> Option<NodeId> {
    let prev = h.frames.active_frame;
    let next = target.and_then(|id| {
        let frame = h.frames.by_iframe.get(&id)?;
        let js = frame.js?;
        Some((js.realm_id, js.window, (id, frame.doc)))
    });
    let owner = next.map(|n| n.2);
    let realm = next.map_or(RealmId(0), |n| n.0);
    let active = owner.map(|o| o.0);
    if prev == active && vm.current_realm() == realm
        && h.frames.lex_owners.get(&realm).copied().unwrap_or_default() == owner
    {
        return prev;
    }
    if vm.current_realm() != realm {
        if vm.current_realm() == RealmId(0) {
            install_lexicals(vm, h, None);
            vm.global = h.frames.root_global_or(vm);
        }
        vm.switch_realm(realm);
    }
    install_lexicals(vm, h, owner);
    vm.global = next.map_or_else(|| h.frames.root_global_or(vm), |n| n.1);
    h.frames.active_frame = active;
    vm.bump_global_lex_epoch();
    prev
}

/// Puts the script lexicals of `owner` (`(frame, document)`; `None` = top-level) into the
/// current realm, keeping those it held for their document if that is still shown.
fn install_lexicals(vm: &mut Vm, h: &mut WebHost, owner: Option<(NodeId, NodeId)>) {
    let realm = vm.current_realm();
    // Nothing recorded: realm 0 holds the page's own, a new realm holds nobody's.
    let held = h.frames.lex_owners.get(&realm).copied();
    if held == Some(owner) || (held.is_none() && realm == RealmId(0) && owner.is_none()) { return; }
    let table = std::mem::take(&mut vm.global_lex);
    match held.or_else(|| (realm == RealmId(0)).then_some(None)) {
        Some(None) => h.frames.root_global_lex = table,
        Some(Some((id, doc))) => {
            if let Some(frame) = h.frames.by_iframe.get_mut(&id).filter(|f| f.doc == doc) {
                frame.global_lex = table;
            }
        }
        None => {}
    }
    vm.global_lex = match owner {
        None => std::mem::take(&mut h.frames.root_global_lex),
        Some((id, _)) => h.frames.by_iframe.get_mut(&id).map(|f| std::mem::take(&mut f.global_lex)).unwrap_or_default(),
    };
    h.frames.lex_owners.insert(realm, owner);
}

/// The child frame whose Window `t` is (`None` = top-level). For anything else, a window of
/// another origin included, the frame of the running function or script.
pub(crate) fn window_receiver_frame(vm: &Vm, h: &WebHost, t: JsValue) -> Option<NodeId> {
    if let Some(ctx) = crate::frame_proxy::own_window_ctx(vm, h, t) {
        return ctx;
    }
    let own = crate::frame_proxy::own_context(vm, h);
    // The functions of a document that is gone work for the script that calls them.
    if !vm.frames.is_empty() && own.is_some_and(|f| h.frames.by_iframe.get(&f).is_none_or(|st| !st.active)) {
        return crate::frame_proxy::caller_context(vm, h);
    }
    own.or(h.frames.active_frame).or_else(|| crate::frames_nav::caller_doc(vm, h).and_then(|d| h.frames.frame_of_doc(d)))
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
        let (frame, window) = crate::frame_proxy::require_same_origin_window(vm, h, t)?;
        let id = h.frame_callback_id(vm, frame)?;
        let Some(iframe) = frame else {
            h.raf_queue.push_back((id, cb.as_obj().unwrap(), None));
            return Ok((id, None));
        };
        // The closure holds the actual Window and Document wrappers. Their identities
        // survive slot reuse and even the initial navigation that retains the Window.
        let live = h.frames.by_iframe.get(&iframe).filter(|f| f.active && f.window() == Some(window)
            && h.is_in_active_doc(iframe)).and_then(|f| {
                let doc = h.wrapper(f.doc, WrapperKind::Node)?;
                let factory = h.frames.realm_raf_wrap_factory_for(f.js?.realm_id)?;
                Some((iframe, window, doc, factory))
            });
        Ok((id, live))
    })?;
    let (id, Some((iframe, window, doc, factory))) = target else { return Ok(JsValue::number(f64::from(target.0))) };
    let mark = cx.root_mark();
    cx.root(cb);
    let args = [JsValue::from_obj(window), JsValue::from_obj(doc), cb];
    let wrapped = cx.call(JsValue::from_obj(factory), JsValue::UNDEFINED, &args);
    cx.root_reset(mark);
    if let Some(obj) = wrapped?.as_obj() {
        with_host(cx, |_, h| { h.raf_queue.push_back((id, obj, Some(iframe))); Ok(()) })?;
    }
    Ok(JsValue::number(f64::from(id)))
}

/// Only the window's own realm sees its global directly. A callback from
/// another realm receives the persistent WindowProxy, as with contentWindow.
pub(crate) fn callback_window(vm: &mut Vm, h: &mut WebHost, frame: Option<NodeId>, callback: ObjId) -> ObjId {
    let owner = crate::frames_nav::callback_realm(vm, h, callback)
        .map_or_else(|| h.frames.root_global_or(vm), |(_, window)| window);
    if owner == vm.global { vm.global } else { crate::frame_proxy::ensure_window_proxy(vm, h, frame) }
}

pub(crate) fn raf_trampoline(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (Some(window), Some(doc)) = (arg(a, 0).as_obj(), arg(a, 1).as_obj()) else { return Ok(JsValue::UNDEFINED) };
    let (cb, ts) = (arg(a, 2), arg(a, 3));
    let live = with_host(cx, |_, h| Ok(h.frames.by_window.get(&window).copied().filter(|iframe| {
        h.frames.by_iframe.get(iframe).is_some_and(|f| f.active && f.window() == Some(window)
            && h.wrapper(f.doc, WrapperKind::Node) == Some(doc)) && h.is_in_active_doc(*iframe)
    })))?;
    let Some(iframe) = live else { return Ok(JsValue::UNDEFINED) };
    with_frame(cx, Some(Some(iframe)), |cx| {
        // The timestamp is on the clock of the window's own `performance.now()`.
        let ts = match ts.as_number() {
            Some(t) => with_host(cx, |vm, h| Ok(JsValue::number((t - h.sub.wiz.perf.origin_offset(vm.current_realm())).max(0.0))))?,
            None => ts,
        };
        let Some(callback) = cb.as_obj() else { return Ok(JsValue::UNDEFINED) };
        let receiver = with_host(cx, |vm, h| Ok(callback_window(vm, h, Some(iframe), callback)))?;
        crate::events_extra::call_and_report(cx, cb, JsValue::from_obj(receiver), &[ts])?;
        Ok(JsValue::UNDEFINED)
    })
}

/// Puts the new document `doc` of `iframe` on the window that showed the initial `about:blank`.
fn rebind_frame_window(vm: &mut Vm, h: &mut WebHost, iframe: NodeId, doc: NodeId, js: FrameJsRealm) {
    let saved_realm = vm.current_realm();
    vm.switch_realm(js.realm_id);
    let window = js.window;
    for owner in h.frames.func_realms.values_mut().chain(h.frames.obj_realms.values_mut()).filter(|o| o.1 == window) { owner.0 = doc; }
    if let Some(realm) = h.frames.isolated_realms.get_mut(&js.realm_id) {
        let old = std::mem::replace(&mut realm.doc, doc);
        h.webmcp.clear_document(old);
        h.frames.selections.take(old);
        for owner in h.events.target_owner_frame.values_mut().filter(|d| **d == old) { *owner = doc; }
        if let Some(Some(owner)) = h.frames.lex_owners.get_mut(&js.realm_id) {
            if *owner == (iframe, old) { owner.1 = doc; }
        }
    }
    let time_origin = h.frames.by_iframe[&iframe].timing.navigation_start_ms;
    h.sub.wiz.perf.restart_window(js.realm_id, time_origin);
    bind_document(vm, h, iframe, doc, window, js.parent_window);
    crate::cookie_store_js::note_document(h, js.realm_id, iframe);
    crate::custom_elements_js::renew_registry(vm, h, window);
    vm.switch_realm(saved_realm);
}

/// The window attributes that follow its document, in the window's realm.
fn bind_document(vm: &mut Vm, h: &mut WebHost, iframe: NodeId, doc: NodeId, window: ObjId, parent_window: ObjId) {
    use crate::window_attributes::{assign, value};
    let mark = vm.temp_roots.len();
    let document = h.wrap_node(vm, doc);
    assign(vm, h, window, "document", document);
    let origin = vm.new_string(&h.document_origin(doc).to_string());
    assign(vm, h, window, "origin", origin);
    // Secure only when the frame's own URL is and every ancestor is (Secure Contexts §3.1).
    let parent_secure = value(vm, h, parent_window, "isSecureContext").and_then(|v| v.as_bool()).unwrap_or(false);
    let url = &h.frames.by_iframe[&iframe].url;
    let trustworthy = makepad_web_net::is_potentially_trustworthy(url) || url.scheme() == "about"
        || (url.scheme() == "file" && h.page.is_file);
    let is_secure = trustworthy && parent_secure;
    assign(vm, h, window, "isSecureContext", JsValue::from_bool(is_secure));
    let parent_coi = value(vm, h, parent_window, "crossOriginIsolated").and_then(|v| v.as_bool()).unwrap_or(false);
    let frame_coep = h.frames.by_iframe[&iframe].coep;
    let frame_coi = parent_coi && frame_coep.is_isolated() && is_secure;
    assign(vm, h, window, "crossOriginIsolated", JsValue::from_bool(frame_coi));
    if !frame_coi {
        let sab_key = vm.atoms.intern("SharedArrayBuffer");
        vm.delete_own(window, sab_key);
    }
    // A `history` of its own stops working once this document is no longer fully active.
    let history = h.alloc(vm, HostClass::History, u64::from(iframe.0.get()) | (u64::from(doc.0.get()) << 32), vec![]);
    vm.temp_roots.push(history);
    assign(vm, h, window, "history", history);
    // These name the document or the frame, whose place another may take once the window is gone.
    let realm = vm.current_realm();
    anchor_realm(vm, h, window, realm);
    anchor_realm(vm, h, history.as_obj().unwrap(), realm);
    // Storage ids carry the document (`id >> 1`) and the area (`id & 1`); `0`/`1` stay the top-level's.
    let doc_bits = u64::from(doc.0.get()) << 1;
    for (key, area) in [("localStorage", 0), ("sessionStorage", 1)] {
        let storage = crate::web_apis::new_storage(vm, h, doc_bits | area);
        vm.temp_roots.push(storage);
        assign(vm, h, window, key, storage);
    }
    vm.temp_roots.truncate(mark);
}

/// Allocates a fresh Window object populated with isolated-or-shared intrinsics and per-frame
/// properties, or gives `doc` the window its frame kept.
pub(crate) fn install_frame_window(cx: &mut JsContext<'_>, iframe: NodeId, doc: NodeId, parent_window: ObjId) -> JsResult<()> {
    let kept = with_host(cx, |vm, h| {
        if let Some(left) = crate::frames_nav::take_left(h, iframe) { crate::frame_proxy::hand_over_proxies(vm, h, iframe, left); }
        let kept = h.frames.by_iframe.get(&iframe).and_then(|f| f.js);
        if let Some(js) = kept { rebind_frame_window(vm, h, iframe, doc, js); }
        Ok(kept.is_some())
    })?;
    if kept { return Ok(()); }
    // The frame's realm copies the page's whole one.
    crate::platform_subsystems::late::install(cx)?;
    let frame_origin = with_host(cx, |_, h| Ok(h.document_origin(doc)))?;
    let realm_id = crate::frame_proxy::ensure_isolated_realm(cx, &frame_origin, iframe)?;
    with_host(cx, |vm, h| {
        let saved_realm = vm.current_realm();
        vm.switch_realm(realm_id);
        let root = h.frames.root_global_or(vm);
        let base_global = if realm_id.0 != 0 {
            h.frames.isolated_realms[&realm_id].base_global
        } else {
            root
        };
        let win_proto = h.proto(vm, "Window");
        let window = vm.alloc_ordinary(Some(win_proto));
        vm.set_always_extensible(window);
        let mark = vm.temp_roots.len();
        vm.temp_roots.push(JsValue::from_obj(window));
        let keys = if realm_id.0 != 0 {
            h.frames.isolated_realms[&realm_id].intrinsic_keys.clone()
        } else {
            h.frames.intrinsic_keys.clone()
        };
        for key in keys {
            match vm.get_own(base_global, key) {
                Some((SlotValue::Data(v), flags)) => vm.define_value(window, key, v, flags),
                Some((SlotValue::Accessor { get, set }, flags)) => for (f, getter) in [(get, true), (set, false)] {
                    if let Some(f) = f { vm.define_accessor(window, key, f, getter, flags); }
                },
                None => {}
            }
        }
        let location = h.alloc(vm, HostClass::Location, u64::from(iframe.0.get()), vec![]);
        vm.temp_roots.push(location);
        let loc_obj = location.as_obj().unwrap();
        anchor_realm(vm, h, loc_obj, realm_id);
        // Record `frame.js` BEFORE `wrap_node(doc)` so `doc_realm_id(doc)` resolves to `realm_id`.
        h.frames.by_window.insert(window, iframe);
        let frame_mut = h.frames.by_iframe.get_mut(&iframe).unwrap();
        frame_mut.origin = frame_origin.clone();
        frame_mut.js = Some(FrameJsRealm { realm_id, window, location: loc_obj, parent_window });
        let win_val = JsValue::from_obj(window);
        for key in ["window", "self", "globalThis", "frames"] {
            field(vm, window, key, win_val);
        }
        for name in ["navigator", "screen", "performance"] {
            if let Some(value) = crate::window_attributes::value(vm, h, base_global, name) {
                field(vm, window, name, value);
            }
        }
        // `parent`, `top` and `frameElement` are read from the frame tree.
        for key in ["parent", "top", "frameElement", "originAgentCluster"] { field(vm, window, key, JsValue::NULL); }
        bind_document(vm, h, iframe, doc, window, parent_window);
        crate::frames_nav::install_opener(vm, window);
        if h.frames.popups.contains_key(&iframe) { crate::frames_nav::install_closed(vm, window); }
        crate::web_apis::make_location_unforgeable(vm, loc_obj);
        crate::frames_nav::install_frame_location_accessor(vm, window, location, iframe);
        crate::frames_nav::install_frame_constructors(vm, h, base_global, window, iframe, doc);
        crate::events_extra::install_window_event_accessor(vm, window);
        let top = crate::frame_proxy::top_context_of(h, Some(iframe));
        let features = top.and_then(|top| h.frames.popups.get(&top)).map(|p| p.features);
        crate::frames_nav::window_features::install_bars(vm, h, window, !features.is_some_and(|f| f.popup));
        crate::js_host::unforgeable(vm, window, "location");
        crate::window_attributes::install(vm, h, window);
        // What `window.open` asked for replaces those attributes.
        if let Some(features) = features.filter(|_| top == Some(iframe)) { features.apply(vm, window); }
        crate::cookie_store_js::note_document(h, realm_id, iframe);
        vm.temp_roots.truncate(mark);
        vm.switch_realm(saved_realm);
        Ok(())
    })?;
    // Interfaces written in script are compiled in the window that has them.
    with_frame(cx, Some(Some(iframe)), |cx| {
        let secure = with_host(cx, |vm, h| Ok(crate::window_attributes::value(vm, h, vm.global, "isSecureContext")))?;
        if secure.and_then(|v| v.as_bool()) != Some(true) { return Ok(()); }
        crate::cookie_store_js::define(cx)?;
        crate::webtransport_js::define(cx)
    })
}

/// What inserting an `<iframe>` does before the inserting script goes on: its window exists,
/// and one that stays on the initial document (no `src`, or `about:blank`) has fired `load`.
pub(crate) fn ensure_frame(cx: &mut JsContext<'_>, iframe: NodeId) -> JsResult<Option<NodeId>> {
    let Some(doc) = ensure_frame_window(cx, iframe)? else { return Ok(None) };
    let announce = with_host(cx, |_, h| {
        // Looking up window[i] between a src mutation and navigation must
        // never announce the old document as a fresh initial about:blank.
        if !h.frames.by_iframe.get(&iframe).is_some_and(|f| f.window_reusable && f.loaded_key.is_none()) {
            return Ok(false);
        }
        let dom = &h.page.dom;
        if !dom.element_data(iframe).is_some_and(|e| e.is_html("iframe")) || dom.get_attr(iframe, "srcdoc").is_some() { return Ok(false); }
        let src = dom.get_attr(iframe, "src").map(|s| s.trim().to_owned());
        if !src.as_deref().is_none_or(|s| s.is_empty() || s == "about:blank"
            || s.starts_with("about:blank#") || s.starts_with("about:blank?")) { return Ok(false); }
        let url = src.as_deref().filter(|s| !s.is_empty()).and_then(|s| Url::parse(s).ok());
        let Some(frame) = h.frames.by_iframe.get_mut(&iframe) else { return Ok(false) };
        frame.loaded_key = Some((None, src));
        frame.window_reusable = false;
        frame.firing_element_load = true;
        if let Some(url) = url {
            frame.url = url.clone();
            h.documents.urls.insert(frame.doc, url);
        }
        Ok(true)
    })?;
    if announce {
        // The synchronous initial load has the same reentrancy rules as a
        // navigation. A document opened by its listener must not refire it.
        let result = crate::platform_js::fire_at(cx, iframe, "Event", "load", false, false);
        with_host(cx, |_, h| {
            if let Some(frame) = h.frames.by_iframe.get_mut(&iframe).filter(|f| f.doc == doc) {
                frame.firing_element_load = false;
            }
            Ok(())
        })?;
        result?;
    }
    Ok(Some(doc))
}

/// Ensures an active `FrameState` (and JS realm) exists for a connected `<iframe>`.
pub(crate) fn ensure_frame_window(cx: &mut JsContext<'_>, iframe: NodeId) -> JsResult<Option<NodeId>> {
    let need = with_host(cx, |vm, h| {
        if !h.is_in_active_doc(iframe) { return Ok(None); }
        if let Some(f) = h.frames.by_iframe.get(&iframe).filter(|f| f.active && f.js.is_some()) {
            return Ok(Some((f.doc, None)));
        }
        reserve(vm, h, 4)?;
        if !ensure_frame_static(h, iframe) { return Ok(None); }
        let parent_doc = h.owner_document(iframe);
        let parent_window = h.frames.doc_window(parent_doc).unwrap_or_else(|| h.frames.root_global_or(vm));
        let doc = h.frames.by_iframe[&iframe].doc;
        Ok(Some((doc, Some(parent_window))))
    })?;
    let Some((doc, parent_opt)) = need else { return Ok(None) };
    if let Some(parent_window) = parent_opt {
        install_frame_window(cx, iframe, doc, parent_window)?;
    }
    Ok(Some(doc))
}

/// Evaluates classic script source inside `iframe`'s realm.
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
    let hinted: Vec<NodeId> = std::iter::once(root)
        .chain(h.page.dom.descendants(root))
        .filter(|&n| h.page.dom.element_data(n).is_some_and(|e| e.is_html("input") || e.is_html("link")))
        .collect();
    for node in hinted { load_hinted(h, node); }
}

/// Script inserted an `<iframe>` or `<frame>`: it gets its window, and the initial document's
/// `load`, before that script goes on.
pub(crate) fn frame_inserted(h: &mut WebHost, iframe: NodeId) {
    h.frames.discovered.insert(iframe);
    h.frames.pending_setup.insert(iframe);
    h.inline_scripts.push(iframe);
    h.actions.push(HostAction::FrameNavigate(iframe));
}

/// [`frame_inserted`] for the frames in markup that `innerHTML` and its kin inserted, whose
/// scripts do not run.
pub(crate) fn markup_inserted(h: &mut WebHost, root: NodeId) {
    let dom = &h.page.dom;
    let frames: Vec<NodeId> = std::iter::once(root).chain(dom.descendants(root))
        .filter(|&n| dom.element_data(n).is_some_and(|e| e.is_html("iframe") || e.is_html("frame"))).collect();
    for iframe in frames { frame_inserted(h, iframe); }
}

/// Starts the load a connected `<input type=image>` (HTML §4.10.5.1.19) or a prefetch or icon
/// `<link>` (HTML §4.6.7) asks for. Nothing waits on a link's answer: its next use reads the cache.
pub(crate) fn load_hinted(h: &mut WebHost, node: NodeId) {
    let Some(e) = h.page.dom.element_data(node) else { return };
    let rel = |name: &str| e.attr("rel").is_some_and(|r| r.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case(name)));
    let input = crate::svg_embed::is_image_button(e);
    let prefetch = e.is_html("link") && rel("prefetch");
    // A host that shows favicons fetches icons itself.
    let icon = e.is_html("link") && rel("icon") && !h.config.fetch_favicons;
    if !(input || prefetch || icon) { return; }
    let attr = if input { "src" } else { "href" };
    let Some(raw) = e.attr(attr).filter(|v| !v.trim().is_empty() && !Url::contains_dangling_markup(v)).map(str::to_owned) else {
        if input {
            h.media.node_image.remove(&node);
            h.media.notified.remove(&node);
            if h.page.pictures.images.remove(&node).is_some() { h.dirty.layout = true; }
        }
        return;
    };
    if !h.is_in_active_doc(node) { return; }
    let doc = h.owner_document(node);
    let Ok(url) = Url::parse_with_base(raw.trim(), &h.document_base(doc)) else { return };
    if prefetch {
        if !matches!(url.scheme(), "http" | "https") { return; }
        h.settle_meta_policies(doc);
        if !h.csp_allows_request(doc, &crate::csp::Request::new(&url, crate::csp::Destination::Prefetch), None) {
            h.page.dom_tasks.push_back(crate::events_extra::DomTask::ScriptError(node));
            return;
        }
        // A passive load with no destination is attributed to the top document.
        if doc == h.page.doc {
            h.actions.push(HostAction::Resource(ResourceKind::Xhr { id: 0, upload_listeners: false }, url));
        }
        return;
    }
    let cors = crate::session_ext::CorsSetting::from_attr(h.page.dom.get_attr(node, "crossorigin"));
    let key = url.to_string();
    let index = h.request_image_for(doc, url, cors);
    if input { crate::media_js::register_img_waiter(h, node, index, &key); }
}

/// `outer` and every live frame inside their documents, however deep.
pub(crate) fn frames_within(h: &WebHost, outer: &[NodeId]) -> Vec<NodeId> {
    let mut all = outer.to_vec();
    let mut index = 0;
    while index < all.len() {
        if let Some(doc) = h.frames.by_iframe.get(&all[index]).map(|f| f.doc) {
            let inner: Vec<NodeId> = h.frames.by_iframe.iter()
                .filter(|(&f, st)| st.active && !all.contains(&f) && h.owner_document(f) == doc)
                .map(|(&f, _)| f).collect();
            all.extend(inner);
        }
        index += 1;
    }
    all
}

/// Called when a subtree is removed from its parent.
pub(crate) fn disconnected_subtree(h: &mut WebHost, root: NodeId) {
    let iframes: Vec<NodeId> = std::iter::once(root)
        .chain(h.page.dom.descendants(root))
        .filter(|&n| h.frames.by_iframe.contains_key(&n))
        .collect();
    if iframes.is_empty() { return; }
    // Frames inside the removed ones go with them, their own documents unchanged.
    for iframe in frames_within(h, &iframes) {
        if let Some(frame) = h.frames.by_iframe.get(&iframe).filter(|f| f.active && f.js.is_some()) {
            let load_id = frame.load_id + u64::from(iframes.contains(&iframe));
            h.frames.removed.push((iframe, load_id));
        }
    }
    for iframe in iframes {
        discard_frame(h, iframe);
        h.frames.discovered.remove(&iframe);
    }
    h.drop_stale_fetches();
}

/// The browsing context of `iframe` stops being one: its document, loads and scripts go.
fn discard_frame(h: &mut WebHost, iframe: NodeId) {
    if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
        h.webmcp.clear_document(frame.doc);
        frame.active = false;
        h.documents.xml_steps.remove(&frame.doc);
        h.documents.stopped_parsers.entry(frame.doc).or_insert(crate::documents::ParserStop::Detached);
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
    h.frames.pending_setup.remove(&iframe);
    h.frames.retired.note();
}

/// HTML `object`: a response that is not ok leaves the element without a browsing context,
/// showing its content. Frames among that content stay.
pub(crate) fn object_failed(h: &mut WebHost, object: NodeId) {
    discard_frame(h, object);
    let entry = h.page.pictures.states.len();
    h.page.pictures.states.push(crate::tree_build::ImageState::Failed);
    h.page.pictures.images.insert(object, entry);
    h.frames.failed_objects.insert(object, entry);
    h.dirty.style = true;
    h.dirty.layout = true;
    h.drop_stale_fetches();
}

/// Called when an attribute on an element changes.
pub(crate) fn attr_changed(h: &mut WebHost, node: NodeId, key: &str) {
    if matches!(key, "name" | "content" | "http-equiv") && h.page.dom.element_data(node).is_some_and(|e| e.is_html("meta")) {
        h.frames.reporting.meta_written(node, key);
        if let Some(iframe) = h.frames.frame_of_doc(h.owner_document(node)) { latch_responsive_meta(h, iframe); }
    }
    if matches!(key, "src" | "href" | "rel" | "type") { load_hinted(h, node); }
    let Some(e) = h.page.dom.element_data(node) else { return };
    let embedder = e.is_html("object") || e.is_html("embed");
    let navigates = if embedder { key == "type" || key == frame_source_attr(e) }
        else { e.is_html("iframe") && matches!(key, "src" | "srcdoc") };
    if !navigates || !h.is_in_active_doc(node) { return; }
    if h.frames.failed_objects.remove(&node).is_some() {
        h.page.pictures.images.remove(&node);
        h.dirty.style = true;
        h.dirty.layout = true;
    }
    // An `<object>`/`<embed>` that no longer names a document gives up its browsing context.
    if embedder && !is_document_embed(e) { return disconnected_subtree(h, node); }
    if let Some(frame) = h.frames.by_iframe.get_mut(&node) {
        frame.loaded_key = None;
        // A load listener can start another inline navigation. Give already
        // queued tasks (including messages from the old document) a turn.
        if frame.firing_element_load && frame.js.is_some() {
            let target = FrameTask::of(h, Some(node));
            h.timers.posted.navigate(target);
            return;
        }
    }
    h.actions.push(HostAction::FrameNavigate(node));
}

/// Discovers the parser-inserted frame elements of `doc`.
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
    pub(crate) fn fire_frame_element_load(&mut self, iframe: NodeId, events: &mut Events) {
        let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.active) else { return };
        if frame.firing_element_load || frame.suppress_element_load { return; }
        let doc = frame.doc;
        frame.firing_element_load = true;
        self.fire_node(iframe, "load", "Event", false, false, EventInit::default(), events);
        if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.doc == doc) {
            frame.firing_element_load = false;
        }
    }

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
            js.with_context(Some(&mut self.host), |cx| Ok(ensure_frame_window(cx, iframe)?.is_some()))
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
        let popup = self.host.frames.popups.contains_key(&iframe);
        let parent = self.host.owner_document(iframe);
        if !popup {
            self.host.settle_meta_policies(parent);
            self.host.upgrade_insecure(parent, &mut job.url);
        }
        if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) {
            frame.pending_doc_url = Some(job.url.clone());
            frame.next.started_ms = Some(self.host.clock.coarsened_now());
        }
        self.devtools_net_asked(fetch_id.0, ResourceKind::FrameDoc { iframe_id, load_id }, &job.url);
        if !popup && !self.host.csp_allows_frame(iframe, &job.url, None) { job.url = crate::csp::refused_url(); }
        let may_embed = !popup && self.config.frame_responses.is_some();
        if let Some(inbox) = self.config.frame_responses.as_ref().filter(|_| may_embed) {
            if self.host.sandboxes_without(iframe, "allow-same-origin") || self.host.in_opaque_sandbox(self.host.owner_document(iframe)) {
                inbox.isolate(crate::embedded_navigation::FrameRequestId { navigation: self.nav_id.0, iframe: iframe_id, load: load_id });
            }
        }
        let destination = match self.host.page.dom.element_data(iframe) {
            // A popup is a top-level browsing context: its document loads as one.
            _ if popup => RequestDestination::Document,
            Some(e) if e.is_html("object") => RequestDestination::Object,
            Some(e) if e.is_html("embed") => RequestDestination::Embed,
            _ => RequestDestination::Iframe,
        };
        match self.worker.submit_frame_nav(job, iframe_id, load_id, may_embed, destination) {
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
        let Some(e) = self.host.page.dom.element_data(iframe) else { return };
        let key = frame_key(e);
        let (srcdoc, src) = key.clone();
        if self.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.loaded_key.as_ref() == Some(&key)) {
            return;
        }
        if !self.ensure_frame_for_navigation(iframe) { return; }
        let parent_doc = self.host.owner_document(iframe);
        let parent_base = self.host.frames.lazy.remove(&iframe).filter(|(held, _)| *held == key)
            .map_or_else(|| self.host.document_base(parent_doc), |(_, base)| base);
        let blank = srcdoc.is_none() && src.as_deref().is_none_or(|s| s.is_empty() || s.eq_ignore_ascii_case("about:blank"));
        // Held, the frame keeps its document and does not hold back its parent's `load`.
        if !blank && crate::lazy_images::hold_frame(&self.host, iframe) {
            self.release_frame_load(iframe);
            self.host.frames.lazy.insert(iframe, (key, parent_base));
            return;
        }
        // Without `src` or `srcdoc` the initial `about:blank` stays: it is only announced, and
        // what its scripts have already started keeps running. A frame that has moved on
        // from it loads a new `about:blank`.
        let initial = self.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.initial_document);
        let isolated_inline = (blank || srcdoc.is_some()) && self.config.frame_responses.is_some()
            && (self.host.sandboxes_without(iframe, "allow-same-origin") || self.host.in_opaque_sandbox(parent_doc));
        if !isolated_inline && srcdoc.is_none() && initial && src.as_deref().is_none_or(str::is_empty) {
            if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| !f.counting_load) {
                frame.loaded_key = Some(key);
                frame.window_reusable = false;
                self.fire_frame_element_load(iframe, events);
                return;
            }
        }
        // A `javascript:` URL may leave the document where it is.
        let script = src.as_deref().is_some_and(|s| s.trim_start().get(..11).is_some_and(|s| s.eq_ignore_ascii_case("javascript:")));
        if !initial && (srcdoc.is_some() || !script) { self.ask_before_unload(iframe, events); }
        self.release_frame_load(iframe);
        let initial_insertion = self.host.frames.by_iframe.get_mut(&iframe)
            .is_some_and(|f| !std::mem::replace(&mut f.processed, true));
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
        self.host.drop_stale_fetches();
        if isolated_inline {
            let url = if blank { about_blank() } else { Url::parse("about:srcdoc").unwrap() };
            self.host.record_frame_navigation(iframe, &url, parent_doc);
            self.unload_frame_tree(iframe, events);
            if self.prepare_frame_document(iframe, load_id, url, "text/html", "UTF-8", false, events).is_some() {
                let frame = self.host.frames.by_iframe.get_mut(&iframe).unwrap();
                frame.inline_document = Some(srcdoc.unwrap_or_default().into());
                let request = crate::embedded_navigation::FrameRequestId {
                    navigation: self.nav_id.0, iframe: u64::from(iframe.0.get()), load: load_id,
                };
                frame.remote = Some((request, None));
                frame.counting_load = true;
                self.outstanding += 1;
            }
            return;
        }
        if let Some(html) = srcdoc {
            let url = Url::parse("about:srcdoc").unwrap_or(parent_base);
            self.host.record_frame_navigation(iframe, &url, parent_doc);
            self.install_frame_doc(iframe, load_id, &html, url, "text/html", "UTF-8", false, None, events);
            return;
        }
        let src = src.filter(|s| !s.is_empty()).unwrap_or_else(|| "about:blank".into());
        if src.eq_ignore_ascii_case("about:blank") {
            self.host.record_frame_navigation(iframe, &about_blank(), parent_doc);
            // A frame that has shown nothing else stays on its initial document.
            self.install_frame_doc(iframe, load_id, "", about_blank(), "text/html", "UTF-8", false, None, events);
            if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.load_id == load_id) { f.initial_document = initial; }
            return;
        }
        let Ok(mut url) = Url::parse_with_base(&src, &parent_base) else { return };
        crate::charset::encode_url_query(&mut url, &src, self.host.document_charset(parent_doc));
        if url.scheme() == "javascript" {
            if !self.navigate_frame_javascript(iframe, load_id, parent_doc, url, events) && initial_insertion
                && self.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.load_id == load_id) {
                self.fire_frame_element_load(iframe, events);
            }
            return;
        }
        self.host.record_frame_navigation(iframe, &url, parent_doc);
        let mut job = self.host.doc_nav(parent_doc, url);
        job.referrer_policy = self.host.frames.by_iframe[&iframe].referrer_source.1;
        job.user_activated = false;
        // A load that was never sent is not this frame's: a later reconciliation tries again.
        if !self.submit_frame_doc(iframe, load_id, job, events) {
            if let Some(f) = self.host.frames.by_iframe.get_mut(&iframe) { f.loaded_key = None; }
        }
    }

    pub(crate) fn navigate_iframe_url(&mut self, iframe: NodeId, url: Url, events: &mut Events) {
        if self.discard_closing_popup(iframe, events) { return; }
        let Some(frame) = self.host.frames.by_iframe.get(&iframe) else { return };
        if frame.fragment_changes.front().is_some_and(|(_, new)| new == &url) {
            self.host.frames.by_iframe.get_mut(&iframe).unwrap().nav_source = None;
            return self.announce_fragment_change(iframe, events);
        }
        // A traversal on its way to another document wins over what script asks for meanwhile.
        if self.host.frames.joint.traversing(iframe) && frame.pending_doc_url.is_some() { return; }
        // The referrer and fetch client are those of the script that asked.
        let source = frame.nav_source.filter(|&doc| self.host.is_active_doc(doc)).unwrap_or(frame.doc);
        self.host.record_frame_navigation(iframe, &url, source);
        let mut job = self.host.doc_nav(source, url);
        crate::frames_nav::drop_popup_referrer(&mut self.host, iframe, &mut job);
        crate::frames_nav::navigate_iframe_job(self, iframe, job, events);
    }
}
